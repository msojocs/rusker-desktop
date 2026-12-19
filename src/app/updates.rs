//! Update I/O runs on a lazily created Tokio runtime, independently of Engine
//! connectivity. A verified download stays in its private TempDir until the
//! user installs it, discards it (a newer release replaces it) or quits.
//!
//! The UI has one primary action that morphs with the state, both in the
//! dialog and on the settings page: "Download new version" ->
//! "Downloading... n%" -> "Verifying…" -> "Install". Installing moves the
//! installer out of the TempDir, launches it and quits Rusker, because the
//! installer cannot replace files while the app is running.

use std::sync::Arc;

use gpui_kit::{
    base::{Disableable as _, StyledExt as _},
    component::{
        button::ButtonVariants as _, tooltip::Tooltip, ActiveTheme as _, Icon, IconName,
        WindowExt as _,
    },
    div,
    prelude::FluentBuilder as _,
    px, App, Context, Div, InteractiveElement as _, ParentElement as _, Stateful,
    StatefulInteractiveElement as _, Styled as _, Task, Window,
};
use rusker_desktop::update::{
    clean_update_cache, DownloadProgress, DownloadedUpdate, ReleaseUpdate, UpdateChannel,
    UpdateService, CURRENT_VERSION,
};
use tokio::{runtime::Runtime, task::AbortHandle};

use super::{button, detail_row, muted, RuskerApp};

#[derive(Clone, Copy, PartialEq, Eq)]
enum UpdateOperation {
    Check,
    Download,
}

pub(super) struct UpdateState {
    channel: UpdateChannel,
    runtime: Option<Arc<Runtime>>,
    operation: Option<UpdateOperation>,
    available: Option<ReleaseUpdate>,
    downloaded: Option<Arc<DownloadedUpdate>>,
    progress: DownloadProgress,
    checked: bool,
    dialog_open: bool,
    /// The installer was launched and Rusker is quitting.
    installing: bool,
    error: Option<String>,
    worker: Option<AbortHandle>,
    task: Option<Task<()>>,
}

impl Default for UpdateState {
    fn default() -> Self {
        Self {
            channel: if CURRENT_VERSION.contains("-preview.") {
                UpdateChannel::Preview
            } else {
                UpdateChannel::Stable
            },
            runtime: None,
            operation: None,
            available: None,
            downloaded: None,
            progress: DownloadProgress::default(),
            checked: false,
            dialog_open: false,
            installing: false,
            error: None,
            worker: None,
            task: None,
        }
    }
}

impl Drop for UpdateState {
    fn drop(&mut self) {
        if let Some(worker) = self.worker.take() {
            worker.abort();
        }
    }
}

impl UpdateState {
    pub(super) fn with_runtime(runtime: Option<Arc<Runtime>>) -> Self {
        let mut state = Self::default();
        state.runtime = runtime;
        state
    }

    fn client(&mut self) -> Result<(Arc<Runtime>, UpdateService), String> {
        if self.runtime.is_none() {
            self.runtime = Some(
                rusker_desktop::runtime::build_shared_runtime()
                    .map_err(|error| error.to_string())?,
            );
        }
        let service = UpdateService::new().map_err(|error| error.to_string())?;
        Ok((self.runtime.as_ref().expect("initialized").clone(), service))
    }

    fn downloading(&self) -> bool {
        self.operation == Some(UpdateOperation::Download)
    }

    /// Label of the single primary action; see the module docs.
    fn primary_label(&self) -> String {
        if self.installing {
            t!("updates.installing").into_owned()
        } else if self.downloading() {
            progress_label(self.progress)
        } else if self.downloaded.is_some() {
            t!("updates.install").into_owned()
        } else {
            t!("updates.download").into_owned()
        }
    }

    /// The primary action is clickable only when it starts something.
    fn primary_enabled(&self) -> bool {
        !self.installing && self.operation.is_none()
    }
}

fn download_percentage(progress: DownloadProgress) -> u8 {
    if progress.total_bytes == 0 || progress.downloaded_bytes == 0 {
        return 0;
    }
    if progress.downloaded_bytes >= progress.total_bytes {
        return 100;
    }
    let ratio = progress.downloaded_bytes as f64 / progress.total_bytes as f64;
    ((ratio * 100.0).floor() as u8).min(99)
}

fn progress_label(progress: DownloadProgress) -> String {
    let percent = download_percentage(progress);
    if progress.verifying {
        t!("updates.verifying").into_owned()
    } else if progress.mirror {
        t!("updates.downloading_mirror_percent", percent = percent).into_owned()
    } else {
        t!("updates.downloading_percent", percent = percent).into_owned()
    }
}

fn channel_label(channel: UpdateChannel) -> String {
    match channel {
        UpdateChannel::Stable => t!("updates.stable").into_owned(),
        UpdateChannel::Preview => t!("updates.preview").into_owned(),
    }
}

impl RuskerApp {
    pub(super) fn check_for_updates_on_startup(&mut self, cx: &mut Context<Self>) {
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            self.check_for_updates(true, cx);
        }
    }

    /// An update step failed: the dialog shows it in place; otherwise (the
    /// settings page) it is a notification.
    fn update_failed(&mut self, message: String, cx: &mut Context<Self>) {
        if !self.updates.dialog_open {
            self.notify_error(t!("updates.failed", error = message.clone()), cx);
        }
        self.updates.error = Some(message);
        cx.notify();
    }

    /// `startup` checks are quiet: failures are ignored and a found update
    /// only shows the app-bar button instead of opening the dialog.
    fn check_for_updates(&mut self, startup: bool, cx: &mut Context<Self>) {
        if self.updates.operation.is_some() || self.updates.installing {
            return;
        }
        if !startup {
            self.updates.error = None;
            self.updates.checked = false;
        }
        let (runtime, service) = match self.updates.client() {
            Ok(client) => client,
            Err(error) => {
                if !startup {
                    self.update_failed(error, cx);
                }
                return;
            }
        };
        let channel = self.updates.channel;
        self.updates.operation = Some(UpdateOperation::Check);
        let handle = runtime.spawn(async move {
            if startup {
                // Nothing can be downloading yet, so installers and partial
                // downloads left by earlier runs are safe to remove.
                let _ = tokio::task::spawn_blocking(clean_update_cache).await;
            }
            service.check(channel).await
        });
        self.updates.worker = Some(handle.abort_handle());
        self.updates.task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            _ = this.update(cx, |this, cx| {
                this.updates.operation = None;
                this.updates.worker = None;
                match result {
                    Ok(Ok(Some(update))) => {
                        // Keep a verified download unless a different release replaced it.
                        let same_release = this
                            .updates
                            .available
                            .as_ref()
                            .is_some_and(|current| current.version == update.version);
                        if !same_release {
                            this.updates.downloaded = None;
                        }
                        this.updates.available = Some(update);
                        this.updates.checked = true;
                        this.updates.error = None;
                        if !startup {
                            this.open_update_dialog_deferred(cx);
                        }
                    }
                    Ok(Ok(None)) => {
                        if !startup {
                            this.updates.available = None;
                            this.updates.downloaded = None;
                            this.updates.checked = true;
                            this.notify_success(t!("updates.up_to_date"), cx);
                        }
                    }
                    Ok(Err(error)) => {
                        if !startup {
                            this.update_failed(error.to_string(), cx);
                        }
                    }
                    Err(error) => {
                        if !startup {
                            this.update_failed(error.to_string(), cx);
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn switch_update_channel(&mut self, channel: UpdateChannel, cx: &mut Context<Self>) {
        // A pending installer would silently be thrown away; the control is
        // disabled then, this guards against stale clicks.
        if self.updates.operation.is_some()
            || self.updates.installing
            || self.updates.downloaded.is_some()
        {
            return;
        }
        self.updates.channel = channel;
        self.updates.available = None;
        self.updates.checked = false;
        self.updates.error = None;
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            self.check_for_updates(false, cx);
        } else {
            cx.notify();
        }
    }

    fn primary_update_action(&mut self, cx: &mut Context<Self>) {
        if self.updates.downloaded.is_some() {
            self.install_downloaded_update(cx);
        } else {
            self.download_update(cx);
        }
    }

    fn download_update(&mut self, cx: &mut Context<Self>) {
        if self.updates.operation.is_some() || self.updates.installing {
            return;
        }
        let Some(update) = self.updates.available.clone() else {
            return;
        };
        let version = update.version.clone();
        self.updates.error = None;
        self.updates.downloaded = None;
        let (runtime, service) = match self.updates.client() {
            Ok(client) => client,
            Err(error) => {
                self.update_failed(error, cx);
                return;
            }
        };
        self.updates.progress = DownloadProgress {
            total_bytes: update.size,
            ..DownloadProgress::default()
        };
        self.updates.operation = Some(UpdateOperation::Download);
        let (sender, mut receiver) = tokio::sync::watch::channel(self.updates.progress);
        let handle = runtime.spawn(async move { service.download(update, sender).await });
        self.updates.worker = Some(handle.abort_handle());
        self.updates.task = Some(cx.spawn(async move |this, cx| {
            while receiver.changed().await.is_ok() {
                cx.background_executor()
                    .timer(std::time::Duration::from_millis(100))
                    .await;
                let progress = *receiver.borrow_and_update();
                if this
                    .update(cx, |this, cx| {
                        this.updates.progress = progress;
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = handle.await;
            _ = this.update(cx, |this, cx| {
                this.updates.operation = None;
                this.updates.worker = None;
                let in_background = !this.updates.dialog_open;
                let error = match result {
                    Ok(Ok(downloaded)) => {
                        this.updates.downloaded = Some(Arc::new(downloaded));
                        if in_background {
                            this.notify_success(
                                t!("updates.notify.ready", version = version).into_owned(),
                                cx,
                            );
                        }
                        None
                    }
                    Ok(Err(error)) => Some(error.to_string()),
                    Err(error) => Some(error.to_string()),
                };
                if let Some(message) = error {
                    this.update_failed(message, cx);
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn cancel_update_download(&mut self, cx: &mut Context<Self>) {
        if !self.updates.downloading() {
            return;
        }
        if let Some(worker) = self.updates.worker.take() {
            worker.abort();
        }
        self.updates.task = None;
        self.updates.operation = None;
        self.updates.progress = DownloadProgress::default();
        cx.notify();
    }

    /// Launches the verified installer and quits so it can replace the app's
    /// files; the installer itself refuses to run while Rusker is open.
    fn install_downloaded_update(&mut self, cx: &mut Context<Self>) {
        if self.updates.installing || self.updates.operation.is_some() {
            return;
        }
        let Some(downloaded) = self.updates.downloaded.clone() else {
            return;
        };
        if self.desktop_import_running() {
            self.update_failed(t!("updates.install_blocked").into_owned(), cx);
            return;
        }
        self.updates.error = None;
        // Quitting drops the TempDir, and Windows cannot delete a running
        // installer, so move it out first; the next start cleans it up.
        let path = match downloaded.take_for_launch() {
            Ok(path) => path,
            Err(error) => {
                self.update_failed(error.to_string(), cx);
                return;
            }
        };
        // Creating the process blocks while Defender scans the fresh
        // installer (over 10 s for an NSIS package), so it must not run on
        // the UI thread; the button shows "Starting installer…" meanwhile.
        self.updates.installing = true;
        cx.notify();
        let launch = cx
            .background_executor()
            .spawn(async move { std::process::Command::new(&path).spawn() });
        self.updates.task = Some(cx.spawn(async move |this, cx| {
            let result = launch.await;
            _ = this.update(cx, |this, cx| match result {
                Ok(_) => this.request_quit(cx),
                Err(error) => {
                    // The installer was moved out of its directory and is no
                    // longer tracked; a fresh download is the safe way to retry.
                    this.updates.installing = false;
                    this.updates.downloaded = None;
                    this.update_failed(error.to_string(), cx);
                }
            });
        }));
    }

    fn open_update_dialog_deferred(&mut self, cx: &mut Context<Self>) {
        if self.updates.dialog_open || self.updates.available.is_none() {
            return;
        }
        let window = self.window_handle;
        let weak = cx.weak_entity();
        cx.defer(move |cx| {
            _ = window.update(cx, |_, window, cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| this.open_update_dialog(window, cx));
                }
            });
        });
    }

    pub(super) fn open_update_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.updates.dialog_open || self.updates.available.is_none() {
            return;
        }
        self.updates.dialog_open = true;
        let weak = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(entity) = weak.upgrade() else {
                return dialog;
            };
            let (available, downloading, downloaded_path, error, primary_label, primary_enabled) = {
                let state = &entity.read(cx).updates;
                (
                    state.available.clone(),
                    state.downloading(),
                    state.downloaded.as_ref().map(|d| d.path.clone()),
                    state.error.clone(),
                    state.primary_label(),
                    state.primary_enabled(),
                )
            };
            let Some(update) = available else {
                return dialog;
            };
            let title = if downloaded_path.is_some() {
                t!("updates.dialog.ready_title").into_owned()
            } else if downloading {
                t!("updates.dialog.downloading_title").into_owned()
            } else {
                t!("updates.dialog.available_title").into_owned()
            };
            let notes = update.release_notes.trim().to_string();
            let has_notes = !notes.is_empty();
            let release_url = update.release_url.clone();

            let on_cancel_entity = weak.clone();
            let body = div()
                .flex()
                .flex_col()
                .gap_4()
                .child(
                    div()
                        .p_3()
                        .rounded_md()
                        .border_1()
                        .border_color(cx.theme().border)
                        .bg(cx.theme().secondary.opacity(0.4))
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap_2()
                                .child(
                                    div().text_sm().font_semibold().child(
                                        t!(
                                            "updates.dialog.version_change",
                                            current = CURRENT_VERSION,
                                            next = update.version
                                        )
                                        .into_owned(),
                                    ),
                                )
                                .child(
                                    div()
                                        .px_2()
                                        .py_0p5()
                                        .rounded_full()
                                        .bg(cx.theme().primary.opacity(0.14))
                                        .text_xs()
                                        .font_medium()
                                        .text_color(cx.theme().primary)
                                        .child(channel_label(update.channel)),
                                ),
                        )
                        .child(muted(
                            format!(
                                "{} · {}",
                                update.asset_name,
                                rusker_desktop::format::format_bytes(update.size)
                            ),
                            cx,
                        ))
                        .child(
                            div()
                                .id("update-release-notes")
                                .max_h(px(220.))
                                .overflow_y_scroll()
                                .p_3()
                                .rounded_md()
                                .border_1()
                                .border_color(cx.theme().border)
                                .bg(cx.theme().background)
                                .text_sm()
                                .when(has_notes, |this| {
                                    this.text_color(cx.theme().foreground).child(notes)
                                })
                                .when(!has_notes, |this| {
                                    this.child(muted(t!("updates.dialog.no_notes"), cx))
                                }),
                        ),
                )
                .when(downloaded_path.is_some(), |this| {
                    this.child(muted(t!("updates.downloaded"), cx))
                })
                .when_some(error.as_ref(), |this, error| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().danger_foreground)
                            .child(t!("updates.failed", error = error).into_owned()),
                    )
                });

            let primary_entity = weak.clone();
            let primary = button("dialog-primary-update")
                .label(primary_label)
                .primary()
                .disabled(!primary_enabled)
                .on_click(move |_, _, cx| {
                    if let Some(entity) = primary_entity.upgrade() {
                        entity.update(cx, |this, cx| this.primary_update_action(cx));
                    }
                });

            // Closing never stops a download, so every state offers a way out
            // next to the state-specific secondary action.
            let close_entity = weak.clone();
            let close_label = if downloading {
                t!("updates.dialog.continue_background")
            } else if downloaded_path.is_some() {
                t!("updates.dialog.close")
            } else {
                t!("updates.dialog.later")
            };
            let close = button("dialog-close-update")
                .label(close_label.into_owned())
                .outline()
                .on_click(move |_, window, cx| {
                    if let Some(entity) = close_entity.upgrade() {
                        entity.update(cx, |this, _| this.updates.dialog_open = false);
                    }
                    window.close_dialog(cx);
                });
            let secondary = if downloading {
                let cancel_entity = weak.clone();
                Some(
                    button("dialog-cancel-update-download")
                        .label(t!("updates.cancel").into_owned())
                        .outline()
                        .on_click(move |_, _, cx| {
                            if let Some(entity) = cancel_entity.upgrade() {
                                entity.update(cx, |this, cx| this.cancel_update_download(cx));
                            }
                        }),
                )
            } else {
                downloaded_path.map(|path| {
                    button("dialog-reveal-update")
                        .label(t!("updates.reveal").into_owned())
                        .outline()
                        .on_click(move |_, _, cx| cx.reveal_path(&path))
                })
            };

            let footer = div()
                .w_full()
                .flex()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    button("dialog-release-notes")
                        .label(t!("updates.release_notes").into_owned())
                        .outline()
                        .on_click(move |_, _, cx| cx.open_url(&release_url)),
                )
                .child(
                    div()
                        .flex()
                        .gap_2()
                        .children(secondary)
                        .child(close)
                        .child(primary),
                );

            dialog
                .title(title)
                .w(px(540.))
                .keyboard(true)
                .close_button(true)
                .overlay_closable(true)
                .on_cancel(move |_, _, cx| {
                    if let Some(entity) = on_cancel_entity.upgrade() {
                        entity.update(cx, |this, _| this.updates.dialog_open = false);
                    }
                    true
                })
                .child(body)
                .footer(footer)
        });
    }

    /// Compact app-bar entry shown whenever an update is available, downloading
    /// in the background, or verified and ready.
    pub(super) fn render_app_bar_update_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let state = &self.updates;
        let update = state.available.as_ref()?;
        let downloading = state.downloading();
        let ready = state.downloaded.is_some();

        let (icon, label, tooltip_text) = if downloading {
            (
                IconName::ArrowDown,
                progress_label(state.progress),
                t!(
                    "updates.tooltip.downloading",
                    version = update.version,
                    downloaded =
                        rusker_desktop::format::format_bytes(state.progress.downloaded_bytes),
                    total = rusker_desktop::format::format_bytes(state.progress.total_bytes)
                )
                .into_owned(),
            )
        } else if ready {
            (
                IconName::Check,
                t!("updates.ready_badge").into_owned(),
                t!("updates.tooltip.ready", version = update.version).into_owned(),
            )
        } else {
            (
                IconName::ArrowDown,
                format!("v{}", update.version),
                t!("updates.tooltip.available", version = update.version).into_owned(),
            )
        };

        let base_bg = if ready {
            gpui_kit::white().opacity(0.24)
        } else if downloading {
            gpui_kit::white().opacity(0.14)
        } else {
            gpui_kit::white().opacity(0.18)
        };

        Some(
            div()
                .id("app-bar-update")
                .relative()
                .h(px(30.))
                .px_3()
                .mr_2()
                .rounded_md()
                .overflow_hidden()
                .bg(base_bg)
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|style| style.bg(gpui_kit::white().opacity(0.28)))
                .child(
                    div()
                        .relative()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .text_xs()
                        .font_medium()
                        .child(Icon::new(icon).size(px(14.)))
                        .child(label),
                )
                .tooltip(move |window, cx| Tooltip::new(tooltip_text.clone()).build(window, cx))
                .on_click(cx.listener(|this, _, window, cx| this.open_update_dialog(window, cx))),
        )
    }

    pub(super) fn render_update_settings(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.updates;
        let supported = cfg!(all(target_os = "windows", target_arch = "x86_64"));
        let busy = state.operation.is_some() || state.installing;
        let channel_locked = state.downloaded.is_some();

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(detail_row(
                t!("updates.current_version"),
                CURRENT_VERSION,
                cx,
            ))
            .child(muted(t!("updates.source"), cx))
            .child(
                div().flex().gap_2().children(
                    [
                        (UpdateChannel::Stable, "stable", t!("updates.stable")),
                        (UpdateChannel::Preview, "preview", t!("updates.preview")),
                    ]
                    .map(|(channel, id, label)| {
                        let selected = matches!(
                            (state.channel, channel),
                            (UpdateChannel::Stable, UpdateChannel::Stable)
                                | (UpdateChannel::Preview, UpdateChannel::Preview)
                        );
                        let control = button(id)
                            .label(label.into_owned())
                            .disabled(busy || channel_locked)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if !selected {
                                    this.switch_update_channel(channel, cx);
                                }
                            }));
                        if selected {
                            control.primary()
                        } else {
                            control.outline()
                        }
                    }),
                ),
            )
            .child(muted(
                if channel_locked {
                    t!("updates.channel_locked")
                } else {
                    t!("updates.channel_hint")
                },
                cx,
            ))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(
                        button("check-update")
                            .label(if state.operation == Some(UpdateOperation::Check) {
                                t!("updates.checking").into_owned()
                            } else {
                                t!("updates.check").into_owned()
                            })
                            .outline()
                            .disabled(busy || !supported)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.check_for_updates(false, cx);
                            })),
                    )
                    .child(
                        button("release-page")
                            .label(t!("updates.releases").into_owned())
                            .outline()
                            .on_click(|_, _, cx: &mut App| {
                                cx.open_url("https://github.com/msojocs/rusker-desktop/releases");
                            }),
                    ),
            )
            .when(!supported, |this| {
                this.child(muted(t!("updates.unsupported"), cx))
            })
            .when_some(state.available.as_ref(), |this, update| {
                let downloading = state.downloading();
                let downloaded_path = state.downloaded.as_ref().map(|d| d.path.clone());
                this.child(detail_row(
                    t!("updates.available_version"),
                    format!("v{}", update.version),
                    cx,
                ))
                .child(
                    div()
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .child(
                            button("primary-update")
                                .label(state.primary_label())
                                .primary()
                                .disabled(!state.primary_enabled())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.primary_update_action(cx);
                                })),
                        )
                        .when(downloading, |row| {
                            row.child(
                                button("cancel-update-download")
                                    .label(t!("updates.cancel").into_owned())
                                    .outline()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_update_download(cx);
                                    })),
                            )
                        })
                        .when_some(downloaded_path, |row, path| {
                            row.child(
                                button("reveal-update")
                                    .label(t!("updates.reveal").into_owned())
                                    .outline()
                                    .on_click(move |_, _, cx| cx.reveal_path(&path)),
                            )
                        })
                        .child(
                            button("view-update-dialog")
                                .label(t!("updates.view_details").into_owned())
                                .outline()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_update_dialog(window, cx);
                                })),
                        ),
                )
                .when(state.downloaded.is_some(), |this| {
                    this.child(muted(t!("updates.downloaded"), cx))
                })
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn progress(downloaded_bytes: u64, total_bytes: u64) -> DownloadProgress {
        DownloadProgress {
            downloaded_bytes,
            total_bytes,
            ..DownloadProgress::default()
        }
    }

    #[test]
    fn download_percentage_handles_boundaries_and_caps_incomplete_at_99() {
        assert_eq!(download_percentage(progress(0, 0)), 0);
        assert_eq!(download_percentage(progress(0, 1000)), 0);
        assert_eq!(download_percentage(progress(500, 1000)), 50);
        // Almost done but not yet all bytes received: stay at 99% until total_bytes arrives.
        assert_eq!(download_percentage(progress(999, 1000)), 99);
        assert_eq!(download_percentage(progress(1000, 1000)), 100);
    }
}

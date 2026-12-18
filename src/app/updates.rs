//! Update I/O runs on a lazily created Tokio runtime, independently of Engine
//! connectivity. Keep the downloaded TempDir alive until the user leaves the
//! app or starts another check/download.

use std::sync::Arc;

use gpui_kit::{
    base::{Disableable as _, StyledExt as _},
    component::{
        button::ButtonVariants as _, tooltip::Tooltip, ActiveTheme as _, Icon, IconName,
        WindowExt as _,
    },
    div,
    prelude::FluentBuilder as _,
    px, relative, App, Context, Div, InteractiveElement as _, ParentElement as _, Stateful,
    StatefulInteractiveElement as _, Styled as _, Task, Window,
};
use rusker_desktop::update::{
    DownloadProgress, DownloadedUpdate, ReleaseUpdate, UpdateChannel, UpdateService,
    CURRENT_VERSION,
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
    saved_path: Option<std::path::PathBuf>,
    progress: DownloadProgress,
    checked: bool,
    dialog_open: bool,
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
            saved_path: None,
            progress: DownloadProgress::default(),
            checked: false,
            dialog_open: false,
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
}

fn download_percentage(progress: DownloadProgress) -> (f32, u8) {
    if progress.total_bytes == 0 || progress.downloaded_bytes == 0 {
        return (0.0, 0);
    }
    if progress.downloaded_bytes >= progress.total_bytes {
        return (1.0, 100);
    }
    let ratio = (progress.downloaded_bytes as f64 / progress.total_bytes as f64).clamp(0.0, 1.0);
    let percent = ((ratio * 100.0).floor() as u8).min(99);
    (ratio as f32, percent)
}

fn channel_label(channel: UpdateChannel) -> String {
    match channel {
        UpdateChannel::Stable => t!("updates.stable").into_owned(),
        UpdateChannel::Preview => t!("updates.preview").into_owned(),
    }
}

fn progress_bar(fraction: f32, cx: &App) -> Div {
    div()
        .h(px(8.))
        .w_full()
        .rounded_full()
        .bg(cx.theme().secondary)
        .overflow_hidden()
        .child(
            div()
                .h_full()
                .w(relative(fraction))
                .rounded_full()
                .bg(cx.theme().primary),
        )
}

impl RuskerApp {
    pub(super) fn check_for_updates_on_startup(&mut self, cx: &mut Context<Self>) {
        if cfg!(all(target_os = "windows", target_arch = "x86_64")) {
            self.check_for_updates(true, cx);
        }
    }

    fn check_for_updates(&mut self, silent: bool, cx: &mut Context<Self>) {
        if self.updates.operation.is_some() {
            return;
        }
        if !silent {
            self.updates.error = None;
            self.updates.checked = false;
            self.updates.available = None;
            self.updates.downloaded = None;
            self.updates.saved_path = None;
        }
        let (runtime, service) = match self.updates.client() {
            Ok(client) => client,
            Err(error) => {
                if !silent {
                    self.updates.error = Some(error);
                    cx.notify();
                }
                return;
            }
        };
        let channel = self.updates.channel;
        self.updates.operation = Some(UpdateOperation::Check);
        let handle = runtime.spawn(async move { service.check(channel).await });
        self.updates.worker = Some(handle.abort_handle());
        self.updates.task = Some(cx.spawn(async move |this, cx| {
            let result = handle.await;
            _ = this.update(cx, |this, cx| {
                this.updates.operation = None;
                this.updates.worker = None;
                match result {
                    Ok(Ok(Some(update))) => {
                        this.updates.available = Some(update);
                        this.updates.checked = true;
                        this.updates.error = None;
                        this.open_update_dialog_deferred(cx);
                    }
                    Ok(Ok(None)) => {
                        if !silent {
                            this.updates.available = None;
                            this.updates.checked = true;
                        }
                    }
                    Ok(Err(error)) => {
                        if !silent {
                            this.updates.error = Some(error.to_string());
                        }
                    }
                    Err(error) => {
                        if !silent {
                            this.updates.error = Some(error.to_string());
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn download_update(&mut self, cx: &mut Context<Self>) {
        if self.updates.operation.is_some() {
            return;
        }
        let Some(update) = self.updates.available.clone() else {
            return;
        };
        let version = update.version.clone();
        self.updates.error = None;
        self.updates.downloaded = None;
        self.updates.saved_path = None;
        let (runtime, service) = match self.updates.client() {
            Ok(client) => client,
            Err(error) => {
                self.updates.error = Some(error);
                cx.notify();
                return;
            }
        };
        self.updates.progress = DownloadProgress {
            downloaded_bytes: 0,
            total_bytes: update.size,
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
                match result {
                    Ok(Ok(downloaded)) => {
                        this.updates.progress.downloaded_bytes = this.updates.progress.total_bytes;
                        this.updates.downloaded = Some(Arc::new(downloaded));
                        if in_background {
                            this.notify_success(
                                t!("updates.notify.ready", version = version).into_owned(),
                                cx,
                            );
                        }
                    }
                    Ok(Err(error)) => {
                        let message = error.to_string();
                        this.updates.error = Some(message.clone());
                        if in_background {
                            this.notify_error(
                                t!("updates.failed", error = message).into_owned(),
                                cx,
                            );
                        }
                    }
                    Err(error) => {
                        let message = error.to_string();
                        this.updates.error = Some(message.clone());
                        if in_background {
                            this.notify_error(
                                t!("updates.failed", error = message).into_owned(),
                                cx,
                            );
                        }
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn cancel_update_download(&mut self, cx: &mut Context<Self>) {
        if self.updates.operation != Some(UpdateOperation::Download) {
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

    fn save_downloaded_update(&mut self, cx: &mut Context<Self>) {
        let Some(downloaded) = self.updates.downloaded.clone() else {
            return;
        };
        let Some(runtime) = self.updates.runtime.clone() else {
            return;
        };
        let directory = directories::UserDirs::new()
            .and_then(|dirs| dirs.download_dir().map(std::path::Path::to_path_buf))
            .unwrap_or_else(std::env::temp_dir);
        let name = downloaded
            .path
            .file_name()
            .map(|name| name.to_string_lossy().into_owned());
        let receiver = cx.prompt_for_new_path(&directory, name.as_deref());
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return;
            };
            let destination = path.clone();
            // Hold the verified source alive even if another check starts.
            // Copy to a sibling temporary file before replacing the destination.
            let result = runtime
                .spawn_blocking(move || -> Result<(), String> {
                    use std::io::Write as _;
                    if destination.parent() == downloaded.path.parent() {
                        return Err(t!("updates.save_elsewhere").into_owned());
                    }
                    let parent = destination.parent().ok_or("Invalid destination")?;
                    let mut temporary = tempfile::NamedTempFile::new_in(parent)
                        .map_err(|error| error.to_string())?;
                    let mut source =
                        std::fs::File::open(&downloaded.path).map_err(|error| error.to_string())?;
                    std::io::copy(&mut source, temporary.as_file_mut())
                        .map_err(|error| error.to_string())?;
                    temporary.flush().map_err(|error| error.to_string())?;
                    temporary
                        .as_file()
                        .sync_all()
                        .map_err(|error| error.to_string())?;
                    temporary
                        .persist(&destination)
                        .map_err(|error| error.to_string())?;
                    Ok(())
                })
                .await;
            _ = this.update(cx, |this, cx| {
                match result {
                    Ok(Ok(())) => {
                        cx.reveal_path(&path);
                        this.updates.saved_path = Some(path);
                    }
                    Ok(Err(error)) => this.updates.error = Some(error),
                    Err(error) => this.updates.error = Some(error.to_string()),
                }
                cx.notify();
            });
        })
        .detach();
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
            let (available, downloading, progress, downloaded_path, saved_path, error) = {
                let app = entity.read(cx);
                (
                    app.updates.available.clone(),
                    app.updates.operation == Some(UpdateOperation::Download),
                    app.updates.progress,
                    app.updates.downloaded.as_ref().map(|d| d.path.clone()),
                    app.updates.saved_path.clone(),
                    app.updates.error.clone(),
                )
            };
            let Some(update) = available else {
                return dialog;
            };
            let (fraction, percent) = download_percentage(progress);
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
                        )),
                )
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
                )
                .when(downloading, |this| {
                    this.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .child(progress_bar(fraction, cx))
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(format!(
                                        "{} / {}",
                                        rusker_desktop::format::format_bytes(
                                            progress.downloaded_bytes
                                        ),
                                        rusker_desktop::format::format_bytes(progress.total_bytes),
                                    ))
                                    .child(format!("{percent}%")),
                            )
                            .child(muted(t!("updates.dialog.background_hint"), cx)),
                    )
                })
                .when(downloaded_path.is_some(), |this| {
                    this.child(muted(t!("updates.downloaded"), cx))
                })
                .when_some(saved_path.as_ref(), |this, path| {
                    this.child(muted(t!("updates.saved", path = path.display()), cx))
                })
                .when_some(error.as_ref(), |this, error| {
                    this.child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().danger_foreground)
                            .child(t!("updates.failed", error = error).into_owned()),
                    )
                });

            let footer = if downloading {
                let cancel_entity = weak.clone();
                let bg_entity = weak.clone();
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        button("dialog-cancel-update-download")
                            .label(t!("updates.cancel").into_owned())
                            .outline()
                            .on_click(move |_, _, cx| {
                                if let Some(entity) = cancel_entity.upgrade() {
                                    entity.update(cx, |this, cx| this.cancel_update_download(cx));
                                }
                            }),
                    )
                    .child(
                        button("dialog-continue-background")
                            .label(t!("updates.dialog.continue_background").into_owned())
                            .primary()
                            .on_click(move |_, window, cx| {
                                if let Some(entity) = bg_entity.upgrade() {
                                    entity.update(cx, |this, _| this.updates.dialog_open = false);
                                }
                                window.close_dialog(cx);
                            }),
                    )
            } else if let Some(path) = downloaded_path {
                let save_entity = weak.clone();
                let close_entity = weak.clone();
                div()
                    .w_full()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .child(
                        div()
                            .flex()
                            .gap_2()
                            .child(
                                button("dialog-reveal-update")
                                    .label(t!("updates.reveal").into_owned())
                                    .outline()
                                    .on_click(move |_, _, cx| cx.reveal_path(&path)),
                            )
                            .child(
                                button("dialog-close-update")
                                    .label(t!("updates.dialog.close").into_owned())
                                    .outline()
                                    .on_click(move |_, window, cx| {
                                        if let Some(entity) = close_entity.upgrade() {
                                            entity.update(cx, |this, _| {
                                                this.updates.dialog_open = false;
                                            });
                                        }
                                        window.close_dialog(cx);
                                    }),
                            ),
                    )
                    .child(
                        button("dialog-save-update")
                            .label(t!("updates.save").into_owned())
                            .primary()
                            .on_click(move |_, _, cx| {
                                if let Some(entity) = save_entity.upgrade() {
                                    entity.update(cx, |this, cx| this.save_downloaded_update(cx));
                                }
                            }),
                    )
            } else {
                let later_entity = weak.clone();
                let bg_download_entity = weak.clone();
                let download_entity = weak.clone();
                div()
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
                            .child(
                                button("dialog-update-later")
                                    .label(t!("updates.dialog.later").into_owned())
                                    .outline()
                                    .on_click(move |_, window, cx| {
                                        if let Some(entity) = later_entity.upgrade() {
                                            entity.update(cx, |this, _| {
                                                this.updates.dialog_open = false;
                                            });
                                        }
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                button("dialog-download-background")
                                    .label(t!("updates.dialog.download_background").into_owned())
                                    .outline()
                                    .on_click(move |_, window, cx| {
                                        if let Some(entity) = bg_download_entity.upgrade() {
                                            entity.update(cx, |this, cx| {
                                                this.updates.dialog_open = false;
                                                this.download_update(cx);
                                            });
                                        }
                                        window.close_dialog(cx);
                                    }),
                            )
                            .child(
                                button("dialog-download-update")
                                    .label(t!("updates.download").into_owned())
                                    .primary()
                                    .on_click(move |_, _, cx| {
                                        if let Some(entity) = download_entity.upgrade() {
                                            entity.update(cx, |this, cx| this.download_update(cx));
                                        }
                                    }),
                            ),
                    )
            };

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
    /// in the background (with live percentage fill), or verified and ready.
    pub(super) fn render_app_bar_update_button(
        &self,
        cx: &mut Context<Self>,
    ) -> Option<Stateful<Div>> {
        let state = &self.updates;
        let update = state.available.as_ref()?;
        let downloading = state.operation == Some(UpdateOperation::Download);
        let ready = state.downloaded.is_some();
        let (fraction, percent) = download_percentage(state.progress);

        let (icon, label, tooltip_text) = if downloading {
            (
                IconName::ArrowDown,
                format!("{percent}%"),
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
                .when(downloading, |this| {
                    this.child(
                        div()
                            .absolute()
                            .top_0()
                            .bottom_0()
                            .left_0()
                            .w(relative(fraction))
                            .bg(gpui_kit::white().opacity(0.24)),
                    )
                })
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
        let busy = state.operation.is_some();
        let downloading = state.operation == Some(UpdateOperation::Download);
        let (fraction, percent) = download_percentage(state.progress);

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
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if this.updates.operation.is_some() {
                                    return;
                                }
                                this.updates.channel = channel;
                                this.updates.available = None;
                                this.updates.downloaded = None;
                                this.updates.saved_path = None;
                                this.updates.checked = false;
                                this.updates.error = None;
                                cx.notify();
                            }));
                        if selected {
                            control.primary()
                        } else {
                            control.outline()
                        }
                    }),
                ),
            )
            .child(muted(t!("updates.channel_hint"), cx))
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
            .when(state.checked && state.available.is_none(), |this| {
                this.child(muted(t!("updates.up_to_date"), cx))
            })
            .when_some(state.available.as_ref(), |this, update| {
                let release_url = update.release_url.clone();
                this.child(detail_row(
                    t!("updates.available_version"),
                    &update.version,
                    cx,
                ))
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
                        .flex()
                        .flex_wrap()
                        .gap_2()
                        .when(downloading, |row| {
                            row.child(
                                button("download-update-progress")
                                    .label(
                                        t!("updates.downloading_percent", percent = percent)
                                            .into_owned(),
                                    )
                                    .primary()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_update_dialog(window, cx);
                                    })),
                            )
                            .child(
                                button("cancel-update-download")
                                    .label(t!("updates.cancel").into_owned())
                                    .outline()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.cancel_update_download(cx);
                                    })),
                            )
                        })
                        .when(!downloading && state.downloaded.is_none(), |row| {
                            row.child(
                                button("download-update")
                                    .label(t!("updates.download").into_owned())
                                    .primary()
                                    .disabled(busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.download_update(cx);
                                    })),
                            )
                            .child(
                                button("view-update-dialog")
                                    .label(t!("updates.view_details").into_owned())
                                    .outline()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_update_dialog(window, cx);
                                    })),
                            )
                        })
                        .child(
                            button("release-notes")
                                .label(t!("updates.release_notes").into_owned())
                                .outline()
                                .on_click(move |_, _, cx| cx.open_url(&release_url)),
                        ),
                )
            })
            .when(downloading, |this| {
                this.child(progress_bar(fraction, cx)).child(muted(
                    t!(
                        "updates.progress",
                        downloaded =
                            rusker_desktop::format::format_bytes(state.progress.downloaded_bytes),
                        total = rusker_desktop::format::format_bytes(state.progress.total_bytes)
                    ),
                    cx,
                ))
            })
            .when_some(state.downloaded.as_ref(), |this, downloaded| {
                let path = downloaded.path.clone();
                this.child(muted(t!("updates.downloaded"), cx)).child(
                    div()
                        .flex()
                        .gap_2()
                        .child(
                            button("save-update")
                                .label(t!("updates.save").into_owned())
                                .primary()
                                .on_click(
                                    cx.listener(|this, _, _, cx| this.save_downloaded_update(cx)),
                                ),
                        )
                        .child(
                            button("reveal-update")
                                .label(t!("updates.reveal").into_owned())
                                .outline()
                                .on_click(move |_, _, cx| cx.reveal_path(&path)),
                        )
                        .child(
                            button("view-ready-update-dialog")
                                .label(t!("updates.view_details").into_owned())
                                .outline()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_update_dialog(window, cx);
                                })),
                        ),
                )
            })
            .when_some(state.saved_path.as_ref(), |this, path| {
                this.child(muted(t!("updates.saved", path = path.display()), cx))
            })
            .when_some(state.error.as_ref(), |this, error| {
                this.child(muted(t!("updates.failed", error = error), cx))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn download_percentage_handles_boundaries_and_caps_incomplete_at_99() {
        assert_eq!(
            download_percentage(DownloadProgress {
                downloaded_bytes: 0,
                total_bytes: 0,
            }),
            (0.0, 0)
        );
        assert_eq!(
            download_percentage(DownloadProgress {
                downloaded_bytes: 0,
                total_bytes: 1000,
            }),
            (0.0, 0)
        );
        assert_eq!(
            download_percentage(DownloadProgress {
                downloaded_bytes: 500,
                total_bytes: 1000,
            }),
            (0.5, 50)
        );
        // Almost done but not yet all bytes received: stay at 99% until total_bytes arrives.
        assert_eq!(
            download_percentage(DownloadProgress {
                downloaded_bytes: 999,
                total_bytes: 1000,
            }),
            (0.999, 99)
        );
        assert_eq!(
            download_percentage(DownloadProgress {
                downloaded_bytes: 1000,
                total_bytes: 1000,
            }),
            (1.0, 100)
        );
    }
}

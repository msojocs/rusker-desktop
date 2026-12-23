//! Desktop engine source discovery and import, shown as a sub-page of the
//! container section. Import tasks have their own lifetime; `busy` keeps
//! ordinary engine mutations out.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use gpui_kit::{
    assets::IconName as AssetIcon,
    base::{Disableable as _, StyledExt as _},
    component::{
        breadcrumb::{Breadcrumb, BreadcrumbItem},
        button::{ButtonVariant, ButtonVariants as _},
        checkbox::Checkbox,
        input::Input,
        popover::Popover,
        scroll::ScrollableElement as _,
        ActiveTheme as _, Icon, IconName, Sizable as _, WindowExt as _,
    },
    div,
    prelude::FluentBuilder as _,
    px, relative, Context, Div, InteractiveElement as _, ParentElement as _,
    StatefulInteractiveElement as _, Styled as _, Task, Window,
};
use rusker_desktop::engine::{
    DesktopContainer, DesktopImportProgress, DesktopImportReport, DesktopImportSource,
};

use super::{
    await_engine, callout, CalloutKind, ContainerPage, Page, PointerCursor as _, RuskerApp,
};
use crate::ui::{button, confirmation_footer, empty_state, muted, outlined_panel};

#[derive(Clone, Debug, PartialEq, Eq)]
struct DesktopImportGroup {
    project: Option<String>,
    members: Vec<usize>,
}

/// Compose services are selected as a unit; non-Compose containers remain
/// independent entries. Kept UI-framework-free so the grouping contract can be tested.
fn desktop_import_groups(containers: &[DesktopContainer]) -> Vec<DesktopImportGroup> {
    let mut groups = Vec::new();
    let mut projects = HashMap::new();
    for (index, container) in containers.iter().enumerate() {
        if let Some(project) = container
            .compose_project
            .as_ref()
            .filter(|name| !name.is_empty())
        {
            let group_index = *projects.entry(project.clone()).or_insert_with(|| {
                groups.push(DesktopImportGroup {
                    project: Some(project.clone()),
                    members: Vec::new(),
                });
                groups.len() - 1
            });
            groups[group_index].members.push(index);
        } else {
            groups.push(DesktopImportGroup {
                project: None,
                members: vec![index],
            });
        }
    }
    // Compose projects first, then standalone containers; each part by name.
    let name = |group: &DesktopImportGroup| {
        group
            .project
            .clone()
            .unwrap_or_else(|| containers[group.members[0]].name.clone())
            .to_lowercase()
    };
    groups.sort_by_cached_key(|group| (group.project.is_none(), name(group)));
    groups
}

/// Case-insensitive name filter. A Compose project is shown whole when the
/// project or any member matches, since it is selected as a unit.
fn desktop_group_matches(
    group: &DesktopImportGroup,
    containers: &[DesktopContainer],
    query: &str,
) -> bool {
    let query = query.trim().to_lowercase();
    if query.is_empty() {
        return true;
    }
    group
        .project
        .as_ref()
        .is_some_and(|project| project.to_lowercase().contains(&query))
        || group.members.iter().any(|&index| {
            containers[index]
                .name
                .trim_start_matches('/')
                .to_lowercase()
                .contains(&query)
        })
}

fn desktop_group_importable(group: &DesktopImportGroup, blocked: &[bool]) -> bool {
    group.members.iter().all(|&index| !blocked[index])
}

fn desktop_selection_state(
    groups: &[DesktopImportGroup],
    containers: &[DesktopContainer],
    checked: &HashSet<String>,
) -> gpui_kit::base::CheckboxState {
    let mut total = 0;
    let mut selected = 0;
    for index in groups.iter().flat_map(|group| &group.members) {
        total += 1;
        selected += usize::from(checked.contains(&containers[*index].id));
    }
    match (selected, total) {
        (0, _) => gpui_kit::base::CheckboxState::Unchecked,
        (selected, total) if selected == total => gpui_kit::base::CheckboxState::Checked,
        _ => gpui_kit::base::CheckboxState::Indeterminate,
    }
}

fn desktop_group_selected(
    group: &DesktopImportGroup,
    containers: &[DesktopContainer],
    checked: &HashSet<String>,
) -> bool {
    group
        .members
        .iter()
        .all(|&index| checked.contains(&containers[index].id))
}

#[derive(Default)]
pub(super) struct DesktopImportState {
    source: DesktopImportSource,
    containers: Vec<DesktopContainer>,
    checked: HashSet<String>,
    scanned: bool,
    scanning: bool,
    running: bool,
    progress: DesktopImportProgress,
    error: Option<String>,
    report: Option<DesktopImportReport>,
    /// Section help is collapsed behind the question-mark button by default.
    pub(super) help_open: bool,
    scan_task: Option<Task<()>>,
    import_task: Option<Task<()>>,
}

impl DesktopImportState {
    fn finish_import(&mut self, result: Result<DesktopImportReport, String>) {
        self.running = false;
        self.progress.message = t!("desktop_import.progress.finished").into_owned();
        match result {
            Ok(report) => {
                self.progress.completed = self.progress.total;
                if report.failures.is_empty() {
                    self.checked.clear();
                    self.scanned = false;
                    self.containers.clear();
                }
                self.report = Some(report);
            }
            Err(error) => self.error = Some(error),
        }
    }
}

impl RuskerApp {
    /// Open the import page from anywhere: the Containers page with the
    /// import sub-page on top of the list, so "back" returns to the list.
    pub(super) fn open_desktop_import(&mut self, cx: &mut Context<Self>) {
        if self.page != Page::Containers {
            self.navigate(Page::Containers, cx);
        } else {
            // Leaving a detail page: drop its logs and tools first.
            self.show_container_list(cx);
        }
        self.container_navigation.push(ContainerPage::Import);
        cx.notify();
    }

    /// Import page: breadcrumb, header with the notes popover, then the
    /// source picker and container list scrolling as one page.
    pub(super) fn render_desktop_import_page(&self, cx: &mut Context<Self>) -> Div {
        let weak = cx.weak_entity();
        let help_open = self.desktop_import.help_open;
        let help_weak = weak.clone();
        let help_label = if help_open {
            t!("desktop_import.help.hide")
        } else {
            t!("desktop_import.help.show")
        };
        div()
            .flex_1()
            .min_h_0()
            .min_w_0()
            .flex()
            .flex_col()
            .child(
                div().px_6().pt_4().child(
                    Breadcrumb::new()
                        .child(
                            BreadcrumbItem::new(t!("app.page.containers").into_owned())
                                .text_color(cx.theme().primary)
                                .on_click(move |_, _, cx| {
                                    _ = weak.update(cx, |this, cx| this.show_container_list(cx));
                                }),
                        )
                        .child(BreadcrumbItem::new(
                            t!("desktop_import.page.title").into_owned(),
                        )),
                ),
            )
            .child(
                div()
                    .px_6()
                    .py_4()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(
                        button("desktop-import-back")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronLeft)
                            .tooltip(t!("app.back_to_containers"))
                            .on_click(cx.listener(|this, _, _, cx| this.show_container_list(cx))),
                    )
                    .child(
                        Icon::new(AssetIcon::Import)
                            .size(px(40.))
                            .text_color(cx.theme().muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_2xl()
                                            .font_semibold()
                                            .child(t!("desktop_import.page.title")),
                                    )
                                    .child(
                                        Popover::new("desktop-import-help-popover")
                                            .open(help_open)
                                            .on_open_change(move |open, _, cx| {
                                                _ = help_weak.update(cx, |this, cx| {
                                                    this.desktop_import.help_open = *open;
                                                    cx.notify();
                                                });
                                            })
                                            .trigger(
                                                button("desktop-import-help")
                                                    .ghost()
                                                    .small()
                                                    .icon(AssetIcon::CircleQuestionMark)
                                                    .tooltip(help_label.clone())
                                                    .accessibility_label(help_label.into_owned()),
                                            )
                                            .when(help_open, |this| {
                                                this.child(self.render_desktop_import_help(cx))
                                            }),
                                    ),
                            )
                            .child(muted(t!("desktop_import.page.subtitle"), cx)),
                    ),
            )
            .child(self.render_desktop_import(cx))
    }

    fn select_desktop_source(&mut self, source: DesktopImportSource, cx: &mut Context<Self>) {
        if self.desktop_import_conflict() || self.desktop_import.source == source {
            return;
        }
        // Selection, results and confirmations always belong to a single source.
        self.desktop_import = DesktopImportState {
            source,
            ..Default::default()
        };
        cx.notify();
    }

    pub(super) fn desktop_import_running(&self) -> bool {
        self.desktop_import.running
    }

    pub(super) fn desktop_import_scanning(&self) -> bool {
        self.desktop_import.scanning
    }

    fn desktop_import_conflict(&self) -> bool {
        self.desktop_import.running
            || self.desktop_import.scanning
            || self.busy.is_some()
            || self.runtime_busy.is_some()
            || self.settings_ui.applying
            || self.engine_transition.is_some()
            || self.recovering()
            || self.quitting
    }

    fn desktop_import_unavailable(&self) -> Option<String> {
        if !self.manages_engine() {
            Some(t!("desktop_import.unavailable.not_managed").into_owned())
        } else if !self.connected {
            Some(t!("desktop_import.unavailable.not_connected").into_owned())
        } else if self.desktop_import_conflict() {
            Some(t!("desktop_import.unavailable.busy").into_owned())
        } else {
            None
        }
    }

    fn desktop_container_blocked(&self, container: &DesktopContainer) -> Option<String> {
        if let Some(reason) = &container.blocked_reason {
            return Some(reason.clone());
        }
        if !matches!(container.state.as_str(), "created" | "exited") {
            return Some(
                t!(
                    "desktop_import.blocked.stop_first",
                    source = self.desktop_import.source.label()
                )
                .into_owned(),
            );
        }
        if self.connected
            && self
                .snapshot
                .containers
                .iter()
                .any(|target| target.name == container.name)
        {
            return Some(t!("desktop_import.blocked.name_conflict").into_owned());
        }
        if let Some(project) = container.compose_project.as_deref() {
            if self.connected
                && self
                    .snapshot
                    .containers
                    .iter()
                    .any(|target| target.compose_project.as_deref() == Some(project))
            {
                return Some(
                    t!("desktop_import.blocked.project_conflict", project = project).into_owned(),
                );
            }
        }
        None
    }

    fn selected_desktop_containers(&self) -> Vec<String> {
        let containers = &self.desktop_import.containers;
        let blocked: Vec<bool> = containers
            .iter()
            .map(|container| self.desktop_container_blocked(container).is_some())
            .collect();
        desktop_import_groups(containers)
            .into_iter()
            .filter(|group| {
                desktop_group_importable(group, &blocked)
                    && desktop_group_selected(group, containers, &self.desktop_import.checked)
            })
            .flat_map(|group| {
                group
                    .members
                    .into_iter()
                    .map(|index| containers[index].id.clone())
            })
            .collect()
    }

    fn scan_desktop_containers(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Source discovery deliberately does not require a connected target.
        if !cfg!(windows) || self.desktop_import_conflict() {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.open_desktop_import_error(
                t!("desktop_import.error.engine_unavailable").into_owned(),
                window,
                cx,
            );
            return;
        };
        self.desktop_import.scanning = true;
        let source = self.desktop_import.source;
        let handle = engine.containers_from_desktop(source);
        self.desktop_import.scan_task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = await_engine(handle).await;
            _ = this.update_in(cx, |this, window, cx| {
                this.desktop_import.scanning = false;
                match result {
                    Ok(containers) => {
                        this.desktop_import.containers = containers;
                        this.desktop_import.checked.clear();
                        this.desktop_import.scanned = true;
                    }
                    Err(error) => {
                        // Drop the previous list so it is not mistaken for
                        // the result of this scan.
                        this.desktop_import.containers.clear();
                        this.desktop_import.checked.clear();
                        this.desktop_import.scanned = false;
                        this.open_desktop_import_error(
                            t!(
                                "desktop_import.error.scan_failed",
                                source = source.label(),
                                error = error,
                                hint = desktop_source_hint(source)
                            )
                            .into_owned(),
                            window,
                            cx,
                        );
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn confirm_desktop_import(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.desktop_import_unavailable().is_some() {
            return;
        }
        let ids = self.selected_desktop_containers();
        if ids.is_empty() {
            return;
        }
        let names = self.desktop_import_confirm_names(&ids);
        let source = self.desktop_import.source;
        let title = t!(
            "desktop_import.confirm.title",
            count = ids.len(),
            source = source.label()
        )
        .into_owned();
        let description = t!("desktop_import.confirm.description", names = names).into_owned();
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let ids = ids.clone();
            let weak = weak.clone();
            dialog
                .title(title.clone())
                .description(description.clone())
                .confirm()
                .ok_text(t!("desktop_import.confirm.ok"))
                .cancel_text(t!("desktop_import.confirm.cancel"))
                .footer(confirmation_footer(
                    t!("desktop_import.confirm.ok"),
                    ButtonVariant::Primary,
                    cx,
                ))
                .on_ok(move |_, window, cx| {
                    window.close_dialog(cx);
                    _ = weak.update(cx, |this, cx| {
                        this.start_desktop_import(source, ids.clone(), window, cx)
                    });
                    false
                })
        });
    }

    /// Selected entries for the confirmation: one line per Compose project
    /// or standalone container, capped so a large batch stays readable.
    fn desktop_import_confirm_names(&self, ids: &[String]) -> String {
        let containers = &self.desktop_import.containers;
        let lines: Vec<String> = desktop_import_groups(containers)
            .into_iter()
            .filter(|group| {
                group
                    .members
                    .iter()
                    .any(|&index| ids.contains(&containers[index].id))
            })
            .map(|group| match group.project {
                Some(project) => t!(
                    "desktop_import.confirm.group",
                    project = project,
                    count = group.members.len()
                )
                .into_owned(),
                None => containers[group.members[0]].name.clone(),
            })
            .collect();
        let mut text = lines
            .iter()
            .take(CONFIRM_NAME_LINES)
            .map(|line| format!("· {line}"))
            .collect::<Vec<_>>()
            .join("\n");
        if lines.len() > CONFIRM_NAME_LINES {
            text.push('\n');
            text.push_str(&t!(
                "desktop_import.confirm.more",
                count = lines.len() - CONFIRM_NAME_LINES
            ));
        }
        text
    }

    fn start_desktop_import(
        &mut self,
        source: DesktopImportSource,
        ids: Vec<String>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if source != self.desktop_import.source {
            self.open_desktop_import_error(
                t!("desktop_import.error.source_changed").into_owned(),
                window,
                cx,
            );
            return;
        }
        // Recheck after the confirmation dialog: runtime/connection/selection
        // may have changed while it was open. The backend validates again too.
        if let Some(reason) = self.desktop_import_unavailable() {
            self.open_desktop_import_error(reason, window, cx);
            return;
        }
        let eligible = self.selected_desktop_containers();
        if ids.is_empty() || ids.iter().any(|id| !eligible.contains(id)) {
            self.open_desktop_import_error(
                t!("desktop_import.error.selection_changed").into_owned(),
                window,
                cx,
            );
            return;
        }
        let Some(engine) = self.engine.clone() else {
            return;
        };
        self.refresh_revision.advance();
        self.loading = false;
        self.desktop_import.running = true;
        self.desktop_import.error = None;
        self.desktop_import.report = None;
        let total = ids.len();
        self.desktop_import.progress = DesktopImportProgress {
            total,
            message: t!("desktop_import.progress.preparing").into_owned(),
            ..Default::default()
        };
        self.busy = Some(
            t!(
                "desktop_import.progress.importing_from",
                source = source.label()
            )
            .into_owned(),
        );
        self.open_desktop_import_progress(window, cx);
        let (sender, mut receiver) = tokio::sync::watch::channel(DesktopImportProgress::default());
        let handle = engine.import_from_desktop(source, ids, sender);
        self.desktop_import.import_task = Some(cx.spawn_in(window, async move |this, cx| {
            while receiver.changed().await.is_ok() {
                cx.background_executor()
                    .timer(Duration::from_millis(100))
                    .await;
                let progress = receiver.borrow_and_update().clone();
                if this
                    .update_in(cx, |this, _, cx| {
                        this.desktop_import.progress = progress;
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
            }
            let result = await_engine(handle).await;
            _ = this.update_in(cx, |this, _, cx| {
                this.busy = None;
                // Keep the source list and selection on failure, including partial
                // failures. Refresh the target so conflicts still block retries.
                this.desktop_import.finish_import(result.map_err(|error| {
                    t!("desktop_import.error.import_failed", error = error).into_owned()
                }));
                // The progress dialog becomes the result dialog and stays open.
                this.refresh(cx);
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn open_desktop_import_error(
        &self,
        error: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.open_alert_dialog(cx, move |dialog, _, _| {
            dialog
                .title(t!("desktop_import.result.error_title").into_owned())
                .description(error.clone())
                .footer(desktop_import_footer())
        });
    }

    fn render_desktop_import_result(&self, cx: &gpui_kit::App) -> Div {
        div()
            .flex()
            .flex_col()
            .gap_3()
            .when_some(self.desktop_import.error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .when_some(self.desktop_import.report.as_ref(), |this, report| {
                this.child(muted(t!("desktop_import.report.hint"), cx))
                    .when(!report.failures.is_empty(), |this| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().warning)
                                .child(t!("desktop_import.report.retry_hint").into_owned()),
                        )
                    })
                    .child(
                        div()
                            .id("desktop-import-results")
                            .max_h(px(400.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_2()
                            .children(report.imported.iter().map(|item| {
                                div().text_sm().text_color(cx.theme().success).child(
                                    t!("desktop_import.report.success", item = item).to_string(),
                                )
                            }))
                            .children(report.failures.iter().map(|item| {
                                div().text_sm().text_color(cx.theme().danger).child(
                                    t!("desktop_import.report.failure", item = item).to_string(),
                                )
                            })),
                    )
            })
    }

    fn open_desktop_import_progress(&self, window: &mut Window, cx: &mut Context<Self>) {
        let weak = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(this) = weak.upgrade() else {
                return dialog;
            };
            let (progress, running, indicator, title, result, any_imported) = {
                let app = this.read(cx);
                let title = if app.desktop_import.running {
                    t!(
                        "desktop_import.progress.title",
                        source = app.desktop_import.source.label()
                    )
                    .into_owned()
                } else if let Some(report) = &app.desktop_import.report {
                    t!(
                        "desktop_import.result.summary",
                        succeeded = report.imported.len(),
                        failed = report.failures.len()
                    )
                    .into_owned()
                } else {
                    t!("desktop_import.result.error_title").into_owned()
                };
                (
                    app.desktop_import.progress.clone(),
                    app.desktop_import.running,
                    app.loading_ring(px(20.), None),
                    title,
                    app.render_desktop_import_result(cx),
                    app.desktop_import
                        .report
                        .as_ref()
                        .is_some_and(|report| !report.imported.is_empty()),
                )
            };
            let total = progress.total;
            let completed = progress.completed.min(total);
            let fraction = if total == 0 {
                0.
            } else {
                completed as f32 / total as f32
            };
            let cancel = weak.clone();
            let go_containers = weak.clone();
            dialog
                .title(title)
                .w(px(520.))
                .keyboard(!running)
                .close_button(!running)
                .overlay_closable(!running)
                .on_cancel(move |_, _, cx| {
                    cancel
                        .upgrade()
                        .is_none_or(|this| !this.read(cx).desktop_import.running)
                })
                .when(!running, |dialog| {
                    let footer = desktop_import_footer().when(any_imported, |footer| {
                        footer.child(
                            button("desktop-import-go-containers")
                                .outline()
                                .label(t!("desktop_import.action.go_containers"))
                                .on_click(move |_, window, cx| {
                                    window.close_dialog(cx);
                                    _ = go_containers.update(cx, |this, cx| {
                                        if this.page != Page::Containers {
                                            this.navigate(Page::Containers, cx);
                                        }
                                        this.show_container_list(cx);
                                    });
                                }),
                        )
                    });
                    dialog.child(result).footer(footer)
                })
                .when(running, |dialog| {
                    dialog.child(
                        div()
                            .flex()
                            .flex_col()
                            .gap_4()
                            .child(muted(t!("desktop_import.running.notice"), cx))
                            .child(
                                div().flex().items_center().gap_3().child(indicator).child(
                                    div().flex_1().min_w_0().child(progress.message.clone()),
                                ),
                            )
                            .child(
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
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .justify_between()
                                    .text_sm()
                                    .text_color(cx.theme().muted_foreground)
                                    .child(t!("desktop_import.progress.overall").into_owned())
                                    .child(format!(
                                        "{completed}/{total} · {:.0}%",
                                        fraction * 100.
                                    )),
                            ),
                    )
                })
        });
    }

    /// Import notes shown in the question-mark popover next to the section title.
    pub(super) fn render_desktop_import_help(&self, cx: &gpui_kit::App) -> gpui_kit::Stateful<Div> {
        // Each section's items are one translation, one bullet per line.
        let section = |title: &str, items: &str| {
            div()
                .flex()
                .flex_col()
                .gap_1()
                .when(!title.is_empty(), |this| {
                    this.child(div().text_sm().font_semibold().child(title.to_owned()))
                })
                .children(items.lines().map(|item| {
                    div()
                        .flex()
                        .gap_2()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child("•")
                        .child(div().flex_1().min_w_0().child(item.to_owned()))
                }))
        };
        div()
            .id("desktop-import-help-content")
            .w(px(480.))
            .max_h(px(480.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_4()
            .child(muted(t!("desktop_import.help.intro"), cx))
            .child(section(
                &t!("desktop_import.help.prepare.title"),
                &t!("desktop_import.help.prepare.items"),
            ))
            .child(section(
                &t!("desktop_import.help.copied.title"),
                &t!("desktop_import.help.copied.items"),
            ))
            // The one point that can cost data: both copies share bind mounts.
            .child(callout(
                CalloutKind::Warning,
                t!("desktop_import.help.not_copied.title"),
                section("", &t!("desktop_import.help.not_copied.items")),
                cx,
            ))
            .child(section(
                &t!("desktop_import.help.blocked.title"),
                &t!("desktop_import.help.blocked.items"),
            ))
            .child(section(
                &t!("desktop_import.help.failure.title"),
                &t!("desktop_import.help.failure.items"),
            ))
    }

    /// Below the header: a fixed source toolbar, the container list panel
    /// (its own header with select-all and the filter, then a scrolling body)
    /// and a fixed footer with the import action.
    pub(super) fn render_desktop_import(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.desktop_import;
        let scan_blocked = self.engine.is_none() || self.desktop_import_conflict();
        let unavailable = self.desktop_import_unavailable();
        let busy = state.running || state.scanning;
        let toolbar = div()
            .flex()
            .flex_col()
            .gap_2()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_3()
                    .child(muted(t!("desktop_import.source_label"), cx))
                    .children(
                        [
                            DesktopImportSource::DockerDesktop,
                            DesktopImportSource::RancherDesktop,
                        ]
                        .into_iter()
                        .enumerate()
                        .map(|(index, source)| {
                            let selected = source == state.source;
                            button(("desktop-import-source", index))
                                .when(selected, |this| this.primary())
                                .when(!selected, |this| this.outline())
                                .label(source.label())
                                .disabled(self.desktop_import_conflict())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.select_desktop_source(source, cx)
                                }))
                        }),
                    )
                    .child(div().flex_1())
                    .child(
                        button("scan-desktop-containers")
                            .outline()
                            .icon(IconName::RefreshCw)
                            .loading(state.scanning)
                            .label(if state.scanning {
                                t!(
                                    "desktop_import.progress.reading",
                                    source = state.source.label()
                                )
                                .into_owned()
                            } else {
                                t!("desktop_import.action.scan", source = state.source.label())
                                    .into_owned()
                            })
                            .disabled(scan_blocked)
                            .pointer(!scan_blocked)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.scan_desktop_containers(window, cx)
                            })),
                    ),
            )
            .child(muted(desktop_source_hint(state.source), cx))
            // While scanning or importing, the button and the progress dialog
            // already say so; the generic "busy" reason would only repeat it.
            .when_some(unavailable.clone().filter(|_| !busy), |this, reason| {
                this.child(div().text_sm().text_color(cx.theme().warning).child(reason))
            });

        let body = if state.containers.is_empty() {
            let (title, description) = if state.scanned {
                (
                    t!("desktop_import.empty", source = state.source.label()),
                    t!("desktop_import.list.rescan_hint"),
                )
            } else {
                (
                    t!("desktop_import.list.not_scanned_title"),
                    t!(
                        "desktop_import.list.not_scanned",
                        source = state.source.label()
                    ),
                )
            };
            outlined_panel(cx)
                .flex_1()
                .min_h_0()
                .flex()
                .items_center()
                .justify_center()
                .child(empty_state(title, description, cx))
        } else {
            self.render_desktop_import_list(unavailable.is_some(), cx)
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_4()
            .px_6()
            .pb_6()
            .child(toolbar)
            .child(body)
    }

    fn render_desktop_import_list(&self, import_unavailable: bool, cx: &mut Context<Self>) -> Div {
        let state = &self.desktop_import;
        let busy = state.running || state.scanning;
        let selected = self.selected_desktop_containers();
        let import_blocked = import_unavailable || selected.is_empty();
        let query = self.desktop_import_search.read(cx).value().to_string();
        let all_groups = desktop_import_groups(&state.containers);
        let total = all_groups.len();
        let groups: Vec<DesktopImportGroup> = all_groups
            .into_iter()
            .filter(|group| desktop_group_matches(group, &state.containers, &query))
            .collect();
        let blocked: Vec<bool> = state
            .containers
            .iter()
            .map(|container| self.desktop_container_blocked(container).is_some())
            .collect();
        let eligible: Vec<DesktopImportGroup> = groups
            .iter()
            .filter(|group| desktop_group_importable(group, &blocked))
            .cloned()
            .collect();
        let selection_state = desktop_selection_state(&eligible, &state.containers, &state.checked);
        let selection_disabled = eligible.is_empty() || busy;
        let select_all = gpui_kit::base::Checkbox::new("check-all-desktop-containers")
            .state(selection_state)
            .disabled(selection_disabled)
            .accessibility_label(t!("desktop_import.select_all").into_owned())
            .flex()
            .items_center()
            .gap_2()
            .text_sm()
            .when(selection_disabled, |this| this.opacity(0.5))
            .child(
                div()
                    .size(px(16.))
                    .flex_shrink_0()
                    .border_1()
                    .rounded(px(4.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .border_color(cx.theme().input)
                    .bg(cx.theme().input_background())
                    .when(
                        selection_state != gpui_kit::base::CheckboxState::Unchecked,
                        |this| {
                            this.bg(cx.theme().primary)
                                .border_color(cx.theme().primary)
                                .child(
                                    Icon::new(
                                        if selection_state
                                            == gpui_kit::base::CheckboxState::Indeterminate
                                        {
                                            IconName::Minus
                                        } else {
                                            IconName::Check
                                        },
                                    )
                                    .size(px(12.))
                                    .text_color(cx.theme().primary_foreground),
                                )
                        },
                    ),
            )
            .child(t!("desktop_import.select_all").into_owned())
            .on_change({
                let eligible = eligible.clone();
                let weak = cx.weak_entity();
                move |next, _, _, cx| {
                    _ = weak.update(cx, |this, cx| {
                        if this.desktop_import_running() || this.desktop_import_scanning() {
                            return;
                        }
                        for group in &eligible {
                            for &index in &group.members {
                                let id = &this.desktop_import.containers[index].id;
                                if next == gpui_kit::base::CheckboxState::Checked {
                                    this.desktop_import.checked.insert(id.clone());
                                } else {
                                    this.desktop_import.checked.remove(id);
                                }
                            }
                        }
                        cx.notify();
                    });
                }
            });

        let header = div()
            .flex()
            .items_center()
            .gap_4()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(select_all)
            .child(muted(
                t!(
                    "desktop_import.list.summary",
                    shown = groups.len(),
                    total = total
                ),
                cx,
            ))
            .child(div().flex_1())
            .child(
                div().w(px(280.)).child(
                    Input::new(&self.desktop_import_search)
                        .small()
                        .prefix(Icon::new(IconName::Search).small())
                        .cleanable(true),
                ),
            );

        let rows = div()
            .id("desktop-import-list")
            .flex_1()
            .min_h_0()
            .overflow_y_scrollbar()
            .when(groups.is_empty(), |this| {
                this.child(empty_state(
                    t!("desktop_import.no_match", query = query.trim()),
                    t!("desktop_import.list.no_match_hint"),
                    cx,
                ))
            })
            .children(groups.iter().map(|group| {
                let group_blocked = !desktop_group_importable(group, &blocked);
                let disabled = group_blocked || busy;
                // A blocked entry never counts toward the import,
                // so it is never shown as ticked either.
                let checked = !group_blocked
                    && desktop_group_selected(group, &state.containers, &state.checked);
                let ids: Vec<String> = group
                    .members
                    .iter()
                    .map(|&member| state.containers[member].id.clone())
                    .collect();
                let toggle = cx.listener(move |this, checked: &bool, _, cx| {
                    this.toggle_desktop_containers(&ids, *checked, cx);
                });
                match &group.project {
                    // Compose projects are selected as a unit, so the
                    // checkbox sits on the project row.
                    Some(project) => div()
                        .flex()
                        .flex_col()
                        .flex_shrink_0()
                        .pb_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_3()
                                .px_4()
                                .pt_3()
                                .pb_1()
                                .child(
                                    Checkbox::new(("check-desktop-group", group.members[0]))
                                        .label(
                                            t!("desktop_import.group.title", project = project)
                                                .to_string(),
                                        )
                                        .checked(checked)
                                        .disabled(disabled)
                                        .on_click(toggle),
                                )
                                .child(muted(
                                    t!("desktop_import.group.members", count = group.members.len()),
                                    cx,
                                )),
                        )
                        .children(
                            group.members.iter().map(|&index| {
                                self.desktop_container_row(index, None, cx).pl(px(44.))
                            }),
                        ),
                    None => {
                        let index = group.members[0];
                        let checkbox = Checkbox::new(("check-desktop-container", index))
                            .checked(checked)
                            .disabled(disabled)
                            .on_click(toggle);
                        self.desktop_container_row(index, Some(checkbox), cx)
                            .py_2()
                            .border_b_1()
                            .border_color(cx.theme().border)
                    }
                }
            }));

        let footer = div()
            .flex()
            .items_center()
            .gap_3()
            .child(muted(
                t!("desktop_import.list.selected", count = selected.len()),
                cx,
            ))
            .child(div().flex_1())
            .child(
                button("import-desktop-containers")
                    .primary()
                    .icon(AssetIcon::Import)
                    .label(t!(
                        "desktop_import.action.import_selected",
                        count = selected.len()
                    ))
                    .disabled(import_blocked)
                    .pointer(!import_blocked)
                    .on_click(
                        cx.listener(|this, _, window, cx| this.confirm_desktop_import(window, cx)),
                    ),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                outlined_panel(cx)
                    .flex_1()
                    .min_h_0()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .child(header)
                    .child(rows),
            )
            .child(footer)
    }

    fn toggle_desktop_containers(&mut self, ids: &[String], checked: bool, cx: &mut Context<Self>) {
        if self.desktop_import_running() || self.desktop_import_scanning() {
            return;
        }
        for id in ids {
            if checked {
                self.desktop_import.checked.insert(id.clone());
            } else {
                self.desktop_import.checked.remove(id);
            }
        }
        cx.notify();
    }

    /// One source container on two lines: checkbox (standalone containers
    /// only; Compose members are selected through the project row) and name,
    /// then service, image, state and short source ID; plus the reason when blocked.
    fn desktop_container_row(
        &self,
        index: usize,
        checkbox: Option<Checkbox>,
        cx: &gpui_kit::App,
    ) -> Div {
        let container = &self.desktop_import.containers[index];
        let reason = self.desktop_container_blocked(container);
        let name = container.name.trim_start_matches('/').to_owned();
        let mut meta = Vec::new();
        if let Some(service) = &container.compose_service {
            meta.push(t!("desktop_import.container.service", service = service).into_owned());
        }
        meta.push(
            t!(
                "desktop_import.container.meta",
                image = container.image,
                state = container.state
            )
            .into_owned(),
        );
        let short_id: String = container.id.chars().take(12).collect();
        meta.push(t!("desktop_import.container.source_id", id = short_id).into_owned());
        div()
            .px_4()
            .py_1()
            .flex_shrink_0()
            .flex()
            .items_start()
            .gap_3()
            .when_some(checkbox, |this, checkbox| {
                this.child(div().pt(px(2.)).child(checkbox))
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(div().text_sm().font_medium().child(name))
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .truncate()
                            .child(meta.join(" · ")),
                    )
                    .when_some(reason, |this, reason| {
                        this.child(div().text_xs().text_color(cx.theme().warning).child(
                            t!("desktop_import.container.blocked", reason = reason).to_string(),
                        ))
                    }),
            )
    }
}

fn desktop_import_footer() -> Div {
    // Close sits rightmost; extra actions are appended before it via
    // `flex_row_reverse`.
    div().flex().flex_row_reverse().gap_2().child(
        button("close-desktop-import")
            .primary()
            .label(t!("desktop_import.action.close"))
            .on_click(|_, window, cx| window.close_dialog(cx)),
    )
}

/// Lines of the confirmation's selection list before it collapses into
/// "…and N more".
const CONFIRM_NAME_LINES: usize = 8;

/// Localized connection hint for a desktop import source. The engine-side
/// `connection_hint()` returns a fixed Chinese string; this maps to i18n keys.
fn desktop_source_hint(source: DesktopImportSource) -> std::borrow::Cow<'static, str> {
    match source {
        DesktopImportSource::DockerDesktop => t!("desktop_import.hint.docker_desktop"),
        DesktopImportSource::RancherDesktop => t!("desktop_import.hint.rancher_desktop"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container(id: &str, project: Option<&str>) -> DesktopContainer {
        DesktopContainer {
            id: id.into(),
            compose_project: project.map(str::to_owned),
            ..Default::default()
        }
    }

    fn import_state() -> DesktopImportState {
        DesktopImportState {
            containers: vec![container("a", None), container("b", None)],
            checked: HashSet::from(["a".into(), "b".into()]),
            scanned: true,
            running: true,
            progress: DesktopImportProgress {
                total: 2,
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn failed_import_preserves_source_list_and_selection() {
        let mut state = import_state();
        state.finish_import(Err("import failed".into()));

        assert!(!state.running);
        assert!(state.scanned);
        assert_eq!(state.containers.len(), 2);
        assert_eq!(state.checked, HashSet::from(["a".into(), "b".into()]));
        assert_eq!(state.error.as_deref(), Some("import failed"));
        assert!(state.report.is_none());
    }

    #[test]
    fn reported_failures_preserve_source_list_and_selection() {
        for imported in [vec![], vec!["a".into()]] {
            let mut state = import_state();
            state.finish_import(Ok(DesktopImportReport {
                imported,
                failures: vec!["b: failed".into()],
            }));

            assert!(!state.running);
            assert!(state.scanned);
            assert_eq!(state.containers.len(), 2);
            assert_eq!(state.checked, HashSet::from(["a".into(), "b".into()]));
            assert_eq!(state.report.as_ref().unwrap().failures, ["b: failed"]);
            assert!(state.error.is_none());
        }
    }

    #[test]
    fn successful_import_clears_source_list_and_keeps_report() {
        let mut state = import_state();
        state.finish_import(Ok(DesktopImportReport {
            imported: vec!["a".into(), "b".into()],
            failures: vec![],
        }));

        assert!(!state.running);
        assert!(!state.scanned);
        assert!(state.containers.is_empty());
        assert!(state.checked.is_empty());
        assert_eq!(state.progress.completed, 2);
        assert_eq!(state.report.as_ref().unwrap().imported, ["a", "b"]);
        assert!(state.error.is_none());
    }

    #[test]
    fn compose_members_are_grouped_and_regular_containers_stay_individual() {
        let containers = vec![
            container("a", Some("shop")),
            container("solo", None),
            container("b", Some("shop")),
            container("c", Some("other")),
        ];
        let groups = desktop_import_groups(&containers);
        assert_eq!(groups.len(), 3);
        // Compose projects sort first (by name), standalone containers last.
        assert_eq!(
            groups[0],
            DesktopImportGroup {
                project: Some("other".into()),
                members: vec![3]
            }
        );
        assert_eq!(
            groups[1],
            DesktopImportGroup {
                project: Some("shop".into()),
                members: vec![0, 2]
            }
        );
        assert_eq!(
            groups[2],
            DesktopImportGroup {
                project: None,
                members: vec![1]
            }
        );
    }

    #[test]
    fn name_filter_matches_project_or_member_case_insensitively() {
        let mut containers = vec![
            container("a", Some("Shop")),
            container("b", Some("Shop")),
            container("c", None),
        ];
        containers[0].name = "shop-web-1".into();
        containers[1].name = "shop-db-1".into();
        containers[2].name = "/Redis".into();
        let groups = desktop_import_groups(&containers);
        let matching = |query: &str| -> Vec<usize> {
            groups
                .iter()
                .enumerate()
                .filter(|(_, group)| desktop_group_matches(group, &containers, query))
                .map(|(index, _)| index)
                .collect()
        };
        assert_eq!(matching(""), [0, 1]);
        assert_eq!(matching("  "), [0, 1]);
        assert_eq!(matching("SHOP"), [0]);
        assert_eq!(matching("db"), [0]);
        assert_eq!(matching("redis"), [1]);
        assert_eq!(matching("nothing"), Vec::<usize>::new());
    }

    #[test]
    fn select_all_reflects_none_partial_and_all_eligible_containers() {
        use gpui_kit::base::CheckboxState;

        let containers = vec![
            container("a", None),
            container("b", None),
            container("blocked", None),
        ];
        let groups = desktop_import_groups(&containers);
        let eligible = &groups[..2];
        let mut checked = HashSet::new();
        assert_eq!(
            desktop_selection_state(eligible, &containers, &checked),
            CheckboxState::Unchecked
        );
        checked.insert("a".into());
        assert_eq!(
            desktop_selection_state(eligible, &containers, &checked),
            CheckboxState::Indeterminate
        );
        checked.insert("b".into());
        assert_eq!(
            desktop_selection_state(eligible, &containers, &checked),
            CheckboxState::Checked
        );
        checked.clear();
        checked.insert("blocked".into());
        assert_eq!(
            desktop_selection_state(eligible, &containers, &checked),
            CheckboxState::Unchecked
        );
        assert_eq!(
            desktop_selection_state(&[], &containers, &checked),
            CheckboxState::Unchecked
        );
    }

    #[test]
    fn select_all_is_indeterminate_for_a_selected_compose_group() {
        use gpui_kit::base::CheckboxState;

        let containers = vec![
            container("web", Some("shop")),
            container("db", Some("shop")),
            container("solo", None),
        ];
        let groups = desktop_import_groups(&containers);
        let checked = HashSet::from(["web".into(), "db".into()]);
        assert_eq!(
            desktop_selection_state(&groups, &containers, &checked),
            CheckboxState::Indeterminate
        );
    }

    #[test]
    fn compose_selection_and_blocking_apply_to_the_whole_group() {
        let containers = vec![
            container("a", Some("shop")),
            container("b", Some("shop")),
            container("solo", None),
        ];
        let groups = desktop_import_groups(&containers);
        let mut checked = HashSet::new();
        checked.insert("a".to_owned());
        assert!(!desktop_group_selected(&groups[0], &containers, &checked));
        checked.insert("b".to_owned());
        assert!(desktop_group_selected(&groups[0], &containers, &checked));
        assert!(desktop_group_importable(&groups[0], &[false, false, true]));
        assert!(!desktop_group_importable(&groups[0], &[false, true, false]));
        assert!(desktop_group_importable(&groups[1], &[true, true, false]));
    }
}

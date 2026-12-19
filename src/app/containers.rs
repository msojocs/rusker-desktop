use std::{cmp::Ordering, rc::Rc};

use gpui_kit::component::popover::Popover;
use gpui_kit::component::table::{Column, ColumnSort, DataTable, TableDelegate, TableState};
use gpui_kit::{AnyElement, WeakEntity};
use rusker_desktop::format::port_links;

use super::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ContainerSortKey {
    Name,
    Id,
    Image,
    Ports,
    Cpu,
    Memory,
    Created,
}

/// Column order of the container list; `None` in the app keeps the engine's
/// order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct ContainerSort {
    pub(super) key: ContainerSortKey,
    pub(super) descending: bool,
}

/// Latest CPU percentage (if known) and memory bytes of a running container.
pub(super) type ContainerUsage = (Option<f64>, u64);

#[derive(Clone, Debug, PartialEq, PartialOrd)]
enum SortValue {
    Text(String),
    Number(f64),
}

impl ContainerSort {
    fn container_value(
        self,
        container: &ContainerSummary,
        usage: &dyn Fn(&ContainerSummary) -> Option<ContainerUsage>,
    ) -> Option<SortValue> {
        let text = |value: &str| Some(SortValue::Text(value.to_lowercase()));
        match self.key {
            ContainerSortKey::Name => text(&container.name),
            ContainerSortKey::Id => text(&container.id),
            ContainerSortKey::Image => text(&container.image),
            ContainerSortKey::Ports => container
                .ports
                .iter()
                .filter_map(|port| port.public_port)
                .min()
                .map(|port| SortValue::Number(port.into())),
            ContainerSortKey::Cpu => usage(container)
                .and_then(|(cpu, _)| cpu)
                .map(SortValue::Number),
            ContainerSortKey::Memory => {
                usage(container).map(|(_, memory)| SortValue::Number(memory as f64))
            }
            ContainerSortKey::Created => Some(SortValue::Number(container.created as f64)),
        }
    }

    /// A Compose project sorts by what its row shows: the project name,
    /// summed usage and the newest service. For columns the row leaves empty
    /// it takes its first service's value once the services are sorted.
    fn project_value(
        self,
        project: &str,
        containers: &[ContainerSummary],
        usage: &dyn Fn(&ContainerSummary) -> Option<ContainerUsage>,
    ) -> Option<SortValue> {
        let usages = || containers.iter().filter_map(usage);
        match self.key {
            ContainerSortKey::Name => Some(SortValue::Text(project.to_lowercase())),
            ContainerSortKey::Cpu => usages()
                .map(|(cpu, _)| cpu)
                .reduce(|total, cpu| Some(total? + cpu?))
                .flatten()
                .map(SortValue::Number),
            ContainerSortKey::Memory => usages()
                .map(|(_, memory)| memory as f64)
                .reduce(|total, memory| total + memory)
                .map(SortValue::Number),
            ContainerSortKey::Created => containers
                .iter()
                .map(|container| container.created)
                .max()
                .map(|created| SortValue::Number(created as f64)),
            ContainerSortKey::Id | ContainerSortKey::Image | ContainerSortKey::Ports => containers
                .first()
                .and_then(|container| self.container_value(container, usage)),
        }
    }

    /// Values sort in the chosen direction; rows without one (stopped
    /// containers for CPU and memory, no published ports) stay last. Ties keep
    /// the engine's order.
    fn compare(self, a: &Option<SortValue>, b: &Option<SortValue>) -> Ordering {
        match (a, b) {
            (Some(a), Some(b)) => {
                let ordering = a.partial_cmp(b).unwrap_or(Ordering::Equal);
                if self.descending {
                    ordering.reverse()
                } else {
                    ordering
                }
            }
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (None, None) => Ordering::Equal,
        }
    }

    /// Sorts top-level rows, and the services inside each Compose project.
    pub(super) fn apply(
        self,
        items: &mut [ContainerListItem],
        usage: &dyn Fn(&ContainerSummary) -> Option<ContainerUsage>,
    ) {
        for item in items.iter_mut() {
            if let ContainerListItem::ComposeProject { containers, .. } = item {
                containers.sort_by_cached_key(|container| {
                    SortKey(self, self.container_value(container, usage))
                });
            }
        }
        items.sort_by_cached_key(|item| {
            let value = match item {
                ContainerListItem::Container(container) => self.container_value(container, usage),
                ContainerListItem::ComposeProject {
                    project,
                    containers,
                } => self.project_value(project, containers, usage),
            };
            SortKey(self, value)
        });
    }
}

/// Adapter so `sort_by_cached_key` can use [`ContainerSort::compare`].
struct SortKey(ContainerSort, Option<SortValue>);

impl PartialEq for SortKey {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for SortKey {}

impl PartialOrd for SortKey {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for SortKey {
    fn cmp(&self, other: &Self) -> Ordering {
        self.0.compare(&self.1, &other.1)
    }
}

#[derive(Clone, Copy)]
pub(super) enum ContainerEmpty {
    /// No containers at all; `offer_import` adds the desktop import entry.
    All {
        offer_import: bool,
    },
    Running,
    Filtered,
}

pub(super) struct ContainerTables {
    main: Entity<TableState<ContainerTable>>,
    actions: Entity<TableState<ContainerActionsTable>>,
}

impl ContainerTables {
    pub(super) fn new(
        weak: WeakEntity<RuskerApp>,
        window: &mut Window,
        cx: &mut Context<RuskerApp>,
    ) -> Self {
        let main = cx.new(|cx| {
            TableState::new(ContainerTable::new(weak.clone()), window, cx)
                .row_selectable(false)
                .col_selectable(false)
                .col_movable(false)
        });
        let vertical_scroll_handle = main.read(cx).vertical_scroll_handle.clone();
        let actions = cx.new(|cx| {
            let mut state = TableState::new(ContainerActionsTable::new(weak), window, cx)
                .row_selectable(false)
                .col_selectable(false)
                .col_movable(false)
                .sortable(false);
            state.vertical_scroll_handle = vertical_scroll_handle;
            state
        });
        Self { main, actions }
    }

    pub(super) fn render(
        &self,
        rows: Vec<ContainerListItem>,
        empty: ContainerEmpty,
        expanded: &HashSet<String>,
        sort: Option<ContainerSort>,
        cx: &mut Context<RuskerApp>,
    ) -> Div {
        let rows = Rc::new(expand_container_rows(rows, expanded));
        let now = OffsetDateTime::now_utc().unix_timestamp();
        self.main.update(cx, |table, _| {
            let delegate = table.delegate_mut();
            delegate.rows = rows.clone();
            delegate.sort = sort;
            delegate.now = now;
            delegate.empty = empty;
        });
        self.actions.update(cx, |table, _| {
            table.delegate_mut().rows = rows;
        });

        let horizontal_scroll = self.main.read(cx).horizontal_scroll_handle.clone();
        let horizontal_content_width = {
            let table = self.main.read(cx);
            // Include DataTable's default 12px trailing cell.
            (0..ContainerTable::COLUMNS_COUNT)
                .filter_map(|col_ix| table.col_width(col_ix))
                .sum::<Pixels>()
                + px(12.)
        };
        div()
            .rounded_lg()
            .border_1()
            .border_color(cx.theme().border)
            .flex_1()
            .min_h_0()
            .flex()
            .overflow_hidden()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(
                        div().flex_1().min_h_0().child(
                            DataTable::new(&self.main)
                                .bordered(false)
                                .with_size(Size::Large)
                                .header_row_height(Size::Large.table_row_height())
                                .scrollbar_visible(true, false)
                                .accessibility_label(t!("app.page.containers")),
                        ),
                    )
                    .child(table_horizontal_scrollbar(
                        &horizontal_scroll,
                        Some(horizontal_content_width),
                    )),
            )
            .child(
                div()
                    .w(px(CONTAINER_ACTIONS_COLUMN))
                    .flex_shrink_0()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .border_l_1()
                    .border_color(cx.theme().border)
                    .child(
                        div().flex_1().min_h_0().child(
                            DataTable::new(&self.actions)
                                .bordered(false)
                                .with_size(Size::Large)
                                .header_row_height(Size::Large.table_row_height())
                                .scrollbar_visible(false, false)
                                .accessibility_label(t!("app.actions")),
                        ),
                    )
                    .child(div().h(Scrollbar::width()).flex_shrink_0()),
            )
    }
}

fn expand_container_rows(
    rows: Vec<ContainerListItem>,
    expanded: &HashSet<String>,
) -> Vec<ContainerListItem> {
    rows.into_iter()
        .flat_map(|row| match row {
            ContainerListItem::ComposeProject {
                project,
                containers,
            } => {
                let is_expanded = expanded.contains(&project);
                let mut items = vec![ContainerListItem::ComposeProject {
                    project,
                    containers: containers.clone(),
                }];
                if is_expanded {
                    items.extend(
                        containers
                            .into_iter()
                            .map(|container| ContainerListItem::Container(Box::new(container))),
                    );
                }
                items
            }
            row => vec![row],
        })
        .collect()
}

struct ContainerTable {
    weak: WeakEntity<RuskerApp>,
    rows: Rc<Vec<ContainerListItem>>,
    sort: Option<ContainerSort>,
    now: i64,
    empty: ContainerEmpty,
}

impl ContainerTable {
    const COLUMNS_COUNT: usize = 10;

    fn new(weak: WeakEntity<RuskerApp>) -> Self {
        Self {
            weak,
            rows: Rc::new(Vec::new()),
            sort: None,
            now: 0,
            empty: ContainerEmpty::All {
                offer_import: false,
            },
        }
    }

    fn sort_key(col_ix: usize) -> Option<ContainerSortKey> {
        Some(match col_ix {
            3 => ContainerSortKey::Name,
            4 => ContainerSortKey::Id,
            5 => ContainerSortKey::Image,
            6 => ContainerSortKey::Ports,
            7 => ContainerSortKey::Cpu,
            8 => ContainerSortKey::Memory,
            9 => ContainerSortKey::Created,
            _ => return None,
        })
    }

    fn sort_column(&self, col_ix: usize) -> ColumnSort {
        match self.sort {
            Some(sort) if Self::sort_key(col_ix) == Some(sort.key) => {
                if sort.descending {
                    ColumnSort::Descending
                } else {
                    ColumnSort::Ascending
                }
            }
            _ => ColumnSort::Default,
        }
    }

    fn row(&self, row_ix: usize) -> &ContainerListItem {
        &self.rows[row_ix]
    }

    fn container_cell(
        &self,
        row_ix: usize,
        col_ix: usize,
        container: &ContainerSummary,
        nested: bool,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let Some(app) = self.weak.upgrade() else {
            return div().into_any_element();
        };
        let app = app.read(cx);
        let running = container.is_running();
        let paused = container.state.eq_ignore_ascii_case("paused");
        match col_ix {
            0 => {
                let id = container.id.clone();
                let weak = self.weak.clone();
                table_control_cell()
                    .child(
                        Checkbox::new(("check-container", row_ix))
                            .checked(app.containers_checked.contains(&container.id))
                            .on_click(move |checked: &bool, _, cx| {
                                _ = weak.update(cx, |this, cx| {
                                    if *checked {
                                        this.containers_checked.insert(id.clone());
                                    } else {
                                        this.containers_checked.remove(&id);
                                    }
                                    cx.stop_propagation();
                                    cx.notify();
                                });
                            }),
                    )
                    .into_any_element()
            }
            1 => table_control_cell().into_any_element(),
            2 => {
                let tooltip = if container.status.trim().is_empty() {
                    container.state.clone()
                } else {
                    container.status.clone()
                };
                table_control_cell()
                    .id(("container-state", row_ix))
                    .child(state_dot(running, paused, cx))
                    .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                    .into_any_element()
            }
            3 => div()
                .min_w_0()
                .truncate()
                .text_color(cx.theme().foreground)
                .font_normal()
                .when(nested, |this| this.pl_4())
                .child(container_list_name(container, nested))
                .into_any_element(),
            4 => {
                let id = container.id.clone();
                div()
                    .id(("copy-container-id", row_ix))
                    .cursor_pointer()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .hover(|style| style.underline())
                    .tooltip(|window, cx| {
                        Tooltip::new(t!("app.copy_container_id").into_owned()).build(window, cx)
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        cx.write_to_clipboard(ClipboardItem::new_string(id.clone()));
                    })
                    .child(short_id(&container.id))
                    .into_any_element()
            }
            5 => {
                let image_container = container.clone();
                let weak = self.weak.clone();
                div()
                    .id(("open-container-image", row_ix))
                    .min_w_0()
                    .truncate()
                    .cursor_pointer()
                    .text_color(cx.theme().primary)
                    .hover(|style| style.underline())
                    .tooltip(|window, cx| {
                        Tooltip::new(t!("app.view_image").into_owned()).build(window, cx)
                    })
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        _ = weak.update(cx, |this, cx| {
                            this.open_container_image(&image_container, cx);
                        });
                    })
                    .child(container.image.clone())
                    .into_any_element()
            }
            6 => container_ports_cell(row_ix, &container.ports, running, cx),
            7 => {
                let usage = if running {
                    app.container_stats
                        .latest(&container.id)
                        .and_then(|stats| stats.cpu_percent)
                        .map_or_else(
                            || "N/A".into(),
                            |value| container_detail::format_cpu(Some(value)),
                        )
                } else {
                    "—".into()
                };
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(usage)
                    .into_any_element()
            }
            8 => {
                let usage = if running {
                    app.container_stats.latest(&container.id).map_or_else(
                        || "N/A".into(),
                        |stats| format_memory_usage(stats.memory_bytes, stats.memory_limit),
                    )
                } else {
                    "—".into()
                };
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(usage)
                    .into_any_element()
            }
            9 => div()
                .child(format_relative(container.created, self.now))
                .into_any_element(),
            _ => div().into_any_element(),
        }
    }

    fn compose_cell(
        &self,
        row_ix: usize,
        col_ix: usize,
        project: &str,
        containers: &[ContainerSummary],
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let Some(app) = self.weak.upgrade() else {
            return div().into_any_element();
        };
        let app = app.read(cx);
        let collapsed = !app.compose_projects_expanded.contains(project);
        let running = containers
            .iter()
            .filter(|container| container.is_running())
            .count();
        let paused = containers
            .iter()
            .any(|container| container.state.eq_ignore_ascii_case("paused"));
        match col_ix {
            0 => {
                let visible_ids: Vec<String> = containers
                    .iter()
                    .map(|container| container.id.clone())
                    .collect();
                let all_checked = !containers.is_empty()
                    && containers
                        .iter()
                        .all(|container| app.containers_checked.contains(&container.id));
                let weak = self.weak.clone();
                table_control_cell()
                    .child(
                        Checkbox::new((
                            ElementId::from("check-compose-project"),
                            project.to_string(),
                        ))
                        .checked(all_checked)
                        .on_click(move |checked: &bool, _, cx| {
                            _ = weak.update(cx, |this, cx| {
                                for id in &visible_ids {
                                    if *checked {
                                        this.containers_checked.insert(id.clone());
                                    } else {
                                        this.containers_checked.remove(id);
                                    }
                                }
                                cx.stop_propagation();
                                cx.notify();
                            });
                        }),
                    )
                    .into_any_element()
            }
            1 => {
                let tooltip = if collapsed {
                    t!("app.containers.expand_compose").into_owned()
                } else {
                    t!("app.containers.collapse_compose").into_owned()
                };
                let project = project.to_string();
                let weak = self.weak.clone();
                table_control_cell()
                    .id((
                        ElementId::from("compose-project-toggle"),
                        project.to_string(),
                    ))
                    .text_color(cx.theme().primary)
                    .child(
                        Icon::new(if collapsed {
                            IconName::ChevronRight
                        } else {
                            IconName::ChevronDown
                        })
                        .small(),
                    )
                    .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        _ = weak.update(cx, |this, cx| {
                            if !this.compose_projects_expanded.remove(&project) {
                                this.compose_projects_expanded.insert(project.clone());
                            }
                            cx.notify();
                        });
                    })
                    .into_any_element()
            }
            2 => {
                let tooltip = t!(
                    "app.containers.summary",
                    running = running,
                    total = containers.len()
                )
                .into_owned();
                table_control_cell()
                    .id((
                        ElementId::from("compose-project-state"),
                        project.to_string(),
                    ))
                    .child(state_dot(running > 0, paused, cx))
                    .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
                    .into_any_element()
            }
            3 => div()
                .flex()
                .items_center()
                .text_color(cx.theme().foreground)
                .font_normal()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .child(project.to_string()),
                )
                .child(div().flex_shrink_0().text_xs().child(
                    t!("app.containers.compose_services", count = containers.len()).into_owned(),
                ))
                .into_any_element(),
            4..=6 => div()
                .text_color(cx.theme().muted_foreground)
                .child("—")
                .into_any_element(),
            7 => {
                let latest_stats: Vec<_> = containers
                    .iter()
                    .filter(|container| container.is_running())
                    .filter_map(|container| app.container_stats.latest(&container.id))
                    .collect();
                let cpu_total = latest_stats.iter().try_fold(0.0, |total, stats| {
                    stats.cpu_percent.map(|value| total + value)
                });
                let usage = if running == 0 {
                    "—".into()
                } else {
                    cpu_total.map_or_else(
                        || "N/A".into(),
                        |total| container_detail::format_cpu(Some(total)),
                    )
                };
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(usage)
                    .into_any_element()
            }
            8 => {
                let latest_stats: Vec<_> = containers
                    .iter()
                    .filter(|container| container.is_running())
                    .filter_map(|container| app.container_stats.latest(&container.id))
                    .collect();
                let usage = if running == 0 {
                    "—".into()
                } else if latest_stats.is_empty() {
                    "N/A".into()
                } else {
                    let used = latest_stats.iter().fold(0u64, |total, stats| {
                        total.saturating_add(stats.memory_bytes)
                    });
                    format_memory_usage(used, app.snapshot.engine.memory_bytes)
                };
                div()
                    .text_color(cx.theme().muted_foreground)
                    .child(usage)
                    .into_any_element()
            }
            9 => {
                let created = containers
                    .iter()
                    .map(|container| container.created)
                    .max()
                    .unwrap_or_default();
                div()
                    .child(format_relative(created, self.now))
                    .into_any_element()
            }
            _ => {
                let _ = row_ix;
                div().into_any_element()
            }
        }
    }
}

impl TableDelegate for ContainerTable {
    fn columns_count(&self, _: &App) -> usize {
        Self::COLUMNS_COUNT
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        let narrow = |key, name, width| {
            Column::new(key, name)
                .width(px(width))
                .resizable(false)
                .selectable(false)
                .p_0()
        };
        let column = match col_ix {
            0 => return narrow("check", "", TABLE_CHECK_COLUMN),
            1 => return narrow("expand", "", CONTAINER_EXPAND_COLUMN),
            2 => return narrow("status", "", TABLE_STATUS_COLUMN),
            3 => Column::new("name", t!("app.name"))
                .width(px(CONTAINER_NAME_COLUMN))
                .min_width(px(80.)),
            4 => Column::new("id", t!("app.container_id"))
                .width(px(CONTAINER_ID_COLUMN))
                .min_width(px(72.)),
            5 => Column::new("image", t!("app.image"))
                .width(px(CONTAINER_IMAGE_COLUMN))
                .min_width(px(80.)),
            6 => Column::new("ports", t!("app.ports"))
                .width(px(CONTAINER_PORTS_COLUMN))
                .min_width(px(64.)),
            7 => Column::new("cpu", t!("app.containers.cpu"))
                .width(px(CONTAINER_CPU_COLUMN))
                .min_width(px(96.)),
            8 => Column::new("memory", t!("app.containers.memory"))
                .width(px(CONTAINER_MEMORY_COLUMN))
                .min_width(px(96.)),
            9 => Column::new("created", t!("app.created"))
                .width(px(CONTAINER_CREATED_COLUMN))
                .min_width(px(72.)),
            _ => unreachable!(),
        };
        column.sort(self.sort_column(col_ix))
    }

    fn perform_sort(
        &mut self,
        col_ix: usize,
        sort: ColumnSort,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        let Some(key) = Self::sort_key(col_ix) else {
            return;
        };
        self.sort = match sort {
            ColumnSort::Ascending => Some(ContainerSort {
                key,
                descending: false,
            }),
            ColumnSort::Descending => Some(ContainerSort {
                key,
                descending: true,
            }),
            // Leaving a column's sort returns to the engine's order.
            ColumnSort::Default => None,
        };
        let sort = self.sort;
        // The list re-sorts on the next render, with the latest stats.
        _ = self.weak.update(cx, |this, cx| {
            this.containers_sort = sort;
            cx.notify();
        });
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let cell = if col_ix < 3 {
            table_control_header_cell(self.column(col_ix, cx).width, cx)
        } else {
            centered_container_cell()
        };
        if col_ix != 0 {
            return cell
                .child(self.column(col_ix, cx).name.clone())
                .into_any_element();
        }
        let visible_ids: Vec<String> = self
            .rows
            .iter()
            .flat_map(|row| match row {
                ContainerListItem::Container(container) => vec![container.id.clone()],
                ContainerListItem::ComposeProject { containers, .. } => containers
                    .iter()
                    .map(|container| container.id.clone())
                    .collect(),
            })
            .collect();
        let all_checked = !visible_ids.is_empty()
            && self.weak.upgrade().is_some_and(|app| {
                visible_ids
                    .iter()
                    .all(|id| app.read(cx).containers_checked.contains(id))
            });
        let weak = self.weak.clone();
        cell.child(
            Checkbox::new("check-all-containers")
                .checked(all_checked)
                .tooltip(t!("app.select_all"))
                .disabled(visible_ids.is_empty())
                .on_click(move |checked: &bool, _, cx| {
                    _ = weak.update(cx, |this, cx| {
                        for id in &visible_ids {
                            if *checked {
                                this.containers_checked.insert(id.clone());
                            } else {
                                this.containers_checked.remove(id);
                            }
                        }
                        cx.stop_propagation();
                        cx.notify();
                    });
                }),
        )
        .into_any_element()
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let row = self.row(row_ix).clone();
        let weak = self.weak.clone();
        let checked = match &row {
            ContainerListItem::Container(container) => self
                .weak
                .upgrade()
                .is_some_and(|app| app.read(cx).containers_checked.contains(&container.id)),
            ContainerListItem::ComposeProject { .. } => false,
        };
        div()
            .id(("container-table-row", row_ix))
            .text_sm()
            .cursor_pointer()
            .when(checked, |this| this.bg(cx.theme().accent))
            .on_click(move |_, _, cx| activate_container_row(&weak, &row, cx))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        match self.row(row_ix).clone() {
            ContainerListItem::Container(container) => {
                let nested = self.rows.iter().any(|row| match row {
                    ContainerListItem::ComposeProject { containers, .. } => {
                        containers.iter().any(|nested| nested.id == container.id)
                    }
                    _ => false,
                });
                self.container_cell(row_ix, col_ix, &container, nested, cx)
            }
            ContainerListItem::ComposeProject {
                project,
                containers,
            } => self.compose_cell(row_ix, col_ix, &project, &containers, cx),
        }
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let (title, hint) = match self.empty {
            ContainerEmpty::All { .. } => (
                t!("app.empty.no_containers"),
                t!("app.empty.no_containers_hint"),
            ),
            ContainerEmpty::Running => {
                (t!("app.empty.no_running"), t!("app.empty.no_running_hint"))
            }
            ContainerEmpty::Filtered => {
                (t!("app.empty.no_matches"), t!("app.empty.no_matches_hint"))
            }
        };
        let offer_import = matches!(self.empty, ContainerEmpty::All { offer_import: true });
        let weak = self.weak.clone();
        empty_state(title, hint, cx)
            .when(offer_import, |this| {
                // First-run guide: existing Docker Desktop users can bring
                // their containers over instead of starting from scratch.
                this.child(
                    div()
                        .mt_4()
                        .flex()
                        .flex_col()
                        .items_center()
                        .gap_3()
                        .child(muted(t!("desktop_import.guide.body"), cx))
                        .child(
                            button("empty-open-desktop-import")
                                .outline()
                                .icon(AssetIcon::Import)
                                .label(t!("desktop_import.guide.action"))
                                .on_click(move |_, _, cx| {
                                    _ = weak.update(cx, |this, cx| this.open_desktop_import(cx));
                                }),
                        ),
                )
            })
            .into_any_element()
    }
}

struct ContainerActionsTable {
    weak: WeakEntity<RuskerApp>,
    rows: Rc<Vec<ContainerListItem>>,
}

impl ContainerActionsTable {
    fn new(weak: WeakEntity<RuskerApp>) -> Self {
        Self {
            weak,
            rows: Rc::new(Vec::new()),
        }
    }

    fn compose_actions(
        &self,
        row_ix: usize,
        project: &str,
        cx: &mut Context<TableState<Self>>,
    ) -> AnyElement {
        let Some(app) = self.weak.upgrade() else {
            return div().into_any_element();
        };
        let app = app.read(cx);
        let containers: Vec<_> = app
            .snapshot
            .containers
            .iter()
            .filter(|container| container.compose_project.as_deref() == Some(project))
            .cloned()
            .collect();
        let action = compose_detail::compose_primary_action(&containers);
        let busy = app.busy.is_some();
        let action_busy = app.compose_project_action_busy(project);
        let toggle_project = project.to_string();
        let toggle_weak = self.weak.clone();
        let menu_project = project.to_string();
        let menu_weak = self.weak.clone();
        let remove_project = project.to_string();
        let remove_weak = self.weak.clone();
        centered_container_cell()
            .px_2()
            .gap_1()
            .child(
                list_action_button(
                    ("toggle-compose-project-row", row_ix),
                    cx.theme().primary,
                    cx,
                )
                .small()
                .icon(if action == ContainerAction::Stop {
                    IconName::Square
                } else {
                    IconName::Play
                })
                .tooltip(action.label())
                .disabled(action_busy || containers.is_empty())
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    _ = toggle_weak.update(cx, |this, cx| {
                        this.start_compose_project_action(toggle_project.clone(), action, cx)
                    });
                }),
            )
            .child(
                list_action_button(("compose-project-more", row_ix), cx.theme().primary, cx)
                    .small()
                    .icon(IconName::EllipsisVertical)
                    .tooltip(t!("app.more"))
                    .disabled(busy)
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, cx| {
                        compose_detail::compose_project_menu(
                            menu,
                            &menu_project,
                            menu_weak.clone(),
                            cx,
                        )
                    }),
            )
            .child(
                list_action_button(
                    ("remove-compose-project-row", row_ix),
                    cx.theme().danger,
                    cx,
                )
                .small()
                .icon(Icon::new(AssetIcon::Trash).text_color(cx.theme().danger))
                .tooltip(t!("app.delete"))
                .disabled(busy || containers.is_empty())
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    _ = remove_weak.update(cx, |this, cx| {
                        this.confirm_remove_compose_project(remove_project.clone(), window, cx);
                    });
                }),
            )
            .into_any_element()
    }
}

impl TableDelegate for ContainerActionsTable {
    fn columns_count(&self, _: &App) -> usize {
        1
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, _: usize, _: &App) -> Column {
        Column::new("actions", t!("app.actions"))
            .width(px(CONTAINER_ACTIONS_COLUMN))
            .resizable(false)
            .selectable(false)
            .p_0()
    }

    fn render_th(
        &mut self,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        centered_container_cell()
            .pl(px(10.))
            .child(self.column(col_ix, cx).name.clone())
    }

    fn render_tr(
        &mut self,
        row_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> Stateful<Div> {
        let row = self.rows[row_ix].clone();
        let weak = self.weak.clone();
        let checked = match &row {
            ContainerListItem::Container(container) => self
                .weak
                .upgrade()
                .is_some_and(|app| app.read(cx).containers_checked.contains(&container.id)),
            ContainerListItem::ComposeProject { .. } => false,
        };
        div()
            .id(("container-action-row", row_ix))
            .text_sm()
            .cursor_pointer()
            .when(checked, |this| this.bg(cx.theme().accent))
            .on_click(move |_, _, cx| activate_container_row(&weak, &row, cx))
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        _: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let container = match &self.rows[row_ix] {
            ContainerListItem::Container(container) => container.clone(),
            ContainerListItem::ComposeProject { project, .. } => {
                return self.compose_actions(row_ix, project, cx);
            }
        };
        let action = container.toggle_action();
        let app = self.weak.upgrade();
        let busy = app.as_ref().is_some_and(|app| app.read(cx).busy.is_some());
        let action_busy = app
            .as_ref()
            .is_some_and(|app| app.read(cx).container_action_busy(&container.id));
        let toggle_id = container.id.clone();
        let toggle_weak = self.weak.clone();
        let menu_container = container.clone();
        let menu_weak = self.weak.clone();
        let remove_container = container.clone();
        let remove_weak = self.weak.clone();
        centered_container_cell()
            .px_2()
            .gap_1()
            .child(
                list_action_button(("toggle-container", row_ix), cx.theme().primary, cx)
                    .small()
                    .icon(if action == ContainerAction::Stop {
                        IconName::Square
                    } else {
                        IconName::Play
                    })
                    .tooltip(action.label())
                    .disabled(action_busy)
                    .on_click(move |_, _, cx| {
                        cx.stop_propagation();
                        _ = toggle_weak.update(cx, |this, cx| {
                            this.start_container_action(toggle_id.clone(), action, cx);
                        });
                    }),
            )
            .child(
                list_action_button(("container-more", row_ix), cx.theme().primary, cx)
                    .small()
                    .icon(IconName::EllipsisVertical)
                    .disabled(busy)
                    .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, _, _| {
                        container_menu(menu, &menu_container, menu_weak.clone())
                    }),
            )
            .child(
                list_action_button(("remove-container-row", row_ix), cx.theme().danger, cx)
                    .small()
                    .icon(Icon::new(AssetIcon::Trash).text_color(cx.theme().danger))
                    .tooltip(t!("app.delete"))
                    .disabled(busy)
                    .on_click(move |_, window, cx| {
                        cx.stop_propagation();
                        _ = remove_weak.update(cx, |this, cx| {
                            this.confirm_remove_container(&remove_container, window, cx);
                        });
                    }),
            )
            .into_any_element()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        div().size_full().into_any_element()
    }
}

fn activate_container_row(weak: &WeakEntity<RuskerApp>, row: &ContainerListItem, cx: &mut App) {
    match row {
        ContainerListItem::Container(container) => {
            let id = container.id.clone();
            _ = weak.update(cx, |this, cx| this.select_container(id, cx));
        }
        ContainerListItem::ComposeProject { project, .. } => {
            let project = project.clone();
            _ = weak.update(cx, |this, cx| this.select_compose_project(project, cx));
        }
    }
}

/// Ports column: the first port as a link (published TCP ports open in the
/// browser) and, with more ports, a "+N" opening the full list. A stopped
/// container shows its configured ports as plain text: nothing listens yet.
fn container_ports_cell(
    row_ix: usize,
    ports: &[rusker_desktop::model::PortMapping],
    running: bool,
    cx: &App,
) -> AnyElement {
    let mut links = port_links(ports);
    if !running {
        for link in &mut links {
            link.url = None;
        }
    }
    let Some(first) = links.first() else {
        return div()
            .text_color(cx.theme().muted_foreground)
            .child("—")
            .into_any_element();
    };
    let first = port_link(("container-port", row_ix), first, cx);
    if links.len() == 1 {
        return div().min_w_0().child(first).into_any_element();
    }
    let count = links.len();
    // One line: table rows have a fixed height, so the remaining ports sit
    // behind a compact "+N" on the same line instead of a second row.
    div()
        .min_w_0()
        .flex()
        .items_center()
        .gap_2()
        .child(div().min_w_0().child(first))
        .child(
            // Keep clicks in the popover trigger from opening the container.
            div()
                .id(("container-ports-more", row_ix))
                .flex_shrink_0()
                .on_click(|_, _, cx| cx.stop_propagation())
                .child(
                    Popover::new(("container-ports-popover", row_ix))
                        .anchor(Anchor::TopLeft)
                        .trigger(
                            button(("container-ports-all", row_ix))
                                .link()
                                .xsmall()
                                .px_0()
                                .label(format!("+{}", count - 1))
                                .tooltip(
                                    t!("app.containers.show_all_ports", count = count).into_owned(),
                                ),
                        )
                        .content(move |_, _, cx| {
                            div().flex().flex_col().gap_2().children(
                                links.iter().enumerate().map(|(ix, link)| {
                                    port_link(("container-port-all", ix), link, cx)
                                }),
                            )
                        }),
                ),
        )
        .into_any_element()
}

/// A port label; published TCP ports open their address in the browser.
fn port_link(
    id: impl Into<ElementId>,
    link: &rusker_desktop::format::PortLink,
    cx: &App,
) -> AnyElement {
    let label = div().truncate().child(link.label.clone());
    let Some(url) = link.url.clone() else {
        return div().flex().min_w_0().child(label).into_any_element();
    };
    let tooltip = url.clone();
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .cursor_pointer()
        .text_color(cx.theme().primary)
        .hover(|style| style.underline())
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.open_url(&url);
        })
        .child(label)
        .child(Icon::new(AssetIcon::ExternalLink).xsmall().flex_shrink_0())
        .into_any_element()
}

fn centered_container_cell() -> Div {
    // Percentage heights are not resolved on the table's first layout pass.
    // Use the same definite height as Size::Large so controls start centered.
    div()
        .w_full()
        .h(Size::Large.table_row_height())
        .flex()
        .items_center()
}

fn state_dot(running: bool, paused: bool, cx: &App) -> Div {
    let color = if running {
        cx.theme().success
    } else if paused {
        cx.theme().warning
    } else {
        cx.theme().muted_foreground
    };
    if running || paused {
        div().size(px(8.)).rounded_full().bg(color)
    } else {
        div()
            .size(px(8.))
            .rounded_full()
            .border_1()
            .border_color(color)
    }
}

#[cfg(test)]
mod tests {
    use super::{expand_container_rows, ContainerSort, ContainerSortKey};
    use crate::app::{group_container_list, ContainerListItem};
    use rusker_desktop::model::{ContainerSummary, PortMapping};
    use std::collections::HashSet;

    fn container(id: &str) -> ContainerSummary {
        ContainerSummary {
            id: id.into(),
            name: id.into(),
            compose_project: Some("shop".into()),
            ..ContainerSummary::default()
        }
    }

    fn ids(items: &[ContainerListItem]) -> Vec<String> {
        items
            .iter()
            .map(|item| match item {
                ContainerListItem::Container(container) => container.id.clone(),
                ContainerListItem::ComposeProject {
                    project,
                    containers,
                } => format!(
                    "{project}[{}]",
                    containers
                        .iter()
                        .map(|container| container.id.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                ),
            })
            .collect()
    }

    fn standalone(id: &str, created: i64, port: Option<u16>) -> ContainerSummary {
        ContainerSummary {
            id: id.into(),
            name: id.into(),
            created,
            ports: port
                .map(|public| PortMapping {
                    public_port: Some(public),
                    ..PortMapping::default()
                })
                .into_iter()
                .collect(),
            ..ContainerSummary::default()
        }
    }

    #[test]
    fn sorts_rows_and_compose_services() {
        let mut web = container("web");
        web.created = 5;
        let mut database = container("database");
        database.created = 3;
        let list = group_container_list(vec![
            standalone("a", 1, Some(8080)),
            database,
            web,
            standalone("b", 4, None),
        ]);
        let no_usage = |_: &ContainerSummary| None;
        let sort = |key, descending| ContainerSort { key, descending };

        let mut items = list.clone();
        sort(ContainerSortKey::Created, true).apply(&mut items, &no_usage);
        assert_eq!(ids(&items), ["shop[web,database]", "b", "a"]);

        let mut items = list.clone();
        sort(ContainerSortKey::Name, false).apply(&mut items, &no_usage);
        assert_eq!(ids(&items), ["a", "b", "shop[database,web]"]);

        // Rows without a published port stay last in both directions.
        for descending in [false, true] {
            let mut items = list.clone();
            sort(ContainerSortKey::Ports, descending).apply(&mut items, &no_usage);
            assert_eq!(ids(&items)[0], "a");
        }

        // Only running containers have usage; the project sums its services.
        let usage = |container: &ContainerSummary| match container.id.as_str() {
            "a" => Some((Some(10.0), 100)),
            "web" => Some((Some(4.0), 300)),
            "database" => Some((Some(2.0), 50)),
            _ => None,
        };
        let mut items = list.clone();
        sort(ContainerSortKey::Memory, true).apply(&mut items, &usage);
        assert_eq!(ids(&items), ["shop[web,database]", "a", "b"]);
        let mut items = list;
        sort(ContainerSortKey::Cpu, false).apply(&mut items, &usage);
        assert_eq!(ids(&items), ["shop[database,web]", "a", "b"]);
    }

    #[test]
    fn compose_rows_are_collapsed_by_default() {
        let standalone = ContainerSummary {
            id: "standalone".into(),
            name: "standalone".into(),
            ..ContainerSummary::default()
        };
        let grouped =
            group_container_list(vec![container("web"), container("database"), standalone]);
        let rows = expand_container_rows(grouped, &HashSet::new());

        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|row| matches!(
            row,
            ContainerListItem::ComposeProject { project, containers }
                if project == "shop" && containers.len() == 2
        )));
        assert!(rows.iter().any(|row| matches!(
            row,
            ContainerListItem::Container(container) if container.id == "standalone"
        )));
    }

    #[test]
    fn expanded_compose_rows_include_the_group_and_each_service() {
        let grouped = group_container_list(vec![container("web"), container("database")]);
        let mut expanded_projects = HashSet::from(["shop".into()]);
        let expanded = expand_container_rows(grouped.clone(), &expanded_projects);
        assert_eq!(expanded.len(), 3);
        assert!(matches!(
            &expanded[0],
            ContainerListItem::ComposeProject { .. }
        ));
        assert!(matches!(
            &expanded[1],
            ContainerListItem::Container(container) if container.id == "web"
        ));
        assert!(matches!(
            &expanded[2],
            ContainerListItem::Container(container) if container.id == "database"
        ));

        expanded_projects.remove("shop");
        let collapsed = expand_container_rows(grouped, &expanded_projects);
        assert_eq!(collapsed.len(), 1);
        assert!(matches!(
            &collapsed[0],
            ContainerListItem::ComposeProject { .. }
        ));
    }

    #[test]
    fn expanding_one_compose_project_keeps_other_projects_collapsed() {
        let mut other = container("worker");
        other.compose_project = Some("other".into());
        let grouped = group_container_list(vec![container("web"), other]);
        let rows = expand_container_rows(grouped, &HashSet::from(["shop".into()]));

        assert_eq!(rows.len(), 3);
        assert!(rows.iter().any(|row| matches!(
            row,
            ContainerListItem::Container(container) if container.id == "web"
        )));
        assert!(!rows.iter().any(|row| matches!(
            row,
            ContainerListItem::Container(container) if container.id == "worker"
        )));
    }
}

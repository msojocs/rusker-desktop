//! Container proxy page: the container transparent proxy (eBPF, managed
//! WSL2 Engine) in the style of Proxifier. Live list of the connections the
//! proxy relays, the proxy servers, and the ordered proxification rules.
//!
//! Changes made here are saved and applied at once (no "Apply" step):
//! the helper in the VM picks up new rules for new connections, without
//! restarting the Engine or containers.

use std::{
    borrow::Cow,
    cell::Cell,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use gpui_kit::component::{
    button::{ButtonVariant, ButtonVariants as _},
    checkbox::Checkbox,
    input::{Input, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::ScrollableElement as _,
    switch::Switch,
    tab::{Tab, TabBar},
    tooltip::Tooltip,
    ActiveTheme as _, IconName, Sizable as _, WindowExt as _,
};
use gpui_kit::{
    assets::IconName as AssetIcon,
    base::{Disableable as _, StyledExt as _},
    div,
    prelude::FluentBuilder as _,
    px, AnyElement, App, AppContext as _, Context, Div, DragMoveEvent, Empty, Entity,
    InteractiveElement as _, IntoElement, MouseButton, MouseDownEvent, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Task, WeakEntity, Window,
};
use rusker_desktop::{
    format::format_bytes,
    runtime_host::{ProxyConnection, ProxyConnections},
    settings::{
        rule_title, AppSettings, ProxyProtocol, ProxyRule, ProxyServer, RuleAction,
        TransparentProxySettings,
    },
    tproxy_rules::Action,
};
use time::OffsetDateTime;

use super::{
    callout,
    volumes::{dialog_error, dialog_footer},
    CalloutKind, Page, PointerCursor as _, RuskerApp,
};
use crate::ui::{
    button, confirmation_footer, muted, outlined_panel, page_bar, page_title, stat_card,
};

/// With closed connections hidden, a connection stays listed as closed
/// this many seconds before it disappears.
const CLOSED_LINGER: i64 = 3;

/// Closed connections still shown while closed ones are hidden.
fn lingering(connections: &ProxyConnections, now: i64) -> impl Iterator<Item = &ProxyConnection> {
    connections
        .recent
        .iter()
        .take_while(move |c| c.closed.is_some_and(|closed| now - closed <= CLOSED_LINGER))
}

#[derive(Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum ProxyTab {
    #[default]
    Connections,
    Rules,
    Servers,
}

impl ProxyTab {
    const ALL: [Self; 3] = [Self::Connections, Self::Rules, Self::Servers];
}

pub(super) struct ContainerProxyState {
    tab: ProxyTab,
    connections: ProxyConnections,
    /// Closed connections are listed under the open ones.
    show_closed: bool,
    /// Connection table widths set by dragging the header column borders
    /// (`ConnColumn` order); `None`: the column's default flexible width.
    conn_widths: [Option<f32>; CONN_COLUMN_COUNT],
    /// Rendered widths of the connection header cells, the starting point
    /// of a resize.
    conn_measured: Rc<Cell<[f32; CONN_COLUMN_COUNT]>>,
    /// Column resize in progress: (column, sign, pointer x, width at press).
    conn_resize: Option<(usize, f32, f32, f32)>,
    _poll_task: Option<Task<()>>,
    /// Serializes settings writes: (latest queued, latest written).
    save_order: Arc<Mutex<(u64, u64)>>,
    dialog_error: Option<String>,
    /// Server dialog: the server being edited (None: a new one).
    editing_server: Option<u32>,
    server_protocol: ProxyProtocol,
    server_host: Entity<InputState>,
    server_port: Entity<InputState>,
    server_user: Entity<InputState>,
    server_password: Entity<InputState>,
    /// Rule dialog: the rule being edited (None: a new one).
    editing_rule: Option<usize>,
    rule_action: RuleAction,
    rule_name: Entity<InputState>,
    rule_containers: Entity<InputState>,
    rule_targets: Entity<InputState>,
    rule_ports: Entity<InputState>,
}

impl ContainerProxyState {
    pub(super) fn new(window: &mut Window, cx: &mut Context<RuskerApp>) -> Self {
        fn input(window: &mut Window, cx: &mut Context<RuskerApp>) -> Entity<InputState> {
            cx.new(|cx| InputState::new(window, cx))
        }
        let server_host = input(window, cx);
        let server_port = input(window, cx);
        let server_user = input(window, cx);
        let rule_name = input(window, cx);
        let rule_containers = input(window, cx);
        let rule_targets = input(window, cx);
        let rule_ports = input(window, cx);
        let server_password = cx.new(|cx| InputState::new(window, cx).masked(true));
        Self {
            tab: ProxyTab::default(),
            connections: ProxyConnections::default(),
            show_closed: true,
            conn_widths: [None; CONN_COLUMN_COUNT],
            conn_measured: Rc::default(),
            conn_resize: None,
            _poll_task: None,
            save_order: Arc::default(),
            dialog_error: None,
            editing_server: None,
            server_protocol: ProxyProtocol::default(),
            server_host,
            server_port,
            server_user,
            server_password,
            editing_rule: None,
            rule_action: RuleAction::default(),
            rule_name,
            rule_containers,
            rule_targets,
            rule_ports,
        }
    }

    /// Input placeholders in the current language.
    pub(super) fn apply_placeholders(&self, window: &mut Window, cx: &mut App) {
        for (input, placeholder) in [
            (&self.server_host, "127.0.0.1".into()),
            (&self.server_port, "7890".into()),
            (
                &self.server_user,
                t!("container_proxy.placeholder.optional"),
            ),
            (
                &self.server_password,
                t!("container_proxy.placeholder.optional"),
            ),
            (&self.rule_name, t!("container_proxy.placeholder.rule_name")),
            (&self.rule_containers, t!("container_proxy.placeholder.any")),
            (&self.rule_targets, t!("container_proxy.placeholder.any")),
            (&self.rule_ports, t!("container_proxy.placeholder.any")),
        ] {
            let placeholder = SharedString::from(placeholder.into_owned());
            input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
    }
}

/// Display text of a rule condition; empty means "any".
fn any_or(text: &str) -> String {
    if text.trim().is_empty() {
        t!("container_proxy.any").into_owned()
    } else {
        text.to_string()
    }
}

/// `00:05`, `03:12`, `01:02:00` (hours only from the first hour on).
fn format_duration(seconds: i64) -> String {
    let seconds = seconds.max(0);
    let (hours, minutes, seconds) = (seconds / 3600, seconds % 3600 / 60, seconds % 60);
    if hours == 0 {
        format!("{minutes:02}:{seconds:02}")
    } else {
        format!("{hours:02}:{minutes:02}:{seconds:02}")
    }
}

fn now() -> i64 {
    OffsetDateTime::now_utc().unix_timestamp()
}

/// Time to the next whole second of the clock (plus a small margin), so
/// running times, counted in whole seconds, advance by one at each refresh
/// instead of drifting and now and then skipping or repeating a second.
fn until_next_second() -> Duration {
    let nanos = OffsetDateTime::now_utc().nanosecond() as u64;
    Duration::from_nanos(1_000_000_000 - nanos) + Duration::from_millis(20)
}

/// Outline button with a dropdown of choices; `pick` runs on the app.
fn choice_button<T: Copy + PartialEq + 'static>(
    id: &'static str,
    current: T,
    options: Vec<(T, String)>,
    weak: WeakEntity<RuskerApp>,
    pick: fn(&mut RuskerApp, T, &mut Context<RuskerApp>),
) -> impl IntoElement {
    let label = options
        .iter()
        .find(|(option, _)| *option == current)
        .map(|(_, label)| label.clone())
        .unwrap_or_default();
    button(id)
        .outline()
        .label(label)
        .dropdown_caret(true)
        .dropdown_menu_with_anchor(gpui_kit::Anchor::TopLeft, move |mut menu, _, _| {
            for (option, label) in &options {
                let (option, weak) = (*option, weak.clone());
                menu = menu.item(
                    PopupMenuItem::new(label.clone())
                        .checked(option == current)
                        .on_click(move |_, _, cx| {
                            _ = weak.update(cx, |this, cx| {
                                pick(this, option, cx);
                                cx.notify();
                            });
                        }),
                );
            }
            menu.min_w(px(220.))
        })
}

/// Label above a control, with an optional hint below.
fn labeled(
    label: impl Into<SharedString>,
    control: impl IntoElement,
    hint: Option<String>,
    cx: &App,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_sm().font_medium().child(label.into()))
        .child(control)
        .when_some(hint, |this, hint| {
            this.child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(hint),
            )
        })
}

/// One table row of fixed-width and flexible cells.
fn table_row(cx: &App) -> Div {
    div()
        .w_full()
        .min_h(px(40.))
        .px_4()
        .py_2()
        .flex()
        .items_center()
        .gap_3()
        .text_sm()
        .border_b_1()
        .border_color(cx.theme().border)
}

fn header_row(cells: Vec<(String, Option<f32>)>, cx: &App) -> Div {
    header_cells(
        cells
            .into_iter()
            .map(|(label, width)| (label, cell(width)))
            .collect(),
        cx,
    )
}

fn header_cells(cells: Vec<(String, Div)>, cx: &App) -> Div {
    table_row(cx)
        .min_h(px(36.))
        .text_xs()
        .font_medium()
        .text_color(cx.theme().muted_foreground)
        .children(cells.into_iter().map(|(label, cell)| cell.child(label)))
}

/// A cell: fixed width, or the remaining space when `None`.
fn cell(width: Option<f32>) -> Div {
    match width {
        Some(width) => div().w(px(width)).flex_shrink_0().min_w_0().truncate(),
        None => div().flex_1().min_w_0().truncate(),
    }
}

/// A connection table column: starts at `basis`, may shrink to `min` when
/// the window is narrow and grow by `grow` when it is wide.
#[derive(Clone, Copy)]
struct Column {
    basis: f32,
    min: f32,
    grow: f32,
    shrink: f32,
}

impl Column {
    const fn fixed(width: f32) -> Self {
        Self {
            basis: width,
            min: width,
            grow: 0.,
            shrink: 0.,
        }
    }

    /// The column's box, without clipping its content.
    fn frame(self) -> Div {
        div()
            .flex_basis(px(self.basis))
            .flex_grow(self.grow)
            .flex_shrink(self.shrink)
            .min_w(px(self.min))
    }

    fn cell(self) -> Div {
        self.frame().truncate()
    }
}

/// Connection table columns, in order (indexes `CONN_COLUMNS`).
#[derive(Clone, Copy)]
enum ConnColumn {
    Container,
    Target,
    Rule,
    Action,
    Sent,
    Received,
    Rate,
    State,
}

const CONN_COLUMN_COUNT: usize = 8;

// Connection table columns. The target is the widest text and takes the
// spare width; it also gives up less than the other text columns when the
// window is narrow (shrink is weighted by basis × factor). A column the user
// resized keeps that width.
const CONN_COLUMNS: [Column; CONN_COLUMN_COUNT] = [
    // Container
    Column {
        basis: 160.,
        min: 100.,
        grow: 0.,
        shrink: 1.,
    },
    // Target
    Column {
        basis: 260.,
        min: 160.,
        grow: 1.,
        shrink: 0.5,
    },
    // Rule
    Column {
        basis: 100.,
        min: 60.,
        grow: 0.,
        shrink: 1.,
    },
    // Action
    Column {
        basis: 190.,
        min: 120.,
        grow: 0.,
        shrink: 1.,
    },
    // Sent, received
    Column::fixed(72.),
    Column::fixed(72.),
    // Rate
    Column::fixed(110.),
    // Time / status
    Column::fixed(80.),
];
const CONN_MIN_WIDTH: f32 = 48.;
const CONN_MAX_WIDTH: f32 = 640.;

/// Drag payload of a connection table column border.
#[derive(Clone)]
struct ResizeConnColumn;

impl Render for ResizeConnColumn {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        Empty
    }
}

/// A text cell that shows its full text on hover when truncated.
fn hover_cell(cell: Div, id: (&'static str, usize), text: String) -> impl IntoElement {
    cell.id(id)
        .child(text.clone())
        .tooltip(move |window, cx| Tooltip::new(text.clone()).build(window, cx))
}

impl ContainerProxyState {
    /// A connection table cell: the width the user dragged the column to,
    /// or the column's default flexible width.
    fn conn_cell(&self, column: ConnColumn) -> Div {
        let index = column as usize;
        match self.conn_widths[index] {
            Some(width) => Column::fixed(width).cell(),
            None => CONN_COLUMNS[index].cell(),
        }
    }
}

// Rule table column widths.
const COL_CONTAINER: f32 = 150.;
const COL_ACTION: f32 = 190.;
const COL_CHECK: f32 = 28.;
const COL_NAME: f32 = 140.;
const COL_PORTS: f32 = 110.;
const COL_BUTTONS: f32 = 156.;

impl RuskerApp {
    // ---- state ------------------------------------------------------------

    /// Called when the page is opened: reads the list and keeps it fresh
    /// while the page stays visible.
    pub(super) fn enter_container_proxy(&mut self, cx: &mut Context<Self>) {
        if let Some(host) = &self.runtime_host {
            self.container_proxy.connections = host.transparent_proxy_connections();
        }
        self.container_proxy._poll_task = Some(cx.spawn(async move |this, cx| loop {
            cx.background_executor().timer(until_next_second()).await;
            let visible = this
                .update(cx, |this, cx| {
                    if this.page != Page::ContainerProxy {
                        return false;
                    }
                    if let Some(host) = &this.runtime_host {
                        let latest = host.transparent_proxy_connections();
                        // Lingering closed rows must vanish on time even
                        // when nothing else changes.
                        let expiring = !this.container_proxy.show_closed
                            && lingering(&this.container_proxy.connections, now())
                                .next()
                                .is_some();
                        let changed = latest != this.container_proxy.connections;
                        this.container_proxy.connections = latest;
                        // Open connections show a running time: redraw every
                        // second even when nothing else changed.
                        let ticking = this.container_proxy.tab == ProxyTab::Connections
                            && this
                                .container_proxy
                                .connections
                                .active
                                .iter()
                                .any(|c| c.connected && c.error.is_none());
                        if changed || expiring || ticking {
                            cx.notify();
                        }
                    }
                    true
                })
                .unwrap_or(false);
            if !visible {
                break;
            }
        }));
    }

    /// Validates, applies at once and saves the transparent proxy settings
    /// (only these; unsaved edits on the Settings page stay as they are).
    fn save_transparent_proxy(
        &mut self,
        next: TransparentProxySettings,
        cx: &mut Context<Self>,
    ) -> Result<(), String> {
        // "Apply" on the Settings page saves a snapshot of all settings when
        // it finishes; edits made meanwhile would be overwritten.
        if self.settings_ui.applying {
            return Err(t!("container_proxy.error.applying").into_owned());
        }
        let mut saved = self.settings.clone();
        saved.transparent_proxy = next;
        let saved: AppSettings = saved.normalized();
        saved.transparent_proxy.validate()?;
        if let Some(host) = &self.runtime_host {
            host.set_transparent_proxy(&saved.transparent_proxy);
        }
        self.settings_ui.draft.transparent_proxy = saved.transparent_proxy.clone();
        self.settings = saved.clone();
        cx.notify();

        let Some(store) = self.settings_ui.store.clone() else {
            self.notify_error(t!("app.error.config_dir_proxy"), cx);
            return Ok(());
        };
        // Writes run off the UI thread; an older write that lost the race
        // to a newer one is skipped.
        let order = self.container_proxy.save_order.clone();
        let sequence = {
            let mut order = order.lock().unwrap_or_else(|p| p.into_inner());
            order.0 += 1;
            order.0
        };
        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    let mut order = order.lock().unwrap_or_else(|p| p.into_inner());
                    if order.1 > sequence {
                        return Ok(());
                    }
                    order.1 = sequence;
                    store.save(&saved)
                })
                .await;
            if let Err(error) = result {
                _ = this.update(cx, |this, cx| {
                    this.notify_error(
                        t!(
                            "container_proxy.error.save_failed",
                            error = error.to_string()
                        ),
                        cx,
                    );
                });
            }
        })
        .detach();
        Ok(())
    }

    /// Edits the saved settings with `change` and saves; errors become
    /// notifications.
    fn update_transparent_proxy(
        &mut self,
        change: impl FnOnce(&mut TransparentProxySettings),
        cx: &mut Context<Self>,
    ) {
        let mut next = self.settings.transparent_proxy.clone();
        change(&mut next);
        if let Err(error) = self.save_transparent_proxy(next, cx) {
            self.notify_error(error, cx);
        }
    }

    // ---- server dialog ------------------------------------------------------

    fn open_server_dialog(&mut self, id: Option<u32>, window: &mut Window, cx: &mut Context<Self>) {
        let server = id
            .and_then(|id| self.settings.transparent_proxy.server(id).cloned())
            .unwrap_or(ProxyServer {
                protocol: ProxyProtocol::Socks5,
                ..ProxyServer::default()
            });
        let state = &mut self.container_proxy;
        state.editing_server = id;
        state.server_protocol = server.protocol;
        state.dialog_error = None;
        let port = if server.port == 0 {
            String::new()
        } else {
            server.port.to_string()
        };
        for (input, value) in [
            (&state.server_host, server.host.clone()),
            (&state.server_port, port),
            (&state.server_user, server.username.clone()),
            (&state.server_password, server.password.clone()),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        let inputs = [
            state.server_host.clone(),
            state.server_port.clone(),
            state.server_user.clone(),
            state.server_password.clone(),
        ];
        let title = if id.is_some() {
            t!("container_proxy.server.edit_title")
        } else {
            t!("container_proxy.server.add_title")
        }
        .into_owned();
        let weak = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let (protocol, error) = weak
                .upgrade()
                .map(|this| {
                    let state = &this.read(cx).container_proxy;
                    (state.server_protocol, state.dialog_error.clone())
                })
                .unwrap_or_default();
            let [host, port, user, password] = &inputs;
            let confirm = weak.clone();
            let submit = weak.clone();
            dialog
                .title(title.clone())
                .w(px(560.))
                .on_ok(move |_, window, cx| {
                    _ = confirm.update(cx, |this, cx| this.submit_server_dialog(window, cx));
                    false
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(labeled(
                            t!("container_proxy.server.protocol"),
                            choice_button(
                                "server-protocol",
                                protocol,
                                ProxyProtocol::ALL
                                    .iter()
                                    .map(|protocol| (*protocol, protocol.label()))
                                    .collect(),
                                weak.clone(),
                                |this, protocol, _| this.container_proxy.server_protocol = protocol,
                            ),
                            Some(t!("container_proxy.server.protocol_hint").into_owned()),
                            cx,
                        ))
                        .child(
                            div()
                                .flex()
                                .gap_3()
                                .child(div().flex_1().child(labeled(
                                    t!("container_proxy.server.host"),
                                    Input::new(host),
                                    Some(t!("container_proxy.server.host_hint").into_owned()),
                                    cx,
                                )))
                                .child(div().w(px(120.)).child(labeled(
                                    t!("container_proxy.server.port"),
                                    Input::new(port),
                                    None,
                                    cx,
                                ))),
                        )
                        .child(
                            div()
                                .flex()
                                .gap_3()
                                .child(div().flex_1().child(labeled(
                                    t!("container_proxy.server.username"),
                                    Input::new(user),
                                    None,
                                    cx,
                                )))
                                .child(div().flex_1().child(labeled(
                                    t!("container_proxy.server.password"),
                                    Input::new(password).mask_toggle(),
                                    None,
                                    cx,
                                ))),
                        )
                        .when_some(error, |this, error| this.child(dialog_error(error, cx))),
                )
                .footer(dialog_footer(
                    "submit-proxy-server",
                    t!("container_proxy.action.save"),
                    IconName::Check,
                    move |window, cx| {
                        _ = submit.update(cx, |this, cx| this.submit_server_dialog(window, cx));
                    },
                ))
        });
    }

    fn submit_server_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = &self.container_proxy;
        let value = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let port_text = value(&state.server_port).trim().to_string();
        let Ok(port) = port_text.parse::<u16>() else {
            self.container_proxy.dialog_error =
                Some(t!("container_proxy.error.port", port = port_text).into_owned());
            cx.notify();
            return;
        };
        let mut next = self.settings.transparent_proxy.clone();
        let id = state
            .editing_server
            .unwrap_or_else(|| next.next_server_id());
        let server = ProxyServer {
            id,
            protocol: state.server_protocol,
            host: value(&state.server_host),
            port,
            username: value(&state.server_user),
            password: value(&state.server_password),
        };
        match next.servers.iter_mut().find(|existing| existing.id == id) {
            Some(existing) => *existing = server,
            None => next.servers.push(server),
        }
        next.last_server_id = next.last_server_id.max(id);
        match self.save_transparent_proxy(next, cx) {
            Ok(()) => window.close_dialog(cx),
            Err(error) => {
                self.container_proxy.dialog_error = Some(error);
                cx.notify();
            }
        }
    }

    fn confirm_remove_server(&mut self, id: u32, window: &mut Window, cx: &mut Context<Self>) {
        let Some(server) = self.settings.transparent_proxy.server(id) else {
            return;
        };
        let title = t!(
            "container_proxy.server.remove_title",
            address = server.address()
        )
        .into_owned();
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let weak = weak.clone();
            dialog
                .title(title.clone())
                .description(t!("container_proxy.server.remove_description"))
                .confirm()
                .ok_variant(ButtonVariant::Danger)
                .footer(confirmation_footer(
                    t!("volumes.action.delete"),
                    ButtonVariant::Danger,
                    cx,
                ))
                .on_ok(move |_, _, cx| {
                    _ = weak.update(cx, |this, cx| {
                        this.update_transparent_proxy(
                            |settings| settings.servers.retain(|server| server.id != id),
                            cx,
                        );
                    });
                    true
                })
        });
    }

    // ---- rule dialog --------------------------------------------------------

    fn open_rule_dialog(
        &mut self,
        index: Option<usize>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let settings = &self.settings.transparent_proxy;
        let rule = index
            .and_then(|index| settings.rules.get(index).cloned())
            .unwrap_or_else(|| ProxyRule {
                // New rules default to the first server, the usual intent.
                action: settings
                    .servers
                    .first()
                    .map_or(RuleAction::Direct, |server| RuleAction::Proxy(server.id)),
                ..ProxyRule::default()
            });
        let state = &mut self.container_proxy;
        state.editing_rule = index;
        state.rule_action = rule.action;
        state.dialog_error = None;
        for (input, value) in [
            (&state.rule_name, rule.name.clone()),
            (&state.rule_containers, rule.containers.clone()),
            (&state.rule_targets, rule.targets.clone()),
            (&state.rule_ports, rule.ports.clone()),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        let inputs = [
            state.rule_name.clone(),
            state.rule_containers.clone(),
            state.rule_targets.clone(),
            state.rule_ports.clone(),
        ];
        let title = if index.is_some() {
            t!("container_proxy.rule.edit_title")
        } else {
            t!("container_proxy.rule.add_title")
        }
        .into_owned();
        let weak = cx.weak_entity();
        window.open_dialog(cx, move |dialog, _, cx| {
            let Some(this) = weak.upgrade() else {
                return dialog;
            };
            let app = this.read(cx);
            let (action, error) = (
                app.container_proxy.rule_action,
                app.container_proxy.dialog_error.clone(),
            );
            let options = action_options(&app.settings.transparent_proxy.servers);
            let no_servers = app.settings.transparent_proxy.servers.is_empty();
            let [name, containers, targets, ports] = &inputs;
            let confirm = weak.clone();
            let submit = weak.clone();
            dialog
                .title(title.clone())
                .w(px(600.))
                .on_ok(move |_, window, cx| {
                    _ = confirm.update(cx, |this, cx| this.submit_rule_dialog(window, cx));
                    false
                })
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap_4()
                        .child(labeled(
                            t!("container_proxy.rule.name"),
                            Input::new(name),
                            None,
                            cx,
                        ))
                        .child(labeled(
                            t!("container_proxy.rule.containers"),
                            Input::new(containers),
                            Some(t!("container_proxy.rule.containers_hint").into_owned()),
                            cx,
                        ))
                        .child(labeled(
                            t!("container_proxy.rule.targets"),
                            Input::new(targets),
                            Some(t!("container_proxy.rule.targets_hint").into_owned()),
                            cx,
                        ))
                        .child(labeled(
                            t!("container_proxy.rule.ports"),
                            Input::new(ports),
                            Some(t!("container_proxy.rule.ports_hint").into_owned()),
                            cx,
                        ))
                        .child(labeled(
                            t!("container_proxy.rule.action"),
                            choice_button(
                                "rule-action",
                                action,
                                options,
                                weak.clone(),
                                |this, action, _| this.container_proxy.rule_action = action,
                            ),
                            no_servers.then(|| t!("container_proxy.rule.no_servers").into_owned()),
                            cx,
                        ))
                        .when_some(error, |this, error| this.child(dialog_error(error, cx))),
                )
                .footer(dialog_footer(
                    "submit-proxy-rule",
                    t!("container_proxy.action.save"),
                    IconName::Check,
                    move |window, cx| {
                        _ = submit.update(cx, |this, cx| this.submit_rule_dialog(window, cx));
                    },
                ))
        });
    }

    fn submit_rule_dialog(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = &self.container_proxy;
        let value = |input: &Entity<InputState>| input.read(cx).value().to_string();
        let mut next = self.settings.transparent_proxy.clone();
        let enabled = state
            .editing_rule
            .and_then(|index| next.rules.get(index))
            .is_none_or(|rule| rule.enabled);
        let rule = ProxyRule {
            name: value(&state.rule_name),
            enabled,
            containers: value(&state.rule_containers),
            targets: value(&state.rule_targets),
            ports: value(&state.rule_ports),
            action: state.rule_action,
        };
        let index = match state.editing_rule {
            Some(index) if index < next.rules.len() => index,
            _ => {
                next.rules.push(ProxyRule::default());
                next.rules.len() - 1
            }
        };
        if let Err(error) = rule.validate(&next.servers) {
            self.container_proxy.dialog_error = Some(error);
            cx.notify();
            return;
        }
        next.rules[index] = rule;
        match self.save_transparent_proxy(next, cx) {
            Ok(()) => window.close_dialog(cx),
            Err(error) => {
                self.container_proxy.dialog_error = Some(error);
                cx.notify();
            }
        }
    }

    fn confirm_remove_rule(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rule) = self.settings.transparent_proxy.rules.get(index) else {
            return;
        };
        let title = t!(
            "container_proxy.rule.remove_title",
            name = rule_title(rule, index)
        )
        .into_owned();
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let weak = weak.clone();
            dialog
                .title(title.clone())
                .confirm()
                .ok_variant(ButtonVariant::Danger)
                .footer(confirmation_footer(
                    t!("volumes.action.delete"),
                    ButtonVariant::Danger,
                    cx,
                ))
                .on_ok(move |_, _, cx| {
                    _ = weak.update(cx, |this, cx| {
                        this.update_transparent_proxy(
                            |settings| {
                                if index < settings.rules.len() {
                                    settings.rules.remove(index);
                                }
                            },
                            cx,
                        );
                    });
                    true
                })
        });
    }

    // ---- page ---------------------------------------------------------------

    pub(super) fn render_container_proxy(&self, cx: &mut Context<Self>) -> Div {
        let managed = self.manages_engine();
        let settings = &self.settings.transparent_proxy;
        let status = self
            .runtime_host
            .as_ref()
            .filter(|_| managed && settings.enabled)
            .map(|host| host.transparent_proxy_status());
        let error = status.as_ref().and_then(|(_, error)| error.clone());
        let tab = self.container_proxy.tab;
        let tab_weak = cx.weak_entity();

        let body = match tab {
            ProxyTab::Connections => self.render_proxy_connections(cx),
            ProxyTab::Rules => self.render_proxy_rules(cx),
            ProxyTab::Servers => self.render_proxy_servers(cx),
        };

        let bar = page_bar(cx)
            .child(page_title(t!("app.page.container_proxy").into_owned()))
            .child(
                Switch::new("tproxy-enabled")
                    .checked(settings.enabled)
                    .disabled(!managed)
                    .pointer(managed)
                    .on_change(cx.listener(|this, enabled: &bool, _, cx| {
                        let enabled = *enabled;
                        this.update_transparent_proxy(|settings| settings.enabled = enabled, cx);
                    })),
            )
            .child(self.render_proxy_status(status.as_ref(), cx))
            .child(div().flex_1())
            .child(
                button("add-proxy-server")
                    .outline()
                    .icon(IconName::Plus)
                    .label(t!("container_proxy.action.add_server"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_server_dialog(None, window, cx);
                    })),
            )
            .child(
                button("add-proxy-rule")
                    .primary()
                    .icon(IconName::Plus)
                    .label(t!("container_proxy.action.add_rule"))
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_rule_dialog(None, window, cx);
                    })),
            );

        let content = div()
            .flex_1()
            .min_h_0()
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .child(muted(
                if managed {
                    t!("container_proxy.description")
                } else {
                    t!("container_proxy.unmanaged")
                },
                cx,
            ))
            .when_some(error, |this, error| {
                this.child(callout(
                    CalloutKind::Warning,
                    t!("container_proxy.status.failed"),
                    muted(error, cx),
                    cx,
                ))
            })
            .child(
                TabBar::new("container-proxy-tabs")
                    .underline()
                    .selected_index(
                        ProxyTab::ALL
                            .iter()
                            .position(|item| *item == tab)
                            .unwrap_or(0),
                    )
                    .child(
                        Tab::new().cursor_pointer().label(
                            t!(
                                "container_proxy.tab.connections",
                                count = self.container_proxy.connections.active.len()
                            )
                            .into_owned(),
                        ),
                    )
                    .child(
                        Tab::new().cursor_pointer().label(
                            t!(
                                "container_proxy.tab.rules",
                                count = settings.rules.len() + 1
                            )
                            .into_owned(),
                        ),
                    )
                    .child(
                        Tab::new().cursor_pointer().label(
                            t!(
                                "container_proxy.tab.servers",
                                count = settings.servers.len()
                            )
                            .into_owned(),
                        ),
                    )
                    .on_click(move |index, _, cx| {
                        _ = tab_weak.update(cx, |this, cx| {
                            this.container_proxy.tab = ProxyTab::ALL[*index];
                            cx.notify();
                        });
                    }),
            )
            .child(body);

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(bar)
            .child(content)
    }

    fn render_proxy_status(&self, status: Option<&(bool, Option<String>)>, cx: &App) -> Div {
        let (text, color) = match status {
            None => (
                t!("container_proxy.status.off"),
                cx.theme().muted_foreground,
            ),
            Some((_, Some(_))) => (t!("container_proxy.status.failed"), cx.theme().danger),
            Some((true, None)) => (t!("container_proxy.status.running"), cx.theme().success),
            Some((false, None)) if self.runtime_snapshot.engine_ready => {
                (t!("container_proxy.status.starting"), cx.theme().warning)
            }
            Some((false, None)) => (
                t!("container_proxy.status.waiting"),
                cx.theme().muted_foreground,
            ),
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .py_1()
            .rounded_md()
            .bg(color.opacity(0.12))
            .text_xs()
            .text_color(color)
            .child(div().size(px(8.)).rounded_full().bg(color))
            .child(text.into_owned())
    }

    fn render_proxy_connections(&self, cx: &mut Context<Self>) -> Div {
        let connections = &self.container_proxy.connections;
        let show_closed = self.container_proxy.show_closed;
        let now = now();
        let mut rows: Vec<&ProxyConnection> = connections.active.iter().collect();
        if show_closed {
            rows.extend(connections.recent.iter());
        } else {
            rows.extend(lingering(connections, now));
        }
        let send_rate: u64 = connections.active.iter().map(|c| c.send_rate).sum();
        let receive_rate: u64 = connections.active.iter().map(|c| c.receive_rate).sum();

        let header = self.render_connection_header(cx);
        let list: AnyElement =
            if rows.is_empty() {
                div()
                    .p_10()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap_2()
                    .child(
                        div()
                            .text_base()
                            .font_medium()
                            .child(t!("container_proxy.empty.connections").into_owned()),
                    )
                    .child(muted(t!("container_proxy.empty.connections_hint"), cx))
                    .into_any_element()
            } else {
                div()
                    .children(rows.into_iter().enumerate().map(|(row, connection)| {
                        self.render_connection_row(row, connection, now, cx)
                    }))
                    .into_any_element()
            };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .gap_4()
                    .child(stat_card(
                        t!("container_proxy.stat.active"),
                        connections.active.len().to_string(),
                        t!(
                            "container_proxy.stat.total",
                            count = connections.total_connections
                        ),
                        cx,
                    ))
                    .child(stat_card(
                        t!("container_proxy.stat.sent"),
                        format_bytes(connections.total_sent),
                        format!("{}/s", format_bytes(send_rate)),
                        cx,
                    ))
                    .child(stat_card(
                        t!("container_proxy.stat.received"),
                        format_bytes(connections.total_received),
                        format!("{}/s", format_bytes(receive_rate)),
                        cx,
                    )),
            )
            .child(
                outlined_panel(cx)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(
                        div()
                            .px_4()
                            .py_2()
                            .flex()
                            .items_center()
                            .gap_3()
                            .border_b_1()
                            .border_color(cx.theme().border)
                            .child(
                                Checkbox::new("show-closed-connections")
                                    .label(t!("container_proxy.show_closed").into_owned())
                                    .checked(show_closed)
                                    .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                        this.container_proxy.show_closed = *checked;
                                        cx.notify();
                                    })),
                            )
                            .child(div().flex_1())
                            .child(
                                button("clear-closed-connections")
                                    .ghost()
                                    .small()
                                    .icon(AssetIcon::BrushCleaning)
                                    .label(t!("container_proxy.action.clear"))
                                    .disabled(connections.recent.is_empty())
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        if let Some(host) = &this.runtime_host {
                                            host.clear_transparent_proxy_connections();
                                            this.container_proxy.connections =
                                                host.transparent_proxy_connections();
                                        }
                                        cx.notify();
                                    })),
                            ),
                    )
                    .child(header)
                    .child(
                        div()
                            .id("proxy-connections")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .child(list),
                    ),
            )
    }

    /// Header of the connection table. The border on the right of each
    /// column drags its width (double-click: default width); the target
    /// column takes the spare width, so its border resizes the rule column
    /// next to it instead.
    fn render_connection_header(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.container_proxy;
        let border = cx.theme().border;
        let column = |label: Cow<'static, str>, column: ConnColumn| {
            // (resized column, direction): dragging the target's border
            // right widens the target, so it narrows the rule column.
            let (index, sign) = match column {
                ConnColumn::Target => (ConnColumn::Rule as usize, -1.),
                column => (column as usize, 1.),
            };
            let measured = state.conn_measured.clone();
            let handle = div()
                .id(("proxy-conn-resize", column as usize))
                .absolute()
                .top_0()
                .bottom_0()
                // Centered in the 12px gap between cells.
                .right(px(-8.))
                .w(px(4.))
                .rounded_sm()
                .cursor_col_resize()
                .hover(move |this| this.bg(border))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                        let state = &mut this.container_proxy;
                        if event.click_count == 2 {
                            state.conn_widths[index] = None;
                            state.conn_resize = None;
                            cx.notify();
                        } else {
                            let x: f32 = event.position.x.into();
                            state.conn_resize = Some((index, sign, x, measured.get()[index]));
                        }
                    }),
                )
                .on_drag(ResizeConnColumn, |drag, _, _, cx| {
                    cx.stop_propagation();
                    cx.new(|_| drag.clone())
                })
                .on_drag_move(cx.listener(
                    |this, event: &DragMoveEvent<ResizeConnColumn>, _, cx| {
                        let state = &mut this.container_proxy;
                        let Some((index, sign, x, width)) = state.conn_resize else {
                            return;
                        };
                        let now: f32 = event.event.position.x.into();
                        let next = (width + sign * (now - x)).clamp(CONN_MIN_WIDTH, CONN_MAX_WIDTH);
                        if state.conn_widths[index] != Some(next) {
                            state.conn_widths[index] = Some(next);
                            cx.notify();
                        }
                    },
                ));
            // The handle reaches into the gap: no clipping on the cell itself.
            let index = column as usize;
            match state.conn_widths[index] {
                Some(width) => Column::fixed(width).frame(),
                None => CONN_COLUMNS[index].frame(),
            }
            .relative()
            .child(div().truncate().child(label.into_owned()))
            .child(handle)
        };
        let measured = state.conn_measured.clone();
        table_row(cx)
            .min_h(px(36.))
            .text_xs()
            .font_medium()
            .text_color(cx.theme().muted_foreground)
            .child(column(
                t!("container_proxy.column.container"),
                ConnColumn::Container,
            ))
            .child(column(
                t!("container_proxy.column.target"),
                ConnColumn::Target,
            ))
            .child(column(t!("container_proxy.column.rule"), ConnColumn::Rule))
            .child(column(
                t!("container_proxy.column.action"),
                ConnColumn::Action,
            ))
            .child(column(t!("container_proxy.column.sent"), ConnColumn::Sent))
            .child(column(
                t!("container_proxy.column.received"),
                ConnColumn::Received,
            ))
            .child(column(t!("container_proxy.column.rate"), ConnColumn::Rate))
            .child(column(
                t!("container_proxy.column.state"),
                ConnColumn::State,
            ))
            .on_children_prepainted(move |bounds, _, _| {
                let mut widths = measured.get();
                for (width, bounds) in widths.iter_mut().zip(bounds) {
                    *width = bounds.size.width.into();
                }
                measured.set(widths);
            })
    }

    fn render_connection_row(
        &self,
        row: usize,
        connection: &ProxyConnection,
        now: i64,
        cx: &App,
    ) -> Div {
        let closed = connection.closed.is_some();
        let theme = cx.theme();
        let action_color = match connection.action {
            Action::Direct => theme.foreground,
            Action::Block => theme.danger,
            Action::Proxy(_) => theme.info,
        };
        let (state, state_color) = match (&connection.error, connection.closed) {
            (Some(error), _) => (error.clone(), theme.danger),
            (None, Some(_)) => (
                t!("container_proxy.state.closed").into_owned(),
                theme.muted_foreground,
            ),
            (None, None) if !connection.connected => (
                t!("container_proxy.state.connecting").into_owned(),
                theme.warning,
            ),
            (None, None) => (format_duration(now - connection.started), theme.success),
        };
        let (container, container_color) = if connection.container.is_empty() {
            (connection.source.clone(), theme.muted_foreground)
        } else {
            (connection.container.clone(), theme.foreground)
        };
        let rate = if closed {
            "—".to_string()
        } else {
            format!(
                "↑{} ↓{}",
                format_bytes(connection.send_rate),
                format_bytes(connection.receive_rate)
            )
        };
        let state_cell = |column| self.container_proxy.conn_cell(column);
        table_row(cx)
            .when(closed, |this| this.opacity(0.6))
            .child(hover_cell(
                state_cell(ConnColumn::Container).text_color(container_color),
                ("proxy-conn-container", row),
                container,
            ))
            .child(hover_cell(
                state_cell(ConnColumn::Target).font_medium(),
                ("proxy-conn-target", row),
                format!("{}:{}", connection.host, connection.port),
            ))
            .child(state_cell(ConnColumn::Rule).child(connection.rule_label.clone()))
            .child(hover_cell(
                state_cell(ConnColumn::Action).text_color(action_color),
                ("proxy-conn-action", row),
                connection.action_label.clone(),
            ))
            .child(state_cell(ConnColumn::Sent).child(format_bytes(connection.sent)))
            .child(state_cell(ConnColumn::Received).child(format_bytes(connection.received)))
            .child(
                state_cell(ConnColumn::Rate)
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(rate),
            )
            .child(
                state_cell(ConnColumn::State)
                    // Row position: connection IDs restart with the helper.
                    .id(("proxy-conn-state", row))
                    .text_color(state_color)
                    .child(state.clone())
                    .when(connection.error.is_some(), |this| {
                        this.tooltip(move |window, cx| {
                            Tooltip::new(state.clone()).build(window, cx)
                        })
                    }),
            )
    }

    fn render_proxy_rules(&self, cx: &mut Context<Self>) -> Div {
        let settings = &self.settings.transparent_proxy;
        let count = settings.rules.len();
        let header = header_row(
            vec![
                (String::new(), Some(COL_CHECK)),
                (
                    t!("container_proxy.column.name").into_owned(),
                    Some(COL_NAME),
                ),
                (
                    t!("container_proxy.column.containers").into_owned(),
                    Some(COL_CONTAINER),
                ),
                (t!("container_proxy.column.targets").into_owned(), None),
                (
                    t!("container_proxy.column.ports").into_owned(),
                    Some(COL_PORTS),
                ),
                (
                    t!("container_proxy.column.action").into_owned(),
                    Some(COL_ACTION),
                ),
                (String::new(), Some(COL_BUTTONS)),
            ],
            cx,
        );
        let rows = settings.rules.iter().enumerate().map(|(index, rule)| {
            table_row(cx)
                .when(!rule.enabled, |this| this.opacity(0.55))
                .child(
                    cell(Some(COL_CHECK)).child(
                        Checkbox::new(("proxy-rule-enabled", index))
                            .checked(rule.enabled)
                            .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                                let checked = *checked;
                                this.update_transparent_proxy(
                                    |settings| {
                                        if let Some(rule) = settings.rules.get_mut(index) {
                                            rule.enabled = checked;
                                        }
                                    },
                                    cx,
                                );
                            })),
                    ),
                )
                .child(
                    cell(Some(COL_NAME))
                        .font_medium()
                        .child(rule_title(rule, index)),
                )
                .child(cell(Some(COL_CONTAINER)).child(any_or(&rule.containers)))
                .child(cell(None).child(any_or(&rule.targets)))
                .child(cell(Some(COL_PORTS)).child(any_or(&rule.ports)))
                .child(
                    cell(Some(COL_ACTION))
                        .text_color(match rule.action {
                            RuleAction::Block => cx.theme().danger,
                            RuleAction::Proxy(_) => cx.theme().info,
                            RuleAction::Direct => cx.theme().foreground,
                        })
                        .child(rule.action.label(&settings.servers)),
                )
                .child(
                    div()
                        .w(px(COL_BUTTONS))
                        .flex_shrink_0()
                        .flex()
                        .justify_end()
                        .gap_1()
                        .child(
                            button(("proxy-rule-up", index))
                                .ghost()
                                .small()
                                .icon(IconName::ArrowUp)
                                .tooltip(t!("container_proxy.action.move_up"))
                                .disabled(index == 0)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if index > 0 {
                                        this.update_transparent_proxy(
                                            |settings| settings.rules.swap(index - 1, index),
                                            cx,
                                        );
                                    }
                                })),
                        )
                        .child(
                            button(("proxy-rule-down", index))
                                .ghost()
                                .small()
                                .icon(IconName::ArrowDown)
                                .tooltip(t!("container_proxy.action.move_down"))
                                .disabled(index + 1 >= count)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.update_transparent_proxy(
                                        |settings| {
                                            if index + 1 < settings.rules.len() {
                                                settings.rules.swap(index, index + 1);
                                            }
                                        },
                                        cx,
                                    );
                                })),
                        )
                        .child(
                            button(("proxy-rule-edit", index))
                                .ghost()
                                .small()
                                .label(t!("container_proxy.action.edit"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_rule_dialog(Some(index), window, cx);
                                })),
                        )
                        .child(
                            button(("proxy-rule-remove", index))
                                .ghost()
                                .small()
                                .icon(AssetIcon::Trash)
                                .tooltip(t!("volumes.action.delete"))
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_remove_rule(index, window, cx);
                                })),
                        ),
                )
        });
        let any = t!("container_proxy.any").into_owned();
        let default_row = table_row(cx)
            .bg(cx.theme().border.opacity(0.25))
            .child(cell(Some(COL_CHECK)))
            .child(
                cell(Some(COL_NAME))
                    .font_medium()
                    .child(t!("container_proxy.default_rule").into_owned()),
            )
            .child(cell(Some(COL_CONTAINER)).child(any.clone()))
            .child(cell(None).child(any.clone()))
            .child(cell(Some(COL_PORTS)).child(any))
            .child(
                div()
                    .w(px(COL_ACTION + COL_BUTTONS + 12.))
                    .flex_shrink_0()
                    .child(choice_button(
                        "proxy-default-action",
                        settings.default_action,
                        action_options(&settings.servers),
                        cx.weak_entity(),
                        |this, action, cx| {
                            this.update_transparent_proxy(
                                |settings| settings.default_action = action,
                                cx,
                            );
                        },
                    )),
            );

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                outlined_panel(cx)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(header)
                    .child(
                        div()
                            .id("proxy-rules")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .children(rows)
                            .child(default_row),
                    ),
            )
            .child(muted(t!("container_proxy.rules_hint"), cx))
    }

    fn render_proxy_servers(&self, cx: &mut Context<Self>) -> Div {
        let settings = &self.settings.transparent_proxy;
        let header = header_row(
            vec![
                (
                    t!("container_proxy.column.protocol").into_owned(),
                    Some(100.),
                ),
                (t!("container_proxy.column.address").into_owned(), None),
                (t!("container_proxy.column.auth").into_owned(), Some(160.)),
                (
                    t!("container_proxy.column.used_by").into_owned(),
                    Some(140.),
                ),
                (String::new(), Some(COL_BUTTONS)),
            ],
            cx,
        );
        let list: AnyElement = if settings.servers.is_empty() {
            div()
                .p_10()
                .flex()
                .flex_col()
                .items_center()
                .gap_3()
                .child(
                    div()
                        .text_base()
                        .font_medium()
                        .child(t!("container_proxy.empty.servers").into_owned()),
                )
                .child(muted(t!("container_proxy.empty.servers_hint"), cx))
                .child(
                    button("add-first-proxy-server")
                        .primary()
                        .icon(IconName::Plus)
                        .label(t!("container_proxy.action.add_server"))
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_server_dialog(None, window, cx);
                        })),
                )
                .into_any_element()
        } else {
            div()
                .children(settings.servers.iter().map(|server| {
                    let id = server.id;
                    let used = settings
                        .rules
                        .iter()
                        .filter(|rule| rule.action == RuleAction::Proxy(id))
                        .count()
                        + usize::from(settings.default_action == RuleAction::Proxy(id));
                    let in_use = settings.server_in_use(id);
                    table_row(cx)
                        .child(
                            cell(Some(100.))
                                .font_medium()
                                .text_color(cx.theme().info)
                                .child(server.protocol.label()),
                        )
                        .child(cell(None).child(server.address()))
                        .child(cell(Some(160.)).child(if server.username.is_empty() {
                            t!("container_proxy.no_auth").into_owned()
                        } else {
                            server.username.clone()
                        }))
                        .child(
                            cell(Some(140.))
                                .child(t!("container_proxy.used_by", count = used).into_owned()),
                        )
                        .child(
                            div()
                                .w(px(COL_BUTTONS))
                                .flex_shrink_0()
                                .flex()
                                .justify_end()
                                .gap_1()
                                .child(
                                    button(("proxy-server-edit", id as usize))
                                        .ghost()
                                        .small()
                                        .label(t!("container_proxy.action.edit"))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_server_dialog(Some(id), window, cx);
                                        })),
                                )
                                .child(
                                    button(("proxy-server-remove", id as usize))
                                        .ghost()
                                        .small()
                                        .icon(AssetIcon::Trash)
                                        .tooltip(if in_use {
                                            t!("container_proxy.server.in_use")
                                        } else {
                                            t!("volumes.action.delete")
                                        })
                                        .disabled(in_use)
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_remove_server(id, window, cx);
                                        })),
                                ),
                        )
                }))
                .into_any_element()
        };
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(
                outlined_panel(cx)
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .overflow_hidden()
                    .child(header)
                    .child(
                        div()
                            .id("proxy-servers")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scrollbar()
                            .child(list),
                    ),
            )
            .child(muted(t!("container_proxy.servers_hint"), cx))
    }
}

/// Direct, block, then one entry per server.
fn action_options(servers: &[ProxyServer]) -> Vec<(RuleAction, String)> {
    [RuleAction::Direct, RuleAction::Block]
        .into_iter()
        .chain(servers.iter().map(|server| RuleAction::Proxy(server.id)))
        .map(|action| (action, action.label(servers)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_are_compact() {
        assert_eq!(format_duration(-3), "00:00");
        assert_eq!(format_duration(59), "00:59");
        assert_eq!(format_duration(192), "03:12");
        assert_eq!(format_duration(3720), "01:02:00");
        assert_eq!(format_duration(360_000), "100:00:00");
    }
}

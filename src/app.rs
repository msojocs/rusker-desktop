use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    time::{Duration, Instant},
};

use gpui_kit::component::{
    breadcrumb::{Breadcrumb, BreadcrumbItem},
    button::{Button, ButtonCustomVariant, ButtonVariants as _},
    checkbox::Checkbox,
    input::{Copy as CopyText, Input, InputEvent, InputState},
    menu::{DropdownMenu as _, PopupMenuItem},
    scroll::{Scrollbar, ScrollbarHandle, ScrollbarMode},
    skeleton::Skeleton,
    switch::Switch,
    tab::{Tab, TabBar},
    tooltip::Tooltip,
    window_border, ActiveTheme as _, Icon, IconName, Sizable as _, Size, ThemeMode, WindowExt as _,
};
use gpui_kit::{
    assets::IconName as AssetIcon,
    base::{
        Disableable as _, GlobalState, SelectableText, StyledExt as _, TextSelection,
        TextSelectionHandle,
    },
    div, ease_out_quint, percentage,
    prelude::FluentBuilder as _,
    pulsating_between, px, rgb, Anchor, Animation, AnimationExt as _, AnyElement, AnyWindowHandle,
    App, AppContext as _, ClipboardItem, Context, Div, ElementId, Entity, FocusHandle, Hsla,
    InteractiveElement as _, IntoElement, KeyBinding, MouseButton, ParentElement as _, Pixels,
    Render, ScrollHandle, SharedString, Stateful, StatefulInteractiveElement as _, Styled as _,
    Subscription, Task, Transformation, Window, WindowAppearance, WindowControlArea,
};
use rusker_desktop::{
    container::{valid_image_tag, ImageTagReference},
    docker_context::CliContext,
    engine::{EngineError, EngineService},
    format::{
        container_matches, format_bytes, format_port_bindings, format_relative, format_timestamp,
        short_id,
    },
    model::{ContainerAction, ContainerSummary, EngineSnapshot, Revision},
    runtime_host::{
        EngineRecovery, LanForwardState, RuntimeHostError, RuntimeHostService, RuntimeHostSnapshot,
    },
    settings::{AppSettings, LanguagePreference, SettingsStore, ThemePreference},
    tray::{TrayCommand, TrayMenu},
};
use time::OffsetDateTime;
use tokio::task::JoinHandle;
#[cfg(windows)]
use windows_sys::Win32::UI::WindowsAndMessaging::{
    IsWindowVisible, ShowWindow, ShowWindowAsync, SW_HIDE, SW_SHOW,
};

use crate::ui::theme::change_theme;
use crate::ui::{
    button, detail_row, empty_state, muted, outlined_panel, page_bar, page_summary, page_title,
    section_panel, stat_card,
};

mod compose_config;
mod compose_detail;
mod container_actions;
mod container_detail;
mod container_proxy;
mod containers;
mod desktop_import;
mod docker_context;
mod engine_events;
mod images;
mod navigation;
mod notifications;
mod run;
mod settings;
mod updates;
mod volumes;

use container_detail::{ContainerStatsState, ContainerTools};
use container_proxy::ContainerProxyState;
use containers::{ContainerEmpty, ContainerTables};
use desktop_import::DesktopImportState;
use images::{ImageState, ImageTables};
use navigation::{ContainerNavigation, ContainerPage};
use run::RunForm;
use settings::{disk_location_setting, settings_label, SettingsUiState};
use volumes::{VolumeState, VolumeTables};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Page {
    Overview,
    Containers,
    Images,
    Volumes,
    /// Container transparent proxy: live connections, servers, rules.
    ContainerProxy,
    Settings,
}

impl Page {
    /// Stable slug used for element ids (not translated).
    fn key(self) -> &'static str {
        match self {
            Self::Overview => "overview",
            Self::Containers => "containers",
            Self::Images => "images",
            Self::Volumes => "volumes",
            Self::ContainerProxy => "container-proxy",
            Self::Settings => "settings",
        }
    }

    /// Position in the sidebar; decides which way a page switch slides.
    fn order(self) -> usize {
        match self {
            Self::Overview => 0,
            Self::Containers => 1,
            Self::Images => 2,
            Self::Volumes => 3,
            Self::ContainerProxy => 4,
            Self::Settings => 5,
        }
    }

    fn title(self) -> String {
        match self {
            Self::Overview => t!("app.page.overview").into(),
            Self::Containers => t!("app.page.containers").into(),
            Self::Images => t!("app.page.images").into(),
            Self::Volumes => t!("app.page.volumes").into(),
            Self::ContainerProxy => t!("app.page.container_proxy").into(),
            Self::Settings => t!("app.page.settings").into(),
        }
    }
}

/// The most recent page switch. `seq` keys the enter animations so they
/// replay on every switch; zero means no switch yet (no animation at launch).
#[derive(Clone, Copy)]
struct PageMotion {
    from: Page,
    seq: usize,
}

impl Default for PageMotion {
    fn default() -> Self {
        Self {
            from: Page::Overview,
            seq: 0,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RuntimeOperation {
    Install,
    Start,
    Stop,
}

impl RuntimeOperation {
    fn label(self) -> String {
        match self {
            Self::Install => t!("app.runtime_op.install").into(),
            Self::Start => t!("app.runtime_op.start").into(),
            Self::Stop => t!("app.runtime_op.stop").into(),
        }
    }

    fn busy_label(self) -> String {
        t!("app.operation_progress", operation = self.label()).into()
    }

    fn done_label(self) -> String {
        t!("app.operation_done", operation = self.label()).into()
    }
}

/// Engine lifecycle phases that get the full-page loading animation.
#[derive(Clone, Copy, PartialEq, Eq)]
enum EngineTransition {
    /// The managed WSL2 runtime is starting (launch, install or start).
    Starting,
    /// The runtime is ready (or external); waiting on the Docker API.
    Connecting,
    /// The managed runtime is shutting down.
    Stopping,
    /// The engine went away without a deliberate stop (`wsl --shutdown`,
    /// a crash) and the backend is restarting it.
    Recovering,
}

impl EngineTransition {
    fn key(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Connecting => "connecting",
            Self::Stopping => "stopping",
            Self::Recovering => "recovering",
        }
    }

    fn title(self) -> String {
        match self {
            Self::Starting => t!("app.transition.starting").into(),
            Self::Connecting => t!("app.transition.connecting").into(),
            Self::Stopping => t!("app.transition.stopping").into(),
            Self::Recovering => t!("app.transition.recovering").into(),
        }
    }

    fn description(self) -> String {
        match self {
            Self::Starting | Self::Connecting => t!("app.transition.description.starting").into(),
            Self::Stopping => t!("app.transition.description.stopping").into(),
            Self::Recovering => t!("app.transition.description.recovering").into(),
        }
    }
}

#[derive(Default)]
struct ContainerRemoval {
    pending_ids: Vec<String>,
    compose_project: Option<(String, Vec<ContainerSummary>)>,
    submitting: bool,
    error: Option<String>,
}

#[derive(Default)]
struct ContainerReplacement {
    pending: Option<ContainerSummary>,
    submitting: bool,
    error: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ContainerListItem {
    Container(Box<ContainerSummary>),
    ComposeProject {
        project: String,
        containers: Vec<ContainerSummary>,
    },
}

/// Local path for a bind source reported by the engine. The managed WSL
/// backend records Windows sources as `/mnt/<drive>/...`.
fn host_mount_path(source: &str) -> PathBuf {
    #[cfg(windows)]
    if let Some(path) = compose_config::windows_drive_path(source) {
        return path;
    }
    PathBuf::from(source)
}

/// Keep the Engine's order, placing all services of a Compose project at the
/// project's first occurrence while leaving standalone containers independent.
fn group_container_list(containers: Vec<ContainerSummary>) -> Vec<ContainerListItem> {
    let mut items = Vec::new();
    let mut project_indices: HashMap<String, usize> = HashMap::new();
    for container in containers {
        let Some(project) = container.compose_project.clone() else {
            items.push(ContainerListItem::Container(Box::new(container)));
            continue;
        };
        if let Some(index) = project_indices.get(&project).copied() {
            let Some(ContainerListItem::ComposeProject { containers, .. }) = items.get_mut(index)
            else {
                unreachable!("Compose project index must reference a project row");
            };
            containers.push(container);
        } else {
            project_indices.insert(project.clone(), items.len());
            items.push(ContainerListItem::ComposeProject {
                project,
                containers: vec![container],
            });
        }
    }
    items
}

/// Remove the first `${project}-` occurrence from nested Compose container names.
fn container_list_name(container: &ContainerSummary, nested: bool) -> String {
    if nested {
        if let Some(project) = container.compose_project.as_deref() {
            return container.name.replacen(&format!("{project}-"), "", 1);
        }
    }
    container.name.clone()
}

pub struct RuskerApp {
    engine: Option<EngineService>,
    /// Set while a managed runtime start/stop is in flight.
    engine_transition: Option<EngineTransition>,
    /// Quit requested; the engine is being stopped before exiting.
    quitting: bool,
    /// The managed engine was already stopped by the quit flow, so the
    /// blocking fallback in `on_app_quit` can be skipped.
    shutdown_done: bool,
    /// Clock for loading indicators. They are driven by hand instead of
    /// `with_animation`, which freezes when the OS asks for reduced motion
    /// (Windows "Animation effects" off) — a progress spinner must move.
    motion_epoch: Instant,
    page: Page,
    /// Last page switch, used to slide the sidebar highlight and the page
    /// content in from the direction of travel.
    page_motion: PageMotion,
    /// Sidebar shows icons only (labels move into tooltips).
    sidebar_collapsed: bool,
    snapshot: EngineSnapshot,
    connected: bool,
    loading: bool,
    busy: Option<String>,
    container_actions: container_actions::ContainerActions,
    container_navigation: ContainerNavigation,
    compose_config_view: Option<Entity<compose_config::ComposeConfigView>>,
    /// Column order of the container list; `None` keeps the engine order.
    containers_sort: Option<containers::ContainerSort>,
    /// Container list shows only running containers.
    containers_running_only: bool,
    /// IDs ticked for batch removal in the container list.
    containers_checked: HashSet<String>,
    /// Compose projects expanded in the container list. Projects default to collapsed.
    compose_projects_expanded: HashSet<String>,
    container_tables: ContainerTables,
    images_table: ImageTables,
    volumes_table: VolumeTables,
    container_removal: ContainerRemoval,
    container_replacement: ContainerReplacement,
    /// Container detail tab: logs, details, mounts, exec, files, stats.
    container_tab: usize,
    container_tools: ContainerTools,
    container_stats: ContainerStatsState,
    container_terminal: Option<Entity<crate::ui::terminal::TerminalView>>,
    /// Scroll state of the container log viewer.
    container_logs_scroll: ScrollHandle,
    logs_selection: TextSelectionHandle,
    logs_focus: FocusHandle,
    logs: String,
    logs_loading: bool,
    logs_error: Option<String>,
    search_input: Entity<InputState>,
    /// Name filter of the desktop import list; separate from the container
    /// list search so the two pages do not filter each other.
    desktop_import_search: Entity<InputState>,
    pull_input: Entity<InputState>,
    create_image_input: Entity<InputState>,
    create_name_input: Entity<InputState>,
    create_command_input: Entity<InputState>,
    create_ports_input: Entity<InputState>,
    create_nvidia_gpu: bool,
    replace_image_input: Entity<InputState>,
    replace_tag_input: Entity<InputState>,
    create_error: Option<String>,
    images: ImageState,
    run: RunForm,
    volumes: VolumeState,
    container_proxy: ContainerProxyState,
    /// Session-only source selection, progress and per-item import results.
    desktop_import: DesktopImportState,
    updates: updates::UpdateState,
    volume_name_input: Entity<InputState>,
    settings: AppSettings,
    settings_ui: SettingsUiState,
    /// For updating editors from async tasks (setting text needs a window).
    window_handle: AnyWindowHandle,
    /// Last Resource Saver state the UI reacted to.
    saver_seen: bool,
    /// Last NAT LAN forwarding state shown in the Network section.
    lan_forward: LanForwardState,
    /// Last automatic engine restart state seen from the backend, and the
    /// number of completed restarts (a change means: reconnect).
    recovery: EngineRecovery,
    recovery_generation: u64,
    _saver_watch_task: Option<Task<()>>,
    runtime_host: Option<RuntimeHostService>,
    runtime_snapshot: RuntimeHostSnapshot,
    runtime_busy: Option<String>,
    /// The install / start / stop in progress; its button shows the progress.
    runtime_operation: Option<RuntimeOperation>,
    /// The WSL2 environment status is being read (refresh button spins).
    runtime_reading: bool,
    /// Docker CLI's current context, as last read (None: not read yet).
    docker_context: Option<Result<CliContext, String>>,
    /// The switch-context prompt was already considered this session.
    docker_context_prompted: bool,
    tray: Option<TrayMenu>,
    _tray_task: Option<Task<()>>,
    /// Shows the window when a second launch hands off to this instance.
    _activation_task: Option<Task<()>>,
    refresh_revision: Revision,
    logs_revision: Revision,
    _refresh_task: Option<Task<()>>,
    /// Engine event subscription that refreshes the lists on outside changes.
    engine_events: engine_events::EngineEvents,
    _action_task: Option<Task<()>>,
    _logs_task: Option<Task<()>>,
    _runtime_task: Option<Task<()>>,
    _quit_task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl RuskerApp {
    pub fn new(
        window: &mut Window,
        cx: &mut Context<Self>,
        settings_store: Option<SettingsStore>,
        settings: AppSettings,
        mut settings_warning: Option<String>,
    ) -> Self {
        let search_input = cx.new(|cx| InputState::new(window, cx));
        let desktop_import_search = cx.new(|cx| InputState::new(window, cx));
        let pull_input = cx.new(|cx| InputState::new(window, cx));
        let create_image_input = cx.new(|cx| InputState::new(window, cx));
        let create_name_input = cx.new(|cx| InputState::new(window, cx));
        let create_command_input = cx.new(|cx| InputState::new(window, cx));
        let create_ports_input = cx.new(|cx| InputState::new(window, cx));
        let replace_image_input = cx.new(|cx| InputState::new(window, cx));
        let replace_tag_input = cx.new(|cx| InputState::new(window, cx));
        let volume_name_input = cx.new(|cx| InputState::new(window, cx));
        let container_proxy = ContainerProxyState::new(window, cx);
        let subscription = cx.subscribe_in(&search_input, window, |_, _, event, _, cx| {
            if matches!(event, InputEvent::Change) {
                cx.notify();
            }
        });
        let import_search_subscription =
            cx.subscribe_in(&desktop_import_search, window, |_, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            });
        let weak = cx.weak_entity();
        let appearance_subscription = window.observe_window_appearance(move |_, app_cx| {
            let follow_system = weak
                .update(app_cx, |this, _| {
                    this.settings_ui.draft.theme == ThemePreference::System
                })
                .unwrap_or(false);
            if follow_system {
                let mode = ThemeMode::from(app_cx.window_appearance());
                change_theme(mode, app_cx);
            }
        });
        let (shared_runtime, runtime_init_error) =
            match rusker_desktop::runtime::build_shared_runtime() {
                Ok(runtime) => (Some(runtime), None),
                Err(error) => (None, Some(error.to_string())),
            };
        let (engine, error) = match &shared_runtime {
            Some(runtime) => (Some(EngineService::with_runtime(runtime.clone())), None),
            None => (
                None,
                runtime_init_error.map(|detail| EngineError::Runtime(detail).to_string()),
            ),
        };
        if let Some(error) = error {
            cx.defer_in(window, move |this, _, cx| this.notify_error(error, cx));
        }
        let runtime_host = match &shared_runtime {
            Some(runtime) => match RuntimeHostService::with_runtime(runtime.clone()) {
                Ok(host) => {
                    host.set_engine_proxy(&settings.docker_proxy);
                    host.set_transparent_proxy(&settings.transparent_proxy);
                    host.set_engine_network(&settings.network);
                    host.set_host_networking(settings.network.host_networking);
                    host.set_resource_saver(&settings.resource_saver);
                    host.set_data_location(disk_location_setting(&settings));
                    Some(host)
                }
                Err(error) => {
                    let error = error.to_string();
                    cx.defer_in(window, move |this, _, cx| this.notify_error(error, cx));
                    None
                }
            },
            // The shared runtime's failure was reported just above.
            None => None,
        };
        let saver_watch_task = runtime_host.as_ref().map(|host| {
            let mut status_rx = host.subscribe_status();
            cx.spawn(async move |this, cx| {
                while status_rx.changed().await.is_ok() {
                    if this
                        .update(cx, |this, cx| {
                            this.sync_resource_saver(cx);
                            this.sync_lan_forward(cx);
                            this.sync_engine_recovery(cx);
                            // Transparent proxy status is read when rendering.
                            cx.notify();
                        })
                        .is_err()
                    {
                        break;
                    }
                }
            })
        });
        // Like Docker Desktop, quitting the app stops the engine it owns.
        // Normally `request_quit` already did so with an animation; this is
        // the fallback for other quit paths (e.g. OS logoff). Runs
        // synchronously: GPUI only waits ~200 ms for quit futures.
        let quit_subscription = cx.on_app_quit(|this: &mut Self, _| {
            if !this.shutdown_done {
                if let Some(host) = this.runtime_host.clone() {
                    host.shutdown_blocking(Duration::from_secs(50));
                }
            }
            async {}
        });

        let (tray, tray_error) = match TrayMenu::new() {
            Ok(tray) => (Some(tray), None),
            Err(error) => (None, Some(error)),
        };
        let has_tray = tray.is_some();
        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            if has_tray {
                hide_window_to_tray(window);
            } else {
                _ = weak.update(cx, |this, cx| this.request_quit(cx));
            }
            false
        });
        if let Some(error) = tray_error {
            let warning = match settings_warning.take() {
                Some(existing) => format!("{existing}\n{error}"),
                None => error,
            };
            settings_warning = Some(warning);
        }

        let (settings_ui, mut subscriptions) =
            SettingsUiState::new(&settings, settings_store, settings_warning, window, cx);

        let app_weak = cx.weak_entity();
        let container_tables = ContainerTables::new(app_weak.clone(), window, cx);
        let images_table = ImageTables::new(app_weak.clone(), window, cx);
        let volumes_table = VolumeTables::new(app_weak, window, cx);
        let logs_selection = TextSelectionHandle::new("", cx);
        // Plain selectable text needs an explicit redraw subscription while dragging.
        subscriptions.push(logs_selection.refresh_window_on_change(window, cx));
        let logs_focus = cx.focus_handle();
        let selection_focus = logs_focus.clone();
        logs_selection.focus_with(move |window, cx| selection_focus.focus(window, cx), cx);
        cx.bind_keys([
            #[cfg(target_os = "macos")]
            KeyBinding::new("cmd-c", CopyText, Some("ContainerLogs")),
            #[cfg(not(target_os = "macos"))]
            KeyBinding::new("ctrl-c", CopyText, Some("ContainerLogs")),
        ]);

        let mut this = Self {
            engine,
            engine_transition: None,
            quitting: false,
            shutdown_done: false,
            motion_epoch: Instant::now(),
            page: Page::Overview,
            page_motion: PageMotion::default(),
            sidebar_collapsed: false,
            snapshot: EngineSnapshot::default(),
            connected: false,
            loading: false,
            busy: None,
            container_actions: container_actions::ContainerActions::default(),
            container_navigation: ContainerNavigation::default(),
            compose_config_view: None,
            containers_sort: None,
            containers_running_only: false,
            containers_checked: HashSet::new(),
            compose_projects_expanded: HashSet::new(),
            container_tables,
            images_table,
            volumes_table,
            container_removal: ContainerRemoval::default(),
            container_replacement: ContainerReplacement::default(),
            container_tab: 0,
            container_tools: ContainerTools::default(),
            container_stats: ContainerStatsState::default(),
            container_terminal: None,
            container_logs_scroll: ScrollHandle::new(),
            logs_selection,
            logs_focus,
            logs: String::new(),
            logs_loading: false,
            logs_error: None,
            search_input,
            desktop_import_search,
            pull_input,
            create_image_input,
            create_name_input,
            create_command_input,
            create_ports_input,
            create_nvidia_gpu: false,
            replace_image_input,
            replace_tag_input,
            create_error: None,
            images: ImageState::default(),
            run: RunForm::default(),
            volumes: VolumeState::default(),
            container_proxy,
            desktop_import: DesktopImportState::default(),
            updates: updates::UpdateState::with_runtime(shared_runtime),
            volume_name_input,
            settings,
            settings_ui,
            window_handle: window.window_handle(),
            saver_seen: false,
            lan_forward: LanForwardState::default(),
            recovery: EngineRecovery::default(),
            recovery_generation: 0,
            _saver_watch_task: saver_watch_task,
            runtime_host,
            runtime_snapshot: RuntimeHostSnapshot::default(),
            runtime_busy: None,
            runtime_operation: None,
            runtime_reading: false,
            docker_context: None,
            docker_context_prompted: false,
            tray,
            _tray_task: None,
            _activation_task: None,
            refresh_revision: Revision::default(),
            logs_revision: Revision::default(),
            _refresh_task: None,
            engine_events: engine_events::EngineEvents::default(),
            _action_task: None,
            _logs_task: None,
            _runtime_task: None,
            _quit_task: None,
            _subscriptions: {
                subscriptions.extend([
                    subscription,
                    import_search_subscription,
                    appearance_subscription,
                    quit_subscription,
                ]);
                subscriptions
            },
        };
        this.apply_placeholders(window, cx);
        this.check_for_updates_on_startup(cx);
        this
    }

    /// Switches the UI language (preview or applied setting). Rendered text
    /// follows on the next frame; text held outside of render is reset here.
    fn apply_language(
        &mut self,
        preference: LanguagePreference,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if rusker_desktop::i18n::resolve(preference) == &*rust_i18n::locale() {
            return;
        }
        rusker_desktop::i18n::apply(preference);
        if let Some(tray) = &self.tray {
            tray.retranslate();
        }
        self.apply_placeholders(window, cx);
        cx.refresh_windows();
    }

    /// Input placeholders in the current language.
    fn apply_placeholders(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for (input, placeholder) in [
            (&self.search_input, t!("app.placeholder.search")),
            (
                &self.desktop_import_search,
                t!("desktop_import.search_placeholder"),
            ),
            (&self.pull_input, t!("app.placeholder.pull_image")),
            (&self.create_image_input, t!("app.placeholder.create_image")),
            (&self.create_name_input, t!("app.placeholder.create_name")),
            (
                &self.create_command_input,
                t!("app.placeholder.create_command"),
            ),
            (&self.create_ports_input, t!("app.placeholder.create_ports")),
            (&self.volume_name_input, t!("app.placeholder.volume_name")),
        ] {
            let placeholder = SharedString::from(placeholder.into_owned());
            input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
        self.settings_ui.apply_placeholders(window, cx);
        self.container_proxy.apply_placeholders(window, cx);
        self.apply_run_placeholders(window, cx);
    }

    /// Brings the window back (also from the tray) each time another launch
    /// finds this instance running; see [`rusker_desktop::single_instance`].
    pub fn listen_for_activation(
        &mut self,
        mut requests: tokio::sync::mpsc::UnboundedReceiver<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self._activation_task = Some(cx.spawn_in(window, async move |_, cx| {
            while requests.recv().await.is_some() {
                if cx
                    .update(|window, _| show_window_from_tray(window))
                    .is_err()
                {
                    break;
                }
            }
        }));
    }

    pub fn start_tray_polling(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.tray.is_none() {
            return;
        }
        self._tray_task = Some(cx.spawn_in(window, async move |this, cx| loop {
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            let running = this
                .update_in(cx, |this, window, cx| {
                    let commands = this
                        .tray
                        .as_ref()
                        .map(TrayMenu::drain_commands)
                        .unwrap_or_default();
                    for command in commands {
                        this.handle_tray_command(command, window, cx);
                    }
                    let starting = matches!(
                        this.engine_phase(),
                        Some(
                            EngineTransition::Starting
                                | EngineTransition::Connecting
                                | EngineTransition::Recovering
                        )
                    );
                    if let Some(tray) = this.tray.as_mut() {
                        tray.update_animation(starting);
                    }
                    this.tray.is_some()
                })
                .unwrap_or(false);
            if !running {
                break;
            }
        }));
    }

    fn handle_tray_command(
        &mut self,
        command: TrayCommand,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match command {
            TrayCommand::Show => show_window_from_tray(window),
            TrayCommand::Hide => hide_window_to_tray(window),
            TrayCommand::Refresh => {
                show_window_from_tray(window);
                self.refresh(cx);
            }
            TrayCommand::Containers => {
                show_window_from_tray(window);
                self.navigate(Page::Containers, cx);
            }
            TrayCommand::Images => {
                show_window_from_tray(window);
                self.navigate(Page::Images, cx);
            }
            TrayCommand::Settings => {
                show_window_from_tray(window);
                self.navigate(Page::Settings, cx);
            }
            TrayCommand::Quit => {
                show_window_from_tray(window);
                self.request_quit(cx);
            }
        }
    }

    /// Quits the app, first stopping a managed engine with the stopping
    /// animation on screen instead of freezing in the quit hook.
    fn request_quit(&mut self, cx: &mut Context<Self>) {
        if self.desktop_import_running() {
            self.notify_error(t!("app.error.quit_importing"), cx);
            cx.notify();
            return;
        }
        if self.quitting {
            return;
        }
        let Some(host) = self.runtime_host.clone() else {
            cx.quit();
            return;
        };
        if !host.engine_session_running() && self.runtime_busy.is_none() {
            self.shutdown_done = true;
            cx.quit();
            return;
        }
        self.quitting = true;
        cx.notify();
        let handle = host.shutdown(Duration::from_secs(60));
        self._quit_task = Some(cx.spawn(async move |this, cx| {
            _ = handle.await;
            _ = this.update(cx, |this, cx| {
                this.shutdown_done = true;
                cx.quit();
            });
        }));
    }

    fn navigate(&mut self, page: Page, cx: &mut Context<Self>) {
        let entering_volumes = page == Page::Volumes && self.page != Page::Volumes;
        let entering_containers = page == Page::Containers && self.page != Page::Containers;
        let entering_proxy = page == Page::ContainerProxy && self.page != Page::ContainerProxy;
        if page != Page::Images || self.page != Page::Images {
            self.images.selected = None;
            self.reset_image_detail();
        }
        if page != Page::Containers {
            self.reset_container_tools();
            self.container_navigation.reset();
            self.compose_config_view = None;
        }
        self.switch_page(page);
        if entering_containers {
            self.reset_container_tools();
            // The sidebar entry always opens the container list, not the
            // detail page of the last selected container.
            self.container_navigation.reset();
            self.logs_revision.advance();
            self.logs_loading = false;
            self.logs.clear();
            self.logs_error = None;
        }
        if page == Page::Settings {
            self.refresh_runtime_host(cx);
            if self.manages_engine() {
                self.load_docker_context(cx);
            }
            // Keep unsaved edits; otherwise pick up the current file.
            if self.daemon_pending(cx).is_none() {
                self.load_daemon_config(cx);
            }
        }
        if entering_volumes && self.connected {
            self.after_volume_snapshot(cx);
        }
        if entering_proxy {
            self.enter_container_proxy(cx);
        }
        cx.notify();
    }

    /// Set the visible page and start its switch animation.
    fn switch_page(&mut self, page: Page) {
        if self.page != page {
            self.page_motion = PageMotion {
                from: self.page,
                seq: self.page_motion.seq + 1,
            };
        }
        self.page = page;
    }

    /// Launch-time hook: installs a missing runtime and starts the managed
    /// engine before connecting. External engines can connect immediately.
    pub fn startup_runtime_host(&mut self, cx: &mut Context<Self>) {
        if !self.manages_engine() {
            self.refresh(cx);
            self.refresh_runtime_host(cx);
            return;
        }
        if self.runtime_busy.is_some() || self.desktop_import_running() {
            return;
        }
        let Some(host) = self.runtime_host.clone() else {
            return;
        };
        self.runtime_busy = Some(t!("app.busy.preparing_wsl").into());
        self.runtime_operation = Some(RuntimeOperation::Start);
        self.engine_transition = Some(EngineTransition::Starting);
        cx.notify();
        let handle = host.startup(self.settings.wsl.integrations.clone());
        self._runtime_task = Some(cx.spawn(async move |this, cx| {
            let result = await_runtime_host(handle).await;
            _ = this.update(cx, |this, cx| {
                this.runtime_busy = None;
                this.runtime_operation = None;
                this.engine_transition = None;
                match result {
                    Ok(snapshot) => {
                        let ready = snapshot.engine_ready;
                        this.runtime_snapshot = snapshot;
                        if ready {
                            this.refresh(cx);
                        }
                    }
                    Err(error) => this.notify_error(error.to_string(), cx),
                }
                cx.notify();
            });
        }));
    }

    pub fn refresh_runtime_host(&mut self, cx: &mut Context<Self>) {
        if !cfg!(windows) || self.runtime_busy.is_some() || self.desktop_import_running() {
            return;
        }
        let Some(host) = self.runtime_host.clone() else {
            return;
        };
        self.runtime_busy = Some(t!("app.busy.reading_wsl").into());
        self.runtime_reading = true;
        cx.notify();
        let handle = host.snapshot(self.settings.wsl.integrations.clone());
        self._runtime_task = Some(cx.spawn(async move |this, cx| {
            let result = await_runtime_host(handle).await;
            _ = this.update(cx, |this, cx| {
                this.runtime_busy = None;
                this.runtime_reading = false;
                match result {
                    Ok(snapshot) => {
                        // E.g. the engine just left Resource Saver mode.
                        let reconnect = snapshot.engine_ready && !this.connected;
                        this.runtime_snapshot = snapshot;
                        if reconnect {
                            this.refresh(cx);
                        }
                    }
                    Err(error) => this.notify_error(error.to_string(), cx),
                }
                cx.notify();
            });
        }));
    }

    fn resource_saver_active(&self) -> bool {
        self.manages_engine()
            && self
                .runtime_host
                .as_ref()
                .is_some_and(RuntimeHostService::resource_saver_active)
    }

    /// Polled every few seconds: reacts when the backend enters Resource
    /// Saver mode, or leaves it because a client connected.
    fn sync_resource_saver(&mut self, cx: &mut Context<Self>) {
        let active = self.resource_saver_active();
        if active == self.saver_seen {
            return;
        }
        self.saver_seen = active;
        if active {
            self.connected = false;
            self.runtime_snapshot.engine_ready = false;
            // Resource Saver retains the WSL session and mounted data disk.
            self.runtime_snapshot.running = true;
            self.runtime_snapshot.resource_saver_active = true;
            cx.notify();
        } else {
            self.runtime_snapshot.resource_saver_active = false;
            self.runtime_snapshot.engine_ready = self
                .runtime_host
                .as_ref()
                .is_some_and(RuntimeHostService::engine_session_running);
            // The original operation owns the wake-up and applies its own
            // snapshot. Don't run GPU/environment probes or replace the page
            // with a reconnect animation while that operation is completing.
            if self.runtime_snapshot.engine_ready
                && !self.connected
                && self.busy.is_none()
                && !self.loading
            {
                self.refresh(cx);
            }
            cx.notify();
        }
    }

    /// Polled with Resource Saver: re-renders when the forwarded ports change.
    fn sync_lan_forward(&mut self, cx: &mut Context<Self>) {
        let state = self
            .runtime_host
            .as_ref()
            .filter(|_| self.manages_engine())
            .map(RuntimeHostService::lan_forward_state)
            .unwrap_or_default();
        if state != self.lan_forward {
            self.lan_forward = state;
            cx.notify();
        }
    }

    /// Polled with Resource Saver: follows the backend's automatic restart
    /// of a lost engine, and reconnects once it is back.
    fn sync_engine_recovery(&mut self, cx: &mut Context<Self>) {
        let Some(host) = self.runtime_host.as_ref().filter(|_| self.manages_engine()) else {
            return;
        };
        let (recovery, generation) = host.engine_recovery();
        if recovery != self.recovery {
            match &recovery {
                EngineRecovery::Restarting { .. } => {
                    self.connected = false;
                    self.runtime_snapshot.engine_ready = false;
                    self.runtime_snapshot.running = false;
                }
                EngineRecovery::Failed(message) => {
                    self.connected = false;
                    // Reported once, when recovery turns to failed.
                    self.notify_error(message.clone(), cx);
                }
                EngineRecovery::Idle => {}
            }
            self.recovery = recovery;
            cx.notify();
        }
        // A restart may also finish between two polls; either way the old
        // connection is gone.
        if generation != self.recovery_generation && self.runtime_busy.is_none() {
            self.recovery_generation = generation;
            self.connected = false;
            self.refresh_runtime_host(cx);
        }
    }

    fn run_runtime_operation(&mut self, operation: RuntimeOperation, cx: &mut Context<Self>) {
        if self.runtime_busy.is_some() || self.desktop_import_running() {
            return;
        }
        let Some(host) = self.runtime_host.clone() else {
            self.notify_error(t!("app.error.runtime_unavailable"), cx);
            return;
        };
        self.runtime_busy = Some(operation.busy_label());
        self.runtime_operation = Some(operation);
        self.engine_transition = Some(match operation {
            RuntimeOperation::Install | RuntimeOperation::Start => EngineTransition::Starting,
            RuntimeOperation::Stop => EngineTransition::Stopping,
        });
        cx.notify();
        let integrations = self.settings.wsl.integrations.clone();
        let handle = match operation {
            RuntimeOperation::Install => host.install(integrations),
            RuntimeOperation::Start => host.start(integrations),
            RuntimeOperation::Stop => host.stop(integrations),
        };
        self._runtime_task = Some(cx.spawn(async move |this, cx| {
            let result = await_runtime_host(handle).await;
            _ = this.update(cx, |this, cx| {
                this.runtime_busy = None;
                this.runtime_operation = None;
                this.engine_transition = None;
                match result {
                    Ok(snapshot) => {
                        let ready = snapshot.engine_ready;
                        this.runtime_snapshot = snapshot;
                        this.notify_success(operation.done_label(), cx);
                        if matches!(
                            operation,
                            RuntimeOperation::Install | RuntimeOperation::Start
                        ) && ready
                        {
                            this.refresh(cx);
                        }
                        if matches!(operation, RuntimeOperation::Stop) {
                            this.connected = false;
                        }
                    }
                    Err(error) => this.notify_error(error.to_string(), cx),
                }
                cx.notify();
            });
        }));
    }

    fn nvidia_gpu_available(&self) -> bool {
        #[cfg(windows)]
        if std::env::var_os("DOCKER_HOST").is_none() {
            return self.runtime_snapshot.gpu.available;
        }
        true
    }

    pub fn refresh(&mut self, cx: &mut Context<Self>) {
        // A managed engine cannot accept API requests until its lifecycle
        // operation finishes. Startup refreshes automatically once it is ready.
        if self.busy.is_some()
            || self.quitting
            || (self.manages_engine() && self.engine_transition.is_some())
        {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.loading = false;
            self.notify_error(t!("app.error.backend_unavailable"), cx);
            cx.notify();
            return;
        };

        let revision = self.refresh_revision.advance();
        self.loading = true;
        cx.notify();
        let handle = engine.snapshot();
        self._refresh_task = Some(cx.spawn(async move |this, cx| {
            let result = await_engine(handle).await;
            _ = this.update(cx, |this, cx| {
                if !this.refresh_revision.is_current(revision) {
                    return;
                }
                this.loading = false;
                match result {
                    Ok(snapshot) => {
                        let reconnected = !this.connected;
                        this.connected = true;
                        this.apply_snapshot(snapshot, cx);
                        this.after_volume_snapshot(cx);
                        this.sync_container_tools(cx);
                        this.maybe_prompt_docker_context(cx);
                        this.ensure_engine_events(reconnected, cx);
                    }
                    Err(error) => {
                        this.connected = false;
                        this.stop_container_live_tools();
                        this.notify_error(error.to_string(), cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn apply_snapshot(&mut self, snapshot: EngineSnapshot, cx: &mut Context<Self>) {
        self.reconcile_container_stats(&snapshot.containers);
        let page_changed = self.container_navigation.reconcile(&snapshot.containers);
        self.snapshot = snapshot;
        if page_changed {
            self.restore_container_page(cx);
        }
        if self
            .container_navigation
            .container()
            .is_some_and(|selected| {
                self.snapshot
                    .containers
                    .iter()
                    .any(|container| &container.id == selected && !container.is_running())
            })
        {
            self.stop_container_live_tools();
        }
        let ids: HashSet<&str> = self
            .snapshot
            .containers
            .iter()
            .map(|container| container.id.as_str())
            .collect();
        self.containers_checked
            .retain(|id| ids.contains(id.as_str()));
        self.prune_volume_selection();
        self.after_image_snapshot();
    }

    fn select_container(&mut self, id: String, cx: &mut Context<Self>) {
        if self.container_navigation.container() != Some(&id) {
            self.reset_container_tools();
            self.container_tab = 0;
        }
        self.container_navigation
            .push(ContainerPage::Container(id.clone()));
        self.compose_config_view = None;
        self.load_logs(id, cx);
    }

    /// Returns to the page from which the container detail was opened.
    fn close_container_detail(&mut self, cx: &mut Context<Self>) {
        self.container_navigation.back();
        self.restore_container_page(cx);
    }

    fn show_container_list(&mut self, cx: &mut Context<Self>) {
        self.container_navigation.reset();
        self.restore_container_page(cx);
    }

    fn restore_container_page(&mut self, cx: &mut Context<Self>) {
        self.reset_container_tools();
        self.compose_config_view = None;
        self.logs_revision.advance();
        self._logs_task = None;
        self.logs_loading = false;
        self.logs.clear();
        self.logs_error = None;
        match self.container_navigation.current().clone() {
            ContainerPage::Container(id) => {
                self.container_tab = 0;
                self.load_logs(id, cx);
            }
            ContainerPage::ComposeProject(project) => self.load_compose_logs(&project, cx),
            ContainerPage::ComposeConfig(project) => self.open_compose_config(&project, cx),
            ContainerPage::List | ContainerPage::Import => {}
        }
        cx.notify();
    }

    fn load_logs(&mut self, id: String, cx: &mut Context<Self>) {
        let Some(engine) = self.engine.clone() else {
            return;
        };
        let revision = self.logs_revision.advance();
        self.logs_loading = true;
        self.logs_error = None;
        self.logs.clear();
        cx.notify();
        let handle = engine.container_logs(id);
        self._logs_task = Some(cx.spawn(async move |this, cx| {
            let result = await_engine(handle).await;
            _ = this.update(cx, |this, cx| {
                if !this.logs_revision.is_current(revision) {
                    return;
                }
                this.logs_loading = false;
                match result {
                    Ok(logs) => {
                        this.logs = logs;
                        this.container_logs_scroll.scroll_to_bottom();
                    }
                    Err(error) => this.logs_error = Some(error.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn start_container_action(
        &mut self,
        id: String,
        action: ContainerAction,
        cx: &mut Context<Self>,
    ) {
        if self.container_action_busy(&id) {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.notify_error(t!("app.error.engine_unavailable"), cx);
            cx.notify();
            return;
        };
        let handle = engine.container_actions(vec![id.clone()], action);
        self.run_container_action(
            container_actions::ActionTarget::Container(id.clone()),
            HashSet::from([id]),
            action,
            handle,
            cx,
        );
    }

    fn remove_image(&mut self, id: String, cx: &mut Context<Self>) {
        if self.busy.is_some() {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.notify_error(t!("app.error.engine_unavailable"), cx);
            cx.notify();
            return;
        };
        let handle = engine.remove_image(id);
        self.run_snapshot_operation(t!("app.op.remove_image").into(), handle, cx);
    }

    /// True when the app manages the engine itself (Windows, no
    /// `DOCKER_HOST`), so settings can be applied directly.
    fn manages_engine(&self) -> bool {
        cfg!(windows) && self.runtime_host.is_some() && std::env::var_os("DOCKER_HOST").is_none()
    }

    fn run_snapshot_operation(
        &mut self,
        label: String,
        handle: JoinHandle<Result<EngineSnapshot, EngineError>>,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() {
            return;
        }
        let revision = self.refresh_revision.advance();
        self.busy = Some(t!("app.operation_progress", operation = label).into());
        self.loading = false;
        cx.notify();
        self._action_task = Some(cx.spawn(async move |this, cx| {
            let result = await_engine(handle).await;
            _ = this.update(cx, |this, cx| {
                if !this.refresh_revision.is_current(revision) {
                    return;
                }
                this.busy = None;
                match result {
                    Ok(snapshot) => {
                        this.connected = true;
                        this.apply_snapshot(snapshot, cx);
                        this.notify_success(t!("app.operation_done", operation = label), cx);
                        this.after_volume_snapshot(cx);
                        this.sync_container_tools(cx);
                    }
                    Err(error) => this.notify_error(error.to_string(), cx),
                }
                cx.notify();
            });
        }));
    }

    fn confirm_replace_container(
        &mut self,
        container: &ContainerSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if container.is_compose() || self.busy.is_some() {
            return;
        }
        let image = ImageTagReference::parse(&container.image);
        self.replace_image_input.update(cx, |input, cx| {
            input.set_value(image.repository.clone(), window, cx)
        });
        self.replace_tag_input.update(cx, |input, cx| {
            input.set_value(image.default_tag().unwrap_or(""), window, cx)
        });
        self.container_replacement = ContainerReplacement {
            pending: Some(container.clone()),
            ..ContainerReplacement::default()
        };
        let title = t!("app.dialog.replace_container.title", name = container.name).into_owned();
        let description = t!("app.dialog.replace_container.description").into_owned();
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let Some(this) = weak.upgrade() else {
                return dialog;
            };
            let replacement = &this.read(cx).container_replacement;
            let submitting = replacement.submitting;
            let error = replacement.error.clone();
            let image_input = this.read(cx).replace_image_input.clone();
            let tag_input = this.read(cx).replace_tag_input.clone();
            let submit = weak.clone();
            let confirm = weak.clone();
            let cancel = weak.clone();
            dialog
                .title(title.clone())
                .description(description.clone())
                .child(form_field(
                    t!("app.image"),
                    &image_input,
                    t!("app.replace_image_hint"),
                    cx,
                ))
                .child(form_field(
                    t!("app.image_tag"),
                    &tag_input,
                    t!("app.replace_tag_hint"),
                    cx,
                ))
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().danger)
                        .child(t!("app.replace_image_warning")),
                )
                .keyboard(!submitting)
                .on_ok(move |_, _, cx| {
                    _ = confirm.update(cx, |this, cx| this.submit_replace_container(cx));
                    false
                })
                .on_cancel(move |_, _, cx| {
                    cancel
                        .upgrade()
                        .is_none_or(|this| !this.read(cx).container_replacement.submitting)
                })
                .when_some(error, |dialog, error| {
                    dialog.child(div().text_sm().text_color(cx.theme().danger).child(error))
                })
                .footer(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            button("cancel-replace-container")
                                .outline()
                                .label(t!("app.cancel"))
                                .disabled(submitting)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            button("submit-replace-container")
                                .danger()
                                .label(if submitting {
                                    t!("app.replacing")
                                } else {
                                    t!("app.replace")
                                })
                                .loading(submitting)
                                .disabled(submitting)
                                .on_click(move |_, _, cx| {
                                    _ = submit.update(cx, |this, cx| {
                                        this.submit_replace_container(cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn submit_replace_container(&mut self, cx: &mut Context<Self>) {
        if self.container_replacement.submitting || self.busy.is_some() {
            return;
        }
        let Some(container) = self.container_replacement.pending.clone() else {
            return;
        };
        if container.is_compose() {
            return;
        }
        let repository = self.replace_image_input.read(cx).value().trim().to_string();
        if repository.is_empty()
            || repository.chars().any(char::is_whitespace)
            || repository.contains('@')
            || ImageTagReference::parse(&repository).has_tag()
        {
            self.container_replacement.error =
                Some(t!("app.error.invalid_image_name", image = repository).into_owned());
            cx.notify();
            return;
        }
        let tag = self.replace_tag_input.read(cx).value().trim().to_string();
        if !tag.is_empty() && !valid_image_tag(&tag) {
            self.container_replacement.error =
                Some(t!("app.error.invalid_image_tag", tag = tag).into_owned());
            cx.notify();
            return;
        }
        let original = ImageTagReference::parse(&container.image);
        let image = if tag.is_empty() && repository == original.repository {
            None
        } else if tag.is_empty() {
            Some(repository)
        } else {
            Some(format!("{repository}:{tag}"))
        };
        let Some(engine) = self.engine.clone() else {
            self.container_replacement.error =
                Some(t!("app.error.engine_unavailable").into_owned());
            cx.notify();
            return;
        };

        let handle = engine.replace_container(container.id.clone(), image);
        let revision = self.refresh_revision.advance();
        self.container_replacement.submitting = true;
        self.container_replacement.error = None;
        self.busy = Some(t!("app.replacing").into_owned());
        self.loading = false;
        cx.notify();
        self._action_task = Some(cx.spawn(async move |this, cx| {
            let result = await_engine(handle).await;
            _ = this.update(cx, |this, cx| {
                if !this.refresh_revision.is_current(revision) {
                    return;
                }
                this.busy = None;
                this.container_replacement.submitting = false;
                match result {
                    Ok((_new_id, snapshot)) => {
                        this.connected = true;
                        this.apply_snapshot(snapshot, cx);
                        this.after_volume_snapshot(cx);
                        this.sync_container_tools(cx);
                        let window = this.window_handle;
                        _ = cx.update_window(window, |_, window, cx| window.close_dialog(cx));
                        this.notify_success(
                            t!("app.notice.container_replaced", name = container.name),
                            cx,
                        );
                    }
                    Err(error) => {
                        this.container_replacement.error = Some(error.to_string());
                        // A failure after the new container started can leave a
                        // partially completed replacement; show its actual state.
                        this.refresh(cx);
                    }
                }
                cx.notify();
            });
        }));
    }

    fn confirm_remove_container(
        &mut self,
        container: &ContainerSummary,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.open_remove_containers_dialog(
            vec![container.id.clone()],
            t!("app.dialog.remove_container.title", name = container.name).into(),
            t!("app.dialog.remove_container.description").into(),
            window,
            cx,
        );
    }

    fn confirm_remove_containers(
        &mut self,
        containers: Vec<ContainerSummary>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if containers.is_empty() || self.busy.is_some() {
            return;
        }
        let mut listed: Vec<String> = containers
            .iter()
            .take(8)
            .map(|container| format!("{} ({})", container.name, short_id(&container.id)))
            .collect();
        if containers.len() > listed.len() {
            listed.push("…".into());
        }
        let title = t!(
            "app.dialog.remove_containers.title",
            count = containers.len()
        )
        .into();
        let description = t!(
            "app.dialog.remove_containers.description",
            containers = listed.join("\n")
        )
        .into();
        let ids = containers
            .into_iter()
            .map(|container| container.id)
            .collect();
        self.open_remove_containers_dialog(ids, title, description, window, cx);
    }

    fn confirm_remove_compose_project(
        &mut self,
        project: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.busy.is_some() {
            return;
        }
        let containers: Vec<_> = self
            .snapshot
            .containers
            .iter()
            .filter(|container| container.compose_project.as_deref() == Some(project.as_str()))
            .cloned()
            .collect();
        if containers.is_empty() {
            return;
        }
        let ids = containers
            .iter()
            .map(|container| container.id.clone())
            .collect();
        self.open_remove_containers_dialog(
            ids,
            t!("app.dialog.remove_compose.title", project = project).into(),
            t!("app.dialog.remove_compose.description").into(),
            window,
            cx,
        );
        self.container_removal.compose_project = Some((project, containers));
    }

    fn open_remove_containers_dialog(
        &mut self,
        ids: Vec<String>,
        title: String,
        description: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if ids.is_empty() || self.busy.is_some() {
            return;
        }
        self.container_removal = ContainerRemoval {
            pending_ids: ids,
            ..ContainerRemoval::default()
        };
        let weak = cx.weak_entity();
        window.open_alert_dialog(cx, move |dialog, _, cx| {
            let Some(this) = weak.upgrade() else {
                return dialog;
            };
            let removal = &this.read(cx).container_removal;
            let submitting = removal.submitting;
            let error = removal.error.clone();
            let submit = weak.clone();
            let confirm = weak.clone();
            let cancel = weak.clone();
            dialog
                .title(title.clone())
                .description(description.clone())
                .keyboard(!submitting)
                .on_ok(move |_, _, cx| {
                    _ = confirm.update(cx, |this, cx| this.submit_remove_containers(cx));
                    // Close only after the engine reports success.
                    false
                })
                .on_cancel(move |_, _, cx| {
                    cancel
                        .upgrade()
                        .is_none_or(|this| !this.read(cx).container_removal.submitting)
                })
                .when_some(error, |dialog, error| {
                    dialog.child(div().text_sm().text_color(cx.theme().danger).child(error))
                })
                .footer(
                    div()
                        .flex()
                        .justify_end()
                        .gap_2()
                        .child(
                            button("cancel-remove-containers")
                                .outline()
                                .label(t!("app.cancel"))
                                .disabled(submitting)
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            button("submit-remove-containers")
                                .danger()
                                .label(if submitting {
                                    t!("app.deleting")
                                } else {
                                    t!("app.delete")
                                })
                                .loading(submitting)
                                .disabled(submitting)
                                .on_click(move |_, _, cx| {
                                    _ = submit.update(cx, |this, cx| {
                                        this.submit_remove_containers(cx);
                                    });
                                }),
                        ),
                )
        });
    }

    fn submit_remove_containers(&mut self, cx: &mut Context<Self>) {
        if self.container_removal.submitting
            || (self.container_removal.pending_ids.is_empty()
                && self.container_removal.compose_project.is_none())
            || self.busy.is_some()
        {
            return;
        }
        let Some(engine) = self.engine.clone() else {
            self.container_removal.error = Some(t!("app.error.engine_unavailable").into());
            cx.notify();
            return;
        };
        let ids = self.container_removal.pending_ids.clone();
        let total = ids.len();
        let compose_project = self.container_removal.compose_project.clone();
        let handle = if let Some((project, containers)) = &compose_project {
            engine.compose_down(project.clone(), containers.clone())
        } else {
            engine.remove_containers(ids)
        };
        let revision = self.refresh_revision.advance();
        self.container_removal.submitting = true;
        self.container_removal.error = None;
        self.busy = Some(t!("app.deleting").into());
        self.loading = false;
        cx.notify();
        self._action_task = Some(cx.spawn(async move |this, cx| {
            let result = await_engine(handle).await;
            _ = this.update(cx, |this, cx| {
                if !this.refresh_revision.is_current(revision) {
                    return;
                }
                this.busy = None;
                this.container_removal.submitting = false;
                match result {
                    Ok((snapshot, failures)) => {
                        this.connected = true;
                        // On retry, do not submit containers already deleted by a partial success.
                        this.container_removal.pending_ids.retain(|id| {
                            snapshot
                                .containers
                                .iter()
                                .any(|container| &container.id == id)
                        });
                        this.apply_snapshot(snapshot, cx);
                        this.after_volume_snapshot(cx);
                        this.sync_container_tools(cx);
                        if failures.is_empty() {
                            let window = this.window_handle;
                            _ = cx.update_window(window, |_, window, cx| window.close_dialog(cx));
                            this.notify_success(
                                if let Some((project, _)) = &compose_project {
                                    t!("app.notice.compose_removed", project = project)
                                } else {
                                    t!("app.notice.containers_removed", count = total)
                                },
                                cx,
                            );
                        } else if compose_project.is_some() {
                            this.container_removal.error = Some(failures.join("\n"));
                        } else {
                            this.container_removal.error = Some(
                                t!(
                                    "app.error.containers_partial",
                                    removed = total - failures.len(),
                                    failed = failures.len(),
                                    errors = failures.join("\n")
                                )
                                .into(),
                            );
                        }
                    }
                    Err(error) => this.container_removal.error = Some(error.to_string()),
                }
                cx.notify();
            });
        }));
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> Div {
        // While the engine starts or stops, the whole menu is placeholders
        // (Docker Desktop-style); the app bar gear still opens settings.
        let placeholders = self.engine_phase().is_some();
        let nav = div()
            .w(px(self.sidebar_width()))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .py_3()
            .flex()
            .flex_col()
            .gap_1();
        let skeleton = || {
            div()
                .mx_2()
                .h(px(36.))
                .flex()
                .items_center()
                .child(Skeleton::new().h(px(28.)).rounded_md())
        };
        let separator = div().mx_3().my_2().h(px(1.)).bg(cx.theme().border);
        if placeholders {
            return nav
                .children((0..if cfg!(windows) { 5 } else { 4 }).map(|_| skeleton()))
                .child(separator)
                .child(skeleton());
        }
        nav.relative()
            .child(self.nav_highlight(cx))
            .child(self.nav_item(Page::Overview, IconName::LayoutDashboard, cx))
            .child(self.nav_item(Page::Containers, AssetIcon::Container, cx))
            .child(self.nav_item(Page::Images, AssetIcon::Layers2, cx))
            .child(self.nav_item(Page::Volumes, AssetIcon::Database, cx))
            .when(cfg!(windows), |this| {
                this.child(self.nav_item(Page::ContainerProxy, AssetIcon::Waypoints, cx))
            })
            .child(separator)
            .child(self.nav_item(Page::Settings, IconName::Settings, cx))
            .child(div().flex_1())
            .child(self.sidebar_toggle(cx))
    }

    /// Top of a sidebar row inside the nav column, mirroring its layout:
    /// padding, fixed-height rows with gaps, and the separator before
    /// Settings.
    fn nav_slot_top(page: Page) -> f32 {
        let main_rows = if cfg!(windows) { 5. } else { 4. };
        let row = NAV_ROW_HEIGHT + NAV_ROW_GAP;
        match page {
            Page::Settings => {
                NAV_PADDING_TOP + main_rows * row + NAV_SEPARATOR_HEIGHT + NAV_ROW_GAP
            }
            page => NAV_PADDING_TOP + page.order() as f32 * row,
        }
    }

    /// Selected-row background that glides from the previous page's row to
    /// the current one.
    fn nav_highlight(&self, cx: &mut Context<Self>) -> AnyElement {
        let to = Self::nav_slot_top(self.page);
        let highlight = div()
            .absolute()
            .left(px(8.))
            .right(px(8.))
            .top(px(to))
            .h(px(NAV_ROW_HEIGHT))
            .rounded_md()
            .bg(cx.theme().primary.opacity(0.16));
        let motion = self.page_motion;
        if motion.seq == 0 {
            return highlight.into_any_element();
        }
        let from = Self::nav_slot_top(motion.from);
        highlight
            .with_animation(
                ("nav-highlight", motion.seq),
                Animation::new(Duration::from_millis(PAGE_MOTION_MS)).with_easing(ease_out_quint()),
                move |this, delta| this.top(px(from + (to - from) * delta)),
            )
            .into_any_element()
    }

    fn sidebar_width(&self) -> f32 {
        if self.sidebar_collapsed {
            SIDEBAR_COLLAPSED_WIDTH
        } else {
            SIDEBAR_WIDTH
        }
    }

    /// Bottom row of the sidebar that collapses it to icons or expands it.
    fn sidebar_toggle(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let collapsed = self.sidebar_collapsed;
        let (icon, label) = if collapsed {
            (
                IconName::PanelLeftOpen,
                t!("app.sidebar.expand").into_owned(),
            )
        } else {
            (
                IconName::PanelLeftClose,
                t!("app.sidebar.collapse").into_owned(),
            )
        };
        div()
            .id("sidebar-toggle")
            .mx_2()
            .px_3()
            .h(px(36.))
            .rounded_md()
            .flex()
            .items_center()
            .when(collapsed, |this| this.justify_center())
            .gap_3()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .cursor_pointer()
            .hover(|style| style.bg(cx.theme().sidebar_accent))
            .child(Icon::new(icon).small())
            .when(!collapsed, |this| this.child(label.clone()))
            .when(collapsed, |this| {
                this.tooltip(move |window, cx| Tooltip::new(label.clone()).build(window, cx))
            })
            .on_click(cx.listener(|this, _, _, cx| {
                this.sidebar_collapsed = !this.sidebar_collapsed;
                cx.notify();
            }))
    }

    /// The engine phase that replaces engine-backed pages with the
    /// starting/stopping animation, if any.
    fn engine_phase(&self) -> Option<EngineTransition> {
        if self.quitting {
            return Some(EngineTransition::Stopping);
        }
        if let Some(transition) = self.engine_transition {
            return Some(transition);
        }
        if self.recovering() {
            return Some(EngineTransition::Recovering);
        }
        (self.loading && !self.connected).then_some(EngineTransition::Connecting)
    }

    /// The backend is restarting an engine that went away unexpectedly.
    fn recovering(&self) -> bool {
        matches!(self.recovery, EngineRecovery::Restarting { .. })
    }

    /// Spinning ring driven by `motion_epoch`; `render` keeps frames coming
    /// while one is on screen (see `wants_motion`).
    fn loading_ring(&self, size: Pixels, color: Option<Hsla>) -> Icon {
        let turn = self.motion_epoch.elapsed().as_secs_f32() / SPINNER_PERIOD_SECS;
        Icon::new(IconName::LoaderCircle)
            .with_size(Size::Size(size))
            .when_some(color, |this, color| this.text_color(color))
            .transform(Transformation::rotate(percentage(turn.fract())))
    }

    /// Whether a loading indicator is visible and needs animation frames.
    fn wants_motion(&self) -> bool {
        self.engine_phase().is_some()
            || self.runtime_busy.is_some()
            || self.run.submitting
            || self.desktop_import_running()
            || self.desktop_import_scanning()
    }

    /// Centered spinner with a title, faded and slid in when the phase
    /// changes (the animation id is per phase, so it replays).
    fn render_engine_transition(&self, phase: EngineTransition, cx: &mut Context<Self>) -> Div {
        let accent = cx.theme().primary;
        div().flex_1().min_h_0().flex().justify_center().child(
            div()
                .id(SharedString::from(format!("engine-{}", phase.key())))
                .pt(px(140.))
                .px_6()
                .flex()
                .flex_col()
                .items_center()
                .gap_4()
                .child(self.loading_ring(px(56.), Some(accent)))
                .child(
                    div()
                        .mt_2()
                        .text_lg()
                        .font_semibold()
                        .text_color(cx.theme().foreground)
                        .child(if self.quitting {
                            t!("app.transition.quitting")
                        } else {
                            phase.title().into()
                        }),
                )
                .child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(phase.description()),
                )
                .with_animation(
                    SharedString::from(format!("engine-{}-enter", phase.key())),
                    Animation::new(Duration::from_millis(450)).with_easing(ease_out_quint()),
                    |this, delta| this.opacity(delta).mt(px(16. * (1. - delta))),
                ),
        )
    }

    /// Docker Desktop-style navigation row: full-width, icon + label, the
    /// selected page highlighted with a tinted background.
    fn nav_item(
        &self,
        page: Page,
        icon: impl Into<Icon>,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let selected = self.page == page;
        let collapsed = self.sidebar_collapsed;
        div()
            .id(SharedString::from(format!("nav-{}", page.key())))
            .mx_2()
            .px_3()
            .h(px(NAV_ROW_HEIGHT))
            .rounded_md()
            .flex()
            .items_center()
            .when(collapsed, |this| this.justify_center())
            .gap_3()
            .text_sm()
            .cursor_pointer()
            .when(selected, |this| this.font_semibold())
            .when(!selected, |this| {
                this.hover(|style| style.bg(cx.theme().sidebar_accent))
            })
            .child(Icon::new(icon).small())
            .when(!collapsed, |this| this.child(page.title()))
            .when(collapsed, |this| {
                this.tooltip(move |window, cx| Tooltip::new(page.title()).build(window, cx))
            })
            .on_click(cx.listener(move |this, _, _, cx| {
                this.navigate(page, cx);
            }))
    }

    fn render_header(&self, show_refresh: bool, cx: &mut Context<Self>) -> Div {
        page_bar(cx)
            .justify_between()
            .child(page_title(self.page.title()))
            .when(show_refresh, |this| {
                this.child(
                    button("refresh")
                        .outline()
                        .small()
                        .icon(IconName::RefreshCw)
                        .label(if self.loading {
                            t!("app.refreshing")
                        } else {
                            t!("app.refresh")
                        })
                        .disabled(self.loading || self.busy.is_some())
                        .on_click(cx.listener(|this, _, _, cx| this.refresh(cx))),
                )
            })
    }

    /// First-run state where pointing at desktop import helps: Windows, a
    /// connected engine, and no containers yet.
    fn offers_desktop_import(&self) -> bool {
        cfg!(windows) && self.connected && self.snapshot.containers.is_empty()
    }

    /// Overview card leading existing Docker Desktop users to the import page.
    fn render_import_guide(&self, cx: &mut Context<Self>) -> Div {
        outlined_panel(cx)
            .p_5()
            .flex()
            .items_center()
            .gap_4()
            .child(
                Icon::new(AssetIcon::Import)
                    .size(px(32.))
                    .text_color(cx.theme().primary),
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
                            .text_base()
                            .font_semibold()
                            .child(t!("desktop_import.guide.title")),
                    )
                    .child(muted(t!("desktop_import.guide.body"), cx)),
            )
            .child(
                button("overview-open-desktop-import")
                    .pointer(true)
                    .primary()
                    .label(t!("desktop_import.guide.action"))
                    .on_click(cx.listener(|this, _, _, cx| this.open_desktop_import(cx))),
            )
    }

    fn render_overview(&self, cx: &mut Context<Self>) -> Div {
        let engine = &self.snapshot.engine;
        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(page_bar(cx).child(page_title(t!("app.overview.heading"))))
            .child(
                div().flex_1().min_h_0().child(
                    div()
                        .id("overview-page")
                        .size_full()
                        .overflow_y_scroll()
                        .p_6()
                        .child(
                            div()
                                .flex()
                                .flex_col()
                                .gap_6()
                                .child(
                                    div()
                                        .w_full()
                                        .flex()
                                        .gap_4()
                                        .child(stat_card(
                                            t!("app.overview.all_containers"),
                                            self.snapshot.containers.len().to_string(),
                                            t!("app.overview.all_containers_detail"),
                                            cx,
                                        ))
                                        .child(stat_card(
                                            t!("app.overview.running"),
                                            self.snapshot.running_containers().to_string(),
                                            t!(
                                                "app.overview.not_running",
                                                count = self.snapshot.stopped_containers()
                                            ),
                                            cx,
                                        ))
                                        .child(stat_card(
                                            t!("app.overview.images"),
                                            self.snapshot.images.len().to_string(),
                                            t!("app.overview.images_detail"),
                                            cx,
                                        ))
                                        .child(stat_card(
                                            t!("app.overview.volumes"),
                                            self.snapshot.volumes.len().to_string(),
                                            t!(
                                                "app.overview.volumes_in_use",
                                                count = self
                                                    .snapshot
                                                    .volumes
                                                    .iter()
                                                    .filter(|volume| self
                                                        .snapshot
                                                        .volume_in_use(&volume.name))
                                                    .count()
                                            ),
                                            cx,
                                        )),
                                )
                                .when(self.offers_desktop_import(), |this| {
                                    this.child(self.render_import_guide(cx))
                                })
                                .child(
                                    outlined_panel(cx)
                                        .p_5()
                                        .flex()
                                        .flex_col()
                                        .gap_4()
                                        .child(
                                            div()
                                                .text_lg()
                                                .font_semibold()
                                                .child(t!("app.overview.engine_info")),
                                        )
                                        .child(detail_row(t!("app.name"), engine.name.clone(), cx))
                                        .child(detail_row("Engine", engine.version.clone(), cx))
                                        .child(detail_row("API", engine.api_version.clone(), cx))
                                        .child(detail_row(
                                            t!("app.os"),
                                            engine.operating_system.clone(),
                                            cx,
                                        ))
                                        .child(detail_row(
                                            t!("app.arch"),
                                            engine.architecture.clone(),
                                            cx,
                                        )),
                                ),
                        ),
                ),
            )
    }

    fn render_containers(&self, cx: &mut Context<Self>) -> Div {
        if *self.container_navigation.current() == ContainerPage::Import {
            return self.render_desktop_import_page(cx);
        }
        if let Some(project) = self.container_navigation.compose_project() {
            let containers: Vec<ContainerSummary> = self
                .snapshot
                .containers
                .iter()
                .filter(|container| container.compose_project.as_deref() == Some(project.as_str()))
                .cloned()
                .collect();
            return self.render_compose_project_detail(project, &containers, cx);
        }
        let selected = self
            .container_navigation
            .container()
            .and_then(|id| {
                self.snapshot
                    .containers
                    .iter()
                    .find(|container| &container.id == id)
            })
            .cloned();
        match selected {
            Some(container) => self.render_container_detail(&container, cx),
            None => self.render_container_list(cx),
        }
    }

    /// Docker Desktop-style container list: usage summary, search and the
    /// running-only switch above a table with selection and row actions.
    fn render_container_list(&self, cx: &mut Context<Self>) -> Div {
        let query = self.search_input.read(cx).value().to_string();
        let all_containers = &self.snapshot.containers;
        let containers: Vec<ContainerSummary> = all_containers
            .iter()
            .filter(|container| {
                container_matches(container, &query)
                    && (!self.containers_running_only || container.is_running())
            })
            .cloned()
            .collect();
        let shown = containers.len();
        let running = all_containers
            .iter()
            .filter(|container| container.is_running())
            .count();
        let busy = self.busy.is_some();
        let mut checked: Vec<String> = self.containers_checked.iter().cloned().collect();
        checked.sort();
        let selected_containers: Vec<ContainerSummary> = all_containers
            .iter()
            .filter(|container| self.containers_checked.contains(&container.id))
            .cloned()
            .collect();

        let latest_stats: Vec<_> = all_containers
            .iter()
            .filter(|container| container.is_running())
            .filter_map(|container| self.container_stats.latest(&container.id))
            .collect();
        let cpu_total = latest_stats.iter().try_fold(0.0, |total, stats| {
            stats.cpu_percent.map(|value| total + value)
        });
        let cpu_usage = if running == 0 {
            format_cpu_usage(0.0, self.snapshot.engine.cpus)
        } else {
            cpu_total.map_or_else(
                || t!("app.not_available").into_owned(),
                |total| format_cpu_usage(total, self.snapshot.engine.cpus),
            )
        };
        let memory_usage = if running > 0 && latest_stats.is_empty() {
            t!("app.not_available").into_owned()
        } else {
            let used = latest_stats.iter().fold(0u64, |total, stats| {
                total.saturating_add(stats.memory_bytes)
            });
            format_memory_usage(used, self.snapshot.engine.memory_bytes)
        };

        let title = page_bar(cx)
            .child(page_title(t!("app.page.containers")))
            .child(page_summary(
                t!(
                    "app.containers.summary",
                    running = running,
                    total = all_containers.len()
                ),
                cx,
            ))
            .child(div().flex_1())
            .when(cfg!(windows), |this| {
                this.child(
                    button("open-desktop-import")
                        .pointer(true)
                        .outline()
                        .icon(AssetIcon::Import)
                        .label(t!("desktop_import.action.open"))
                        .on_click(cx.listener(|this, _, _, cx| this.open_desktop_import(cx))),
                )
            })
            .child(
                button("open-create-container")
                    .pointer(true)
                    .primary()
                    .icon(IconName::Plus)
                    .label(t!("app.create"))
                    .disabled(busy)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.open_create_container_dialog(None, window, cx);
                    })),
            );

        let usage_row = div()
            .flex()
            .items_start()
            .gap_8()
            .child(container_usage(
                "cpu",
                t!("app.containers.cpu_usage"),
                t!("app.containers.cpu_usage_tooltip"),
                &cpu_usage,
                cx,
            ))
            .child(container_usage(
                "memory",
                t!("app.containers.memory_usage"),
                t!("app.containers.memory_usage_tooltip"),
                &memory_usage,
                cx,
            ));

        let toolbar = div()
            .flex()
            .items_center()
            .gap_3()
            .child(
                div().w(px(340.)).child(
                    Input::new(&self.search_input)
                        .prefix(Icon::new(IconName::Search).small())
                        .cleanable(true),
                ),
            )
            .child(
                Switch::new("container-running-only")
                    .checked(self.containers_running_only)
                    .label(t!("app.containers.running_only").into_owned())
                    .on_change(cx.listener(|this, checked: &bool, _, cx| {
                        this.containers_running_only = *checked;
                        cx.notify();
                    })),
            )
            .child(div().flex_1())
            .when(!checked.is_empty(), |this| {
                let count = checked.len();
                let selected = selected_containers.clone();
                this.child(
                    list_action_button("clear-container-selection", cx.theme().primary, cx)
                        .label(t!("app.clear_selection"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.containers_checked.clear();
                            cx.notify();
                        })),
                )
                .child(
                    button("remove-checked-containers")
                        .pointer(true)
                        .danger()
                        .icon(AssetIcon::Trash)
                        .label(t!("app.remove_selected", count = count))
                        .disabled(busy)
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.confirm_remove_containers(selected.clone(), window, cx);
                        })),
                )
            });

        let empty = if all_containers.is_empty() {
            ContainerEmpty::All {
                offer_import: cfg!(windows),
            }
        } else if self.containers_running_only && running == 0 {
            ContainerEmpty::Running
        } else {
            ContainerEmpty::Filtered
        };
        let footer = div()
            .flex()
            .justify_end()
            .text_sm()
            .text_color(cx.theme().muted_foreground)
            .child(t!("app.containers.shown", count = shown));

        let mut list = group_container_list(containers);
        if let Some(sort) = self.containers_sort {
            let usage = |container: &ContainerSummary| {
                container
                    .is_running()
                    .then(|| self.container_stats.latest(&container.id))
                    .flatten()
                    .map(|stats| (stats.cpu_percent, stats.memory_bytes))
            };
            sort.apply(&mut list, &usage);
        }

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(title)
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .p_6()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(usage_row)
                    .child(toolbar)
                    .child(self.container_tables.render(
                        list,
                        empty,
                        &self.compose_projects_expanded,
                        self.containers_sort,
                        cx,
                    ))
                    .child(footer),
            )
    }

    /// Container detail page: breadcrumb, identity header with the Docker
    /// Desktop action cluster and logs / details / mounts / exec / files / stats tabs.
    fn render_container_detail(&self, container: &ContainerSummary, cx: &mut Context<Self>) -> Div {
        let busy = self.busy.is_some();
        let action_busy = self.container_action_busy(&container.id);
        let running = container.is_running();
        let start_action = if container.is_paused() {
            ContainerAction::Unpause
        } else {
            ContainerAction::Start
        };
        let status = if container.status.trim().is_empty() {
            container.state.clone()
        } else {
            container.status.clone()
        };
        let tab = self.container_tab.min(5);
        let weak = cx.weak_entity();
        let back_weak = weak.clone();
        let parent_project = self.container_navigation.parent_project().cloned();
        let back_tooltip = if parent_project.is_some() {
            t!("app.compose.back_to_project")
        } else {
            t!("app.back_to_containers")
        };
        let start_id = container.id.clone();
        let stop_id = container.id.clone();
        let restart_id = container.id.clone();
        let remove_container = container.clone();
        let logs_id = container.id.clone();
        let logs_for_copy = self.logs.clone();

        let actions = div()
            .flex()
            .items_center()
            .gap_2()
            .child(
                button("stop-container")
                    .secondary()
                    .icon(IconName::Square)
                    .tooltip(t!("app.stop"))
                    .disabled(action_busy || !running)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_container_action(stop_id.clone(), ContainerAction::Stop, cx);
                    })),
            )
            .child(
                button("start-container")
                    .primary()
                    .icon(IconName::Play)
                    .tooltip(start_action.label())
                    .disabled(action_busy || running)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_container_action(start_id.clone(), start_action, cx);
                    })),
            )
            .child(
                button("restart-container")
                    .outline()
                    .icon(IconName::RotateCw)
                    .tooltip(t!("app.restart"))
                    .disabled(action_busy)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.start_container_action(
                            restart_id.clone(),
                            ContainerAction::Restart,
                            cx,
                        );
                    })),
            )
            .child(
                button("remove-container")
                    .danger()
                    .icon(AssetIcon::Trash)
                    .tooltip(t!("app.delete"))
                    .disabled(busy)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.confirm_remove_container(&remove_container, window, cx);
                    })),
            );

        let tabs = div()
            .flex()
            .items_center()
            .gap_2()
            .px_6()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                TabBar::new("container-detail-tabs")
                    .underline()
                    .flex_1()
                    .selected_index(tab)
                    .child(Tab::new().cursor_pointer().label(t!("app.tab.logs")))
                    .child(Tab::new().cursor_pointer().label(t!("app.tab.inspect")))
                    .child(Tab::new().cursor_pointer().label(t!("app.tab.mounts")))
                    .child(Tab::new().cursor_pointer().label(t!("app.tab.terminal")))
                    .child(Tab::new().cursor_pointer().label(t!("app.tab.files")))
                    .child(Tab::new().cursor_pointer().label(t!("app.tab.stats")))
                    .on_click({
                        let weak = weak.clone();
                        move |index, window, cx| {
                            _ = weak.update(cx, |this, cx| {
                                this.select_container_tab(*index, cx);
                                if *index == 3 {
                                    if let Some(terminal) = &this.container_terminal {
                                        terminal
                                            .update(cx, |terminal, cx| terminal.focus(window, cx));
                                    }
                                }
                            });
                        }
                    }),
            )
            .when(tab == 1, |tabs| {
                tabs.child(
                    Switch::new("container-inspect-json")
                        .checked(!self.container_tools.inspect_summary)
                        .label("Raw JSON")
                        .on_change(cx.listener(|this, checked: &bool, _, cx| {
                            this.container_tools.inspect_summary = !*checked;
                            cx.notify();
                        })),
                )
                .child(
                    button("refresh-container-inspect")
                        .ghost()
                        .small()
                        .icon(IconName::RotateCw)
                        .tooltip(t!("app.refresh_inspect"))
                        .on_click(cx.listener(|this, _, _, cx| this.load_container_inspect(cx))),
                )
            })
            .when(tab == 0, |tabs| {
                tabs.child(
                    button("copy-container-logs")
                        .ghost()
                        .small()
                        .icon(IconName::Copy)
                        .tooltip(t!("app.copy_logs"))
                        .disabled(self.logs.is_empty())
                        .on_click(move |_, _, cx| {
                            cx.write_to_clipboard(ClipboardItem::new_string(logs_for_copy.clone()));
                        }),
                )
            })
            .when(tab == 0, |tabs| {
                tabs.child(
                    button("refresh-container-logs")
                        .ghost()
                        .small()
                        .icon(IconName::RotateCw)
                        .tooltip(t!("app.refresh_logs"))
                        .disabled(self.logs_loading)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.load_logs(logs_id.clone(), cx);
                        })),
                )
            });

        let content = match tab {
            1 if !self.container_tools.inspect_summary => {
                self.render_container_inspect_tab(cx).into_any_element()
            }
            1 => self.render_container_details_tab(cx).into_any_element(),
            2 => self
                .render_container_mounts_tab(container, cx)
                .into_any_element(),
            3 => self
                .render_container_exec_tab(container, cx)
                .into_any_element(),
            4 => self
                .render_container_files_tab(container, cx)
                .into_any_element(),
            5 => self
                .render_container_stats_tab(container, cx)
                .into_any_element(),
            _ => self.render_container_logs_tab(cx).into_any_element(),
        };

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .child(
                div().px_6().pt_4().child(
                    Breadcrumb::new()
                        .child(
                            BreadcrumbItem::new(t!("app.page.containers").into_owned())
                                .text_color(cx.theme().primary)
                                .on_click(move |_, _, cx| {
                                    _ = back_weak
                                        .update(cx, |this, cx| this.show_container_list(cx));
                                }),
                        )
                        .when_some(parent_project, |breadcrumb, project| {
                            breadcrumb.child(
                                BreadcrumbItem::new(project)
                                    .text_color(cx.theme().primary)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.close_container_detail(cx);
                                    })),
                            )
                        })
                        .child(BreadcrumbItem::new(container.name.clone())),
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
                        button("container-back")
                            .ghost()
                            .small()
                            .icon(IconName::ChevronLeft)
                            .tooltip(back_tooltip)
                            .on_click(
                                cx.listener(|this, _, _, cx| this.close_container_detail(cx)),
                            ),
                    )
                    .child(
                        Icon::new(AssetIcon::Container)
                            .size(px(40.))
                            .text_color(if running {
                                cx.theme().success
                            } else {
                                cx.theme().muted_foreground
                            }),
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
                                    .text_2xl()
                                    .font_semibold()
                                    .truncate()
                                    .child(container.name.clone()),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_4()
                                    .flex_wrap()
                                    .text_sm()
                                    .child(copyable_value(
                                        "copy-detail-id",
                                        AssetIcon::Link,
                                        short_id(&container.id),
                                        t!("app.copy_container_id"),
                                        cx.theme().foreground,
                                        cx.theme().muted_foreground,
                                    ))
                                    .child(copyable_value(
                                        "copy-detail-image",
                                        AssetIcon::Link,
                                        container.image.clone(),
                                        t!("app.copy_image_ref"),
                                        cx.theme().primary,
                                        cx.theme().muted_foreground,
                                    ))
                                    .child(
                                        div()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(format_port_bindings(&container.ports)),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_6()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .items_end()
                                    .gap_1()
                                    .child(div().text_xs().font_semibold().child(t!("app.status")))
                                    .child(
                                        div()
                                            .text_sm()
                                            .text_color(cx.theme().muted_foreground)
                                            .child(status),
                                    ),
                            )
                            .child(actions),
                    ),
            )
            .child(tabs)
            .child(content)
    }

    fn copy_selected_logs(&mut self, _: &CopyText, window: &mut Window, cx: &mut Context<Self>) {
        let text = TextSelection::selected_text(window, cx);
        if text.is_empty() {
            cx.propagate();
            return;
        }
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn logs_scroll_area(&self, id: &'static str, cx: &mut Context<Self>) -> Stateful<Div> {
        div()
            .id(id)
            .track_focus(&self.logs_focus)
            .key_context("ContainerLogs")
            .on_action(cx.listener(Self::copy_selected_logs))
            .on_mouse_down_out(|_, window, cx| {
                // The window selection layer also starts gestures outside text.
                GlobalState::suppress_text_selection(cx);
                TextSelection::end(window, cx);
            })
            .on_any_mouse_down(
                cx.listener(|this, event: &gpui_kit::MouseDownEvent, window, cx| {
                    if event.button == MouseButton::Left {
                        window.prevent_default();
                        this.logs_focus.focus(window, cx);
                    } else {
                        GlobalState::suppress_text_selection(cx);
                        TextSelection::end(window, cx);
                    }
                }),
            )
            .on_mouse_move(|event, window, cx| {
                if event.pressed_button != Some(MouseButton::Left) {
                    TextSelection::end(window, cx);
                }
            })
    }

    fn render_container_logs_tab(&self, cx: &mut Context<Self>) -> Div {
        let is_placeholder =
            self.logs_loading || self.logs_error.is_some() || self.logs.trim().is_empty();
        let text = if self.logs_loading {
            t!("app.logs.loading").to_string()
        } else if let Some(error) = &self.logs_error {
            error.clone()
        } else if self.logs.trim().is_empty() {
            t!("app.logs.empty").to_string()
        } else {
            self.logs.clone()
        };
        let color = if self.logs_error.is_some() {
            cx.theme().danger
        } else if is_placeholder {
            cx.theme().muted_foreground
        } else {
            cx.theme().foreground
        };

        div()
            .flex_1()
            .min_h_0()
            .relative()
            .child(
                self.logs_scroll_area("container-log-scroll", cx)
                    .size_full()
                    .overflow_scroll()
                    .track_scroll(&self.container_logs_scroll)
                    .child(
                        div()
                            .p_4()
                            .font_family(cx.theme().mono_font_family.clone())
                            .text_xs()
                            .text_color(color)
                            .when(!is_placeholder, |this| this.whitespace_nowrap())
                            .child(
                                SelectableText::with_handle(
                                    "container-log-text",
                                    self.logs_selection.clone(),
                                    text,
                                )
                                .selection_color(cx.theme().selection),
                            ),
                    ),
            )
            .when(!is_placeholder, |this| {
                this.child(
                    div().absolute().bottom_4().right_6().child(
                        button("container-logs-bottom")
                            .outline()
                            .icon(IconName::ArrowDown)
                            .tooltip(t!("app.scroll_to_bottom"))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.container_logs_scroll.scroll_to_bottom();
                                cx.notify();
                            })),
                    ),
                )
            })
    }

    fn render_container_details_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("container-details-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .child(self.render_container_inspect_fields(cx))
    }

    fn render_container_mounts_tab(
        &self,
        container: &ContainerSummary,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let content = if container.mounts.is_empty() {
            empty_state(
                t!("app.empty.no_mounts"),
                t!("app.empty.no_mounts_hint"),
                cx,
            )
        } else {
            let mut table = div().flex().flex_col().child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(t!("container_detail.mount_host")),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .child(t!("container_detail.mount_container")),
                    ),
            );
            let last = container.mounts.len() - 1;
            for (index, mount) in container.mounts.iter().enumerate() {
                let source = if mount.is_volume() {
                    let name = mount.source.clone();
                    let volume_name = name.clone();
                    div()
                        .id(("container-mount", index))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_color(cx.theme().primary)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.navigate(Page::Volumes, cx);
                            this.open_volume(volume_name.clone(), cx);
                        }))
                        .child(
                            Icon::new(AssetIcon::Database)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(div().truncate().child(name))
                } else {
                    let path = host_mount_path(&mount.source);
                    let label = path.display().to_string();
                    div()
                        .id(("container-mount", index))
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .cursor_pointer()
                        .text_color(cx.theme().primary)
                        .on_click(move |_, _, cx| {
                            // Open a bound directory itself; select a bound file
                            // in its parent folder.
                            if path.is_dir() {
                                cx.open_with_system(&path);
                            } else {
                                cx.reveal_path(&path);
                            }
                        })
                        .child(
                            Icon::new(IconName::Folder)
                                .small()
                                .text_color(cx.theme().muted_foreground),
                        )
                        .child(div().truncate().child(label))
                };
                table = table.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_4()
                        .px_4()
                        .py_3()
                        .when(index < last, |row| {
                            row.border_b_1().border_color(cx.theme().border)
                        })
                        .text_sm()
                        .child(source)
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .truncate()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(mount.destination.clone()),
                        ),
                );
            }
            table
        };

        div()
            .id("container-mounts-scroll")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .p_6()
            .child(content)
    }
}

/// Transparent list action using the shared theme's hover and pressed colors.
fn list_action_button(id: impl Into<ElementId>, color: Hsla, cx: &App) -> Button {
    button(id).pointer(true).custom(
        ButtonCustomVariant::new(cx)
            .foreground(color)
            .hover(cx.theme().button_hover)
            .active(cx.theme().button_active),
    )
}

/// Formats CPU as used / available, where 100% is one logical CPU.
fn format_cpu_usage(used: f64, available_cpus: u32) -> String {
    format!(
        "{} / {}",
        container_detail::format_cpu(Some(used)),
        container_detail::format_cpu(Some(f64::from(available_cpus) * 100.0))
    )
}

/// Formats memory as used / available.
fn format_memory_usage(used: u64, available: u64) -> String {
    format!("{} / {}", format_bytes(used), format_bytes(available))
}

/// Usage summary block shown above the container table.
fn container_usage(
    key: &'static str,
    title: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    value: &str,
    cx: &App,
) -> impl IntoElement {
    let muted = cx.theme().muted_foreground;
    let title = title.into();
    let tooltip = tooltip.into();
    div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .child(div().text_sm().font_medium().child(title))
                .child(
                    div()
                        .id(SharedString::from(format!("container-usage-{key}")))
                        .child(Icon::new(IconName::Info).xsmall().text_color(muted))
                        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx)),
                ),
        )
        .child(div().text_sm().text_color(muted).child(value.to_string()))
}

/// A link-coloured value that copies `text` when clicked.
fn copyable_value(
    id: impl Into<ElementId>,
    icon: impl Into<AssetIcon>,
    text: impl Into<SharedString>,
    tooltip: impl Into<SharedString>,
    text_color: Hsla,
    icon_color: Hsla,
) -> impl IntoElement {
    let text: SharedString = text.into();
    let copy_text = text.clone();
    let tooltip = tooltip.into();
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_1()
        .min_w_0()
        .cursor_pointer()
        .hover(|style| style.underline())
        .tooltip(move |window, cx| Tooltip::new(tooltip.clone()).build(window, cx))
        .on_click(move |_, _, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(ClipboardItem::new_string(copy_text.to_string()));
        })
        .child(Icon::new(icon.into()).xsmall().text_color(icon_color))
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_color(text_color)
                .child(text),
        )
}

/// Custom content spans the menu row, including its horizontal padding,
/// so both the icon and label (and the space around them) use a pointer.
/// Keep the handler on PopupMenuItem to preserve dismissal and keyboard activation.
fn container_menu_item(label: impl Into<SharedString>, icon: impl Into<Icon>) -> PopupMenuItem {
    container_menu_item_enabled(label, icon, true)
}

fn container_menu_item_enabled(
    label: impl Into<SharedString>,
    icon: impl Into<Icon>,
    enabled: bool,
) -> PopupMenuItem {
    let label = label.into();
    let icon: Icon = icon.into();
    PopupMenuItem::element(move |_, cx| {
        div()
            .flex_1()
            .min_h(px(26.))
            .mx_neg_2()
            .px_2()
            .flex()
            .items_center()
            .gap_1()
            .when(enabled, |this| this.cursor_pointer())
            .when(!enabled, |this| {
                this.cursor_default()
                    .text_color(cx.theme().muted_foreground)
            })
            .child(icon.clone().xsmall())
            .child(label.clone())
    })
    .disabled(!enabled)
}

fn container_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    container: &ContainerSummary,
    weak: gpui_kit::WeakEntity<RuskerApp>,
) -> gpui_kit::component::menu::PopupMenu {
    let detail_container = container.clone();
    let detail_weak = weak.clone();
    let restart_id = container.id.clone();
    let restart_weak = weak.clone();
    let replace_container = container.clone();
    let replace_weak = weak;
    let id = container.id.clone();
    let image = container.image.clone();
    let mut menu = menu
        .item(
            container_menu_item(t!("app.view_details"), AssetIcon::Container).on_click(
                move |_, _, cx| {
                    _ = detail_weak.update(cx, |this, cx| {
                        this.select_container(detail_container.id.clone(), cx);
                    });
                },
            ),
        )
        .item(
            container_menu_item(t!("app.restart"), IconName::RotateCw).on_click(move |_, _, cx| {
                _ = restart_weak.update(cx, |this, cx| {
                    this.start_container_action(restart_id.clone(), ContainerAction::Restart, cx);
                });
            }),
        );
    if !container.is_compose() {
        menu = menu.item(
            container_menu_item(t!("app.replace"), IconName::RefreshCw).on_click(
                move |_, window, cx| {
                    _ = replace_weak.update(cx, |this, cx| {
                        this.confirm_replace_container(&replace_container, window, cx);
                    });
                },
            ),
        );
    }
    menu.separator()
        .item(
            container_menu_item(t!("app.copy_container_id"), IconName::Copy).on_click(
                move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(id.clone()));
                },
            ),
        )
        .item(
            container_menu_item(t!("app.copy_image_ref"), IconName::Copy).on_click(
                move |_, _, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(image.clone()));
                },
            ),
        )
}

impl Render for RuskerApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let settings_scrolling = self.tick_settings_scroll();
        if settings_scrolling || self.wants_motion() {
            // Keep redrawing while a loading indicator is visible.
            window.request_animation_frame();
        }
        let phase = self.engine_phase();
        // Settings stays usable mid-transition (reached via the app bar
        // gear); everything else shows the start/stop animation alone.
        let transition = phase.filter(|_| self.quitting || self.page != Page::Settings);
        let page = match (self.page, transition) {
            (_, Some(phase)) => self.render_engine_transition(phase, cx),
            (Page::Overview, None) => self.render_overview(cx),
            (Page::Containers, None) => self.render_containers(cx),
            (Page::Images, None) => self.render_images(cx),
            (Page::Volumes, None) => self.render_volumes(cx),
            (Page::ContainerProxy, None) => self.render_container_proxy(cx),
            (Page::Settings, None) => self.render_settings(cx),
        };
        let mut content = div().flex_1().min_w_0().h_full().flex().flex_col();
        if transition.is_none() {
            // These pages carry their own title row (list) or breadcrumb
            // (detail) in the page body.
            let own_title = matches!(
                self.page,
                Page::Overview | Page::Containers | Page::Volumes | Page::ContainerProxy
            );
            if !own_title {
                // The images page has its own refresh button next to the
                // last-refresh time, so the header one would be a duplicate.
                let show_refresh = phase.is_none() && self.page != Page::Images;
                content = content.child(self.render_header(show_refresh, cx));
            }
        }

        let content = content.child(page);
        let motion = self.page_motion;
        let content = if motion.seq == 0 {
            content.into_any_element()
        } else {
            // Moving down the sidebar brings the page up from below, moving
            // up brings it down from above.
            let shift = if self.page.order() >= motion.from.order() {
                PAGE_ENTER_SHIFT
            } else {
                -PAGE_ENTER_SHIFT
            };
            content
                .with_animation(
                    ("page-enter", motion.seq),
                    Animation::new(Duration::from_millis(PAGE_MOTION_MS))
                        .with_easing(ease_out_quint()),
                    move |this, delta| this.relative().top(px(shift * (1. - delta))).opacity(delta),
                )
                .into_any_element()
        };

        let body = div()
            .flex_1()
            .min_h_0()
            .flex()
            .child(self.render_sidebar(cx))
            .child(content);

        window_border().child(
            div()
                .size_full()
                .bg(cx.theme().background)
                .text_color(cx.theme().foreground)
                .flex()
                .flex_col()
                .on_mouse_down(MouseButton::Left, |_, window, cx| {
                    // Focusable controls prevent the default mouse-down behavior.
                    // Any other press is on passive UI and should clear focus.
                    if !window.default_prevented() {
                        window.blur(cx);
                    }
                })
                .child(self.render_app_bar(window, cx))
                .child(body)
                .child(self.render_status_bar(cx)),
        )
    }
}

const SIDEBAR_WIDTH: f32 = 216.;
const SIDEBAR_COLLAPSED_WIDTH: f32 = 56.;
/// Sidebar layout, shared by the rows and the sliding highlight.
const NAV_PADDING_TOP: f32 = 12.;
const NAV_ROW_HEIGHT: f32 = 36.;
const NAV_ROW_GAP: f32 = 4.;
/// One-pixel rule plus its 8px vertical margins.
const NAV_SEPARATOR_HEIGHT: f32 = 17.;
/// Length of a page switch (sidebar highlight and content entrance).
const PAGE_MOTION_MS: u64 = 280;
/// How far, in pixels, the new page travels vertically as it fades in.
const PAGE_ENTER_SHIFT: f32 = 24.;
/// Seconds per spinner revolution.
const SPINNER_PERIOD_SECS: f32 = 0.9;
/// Seconds per status-dot breath.
const STATUS_PULSE_PERIOD_SECS: f32 = 1.6;
const APP_BAR_HEIGHT: f32 = 58.;
const WINDOW_BUTTON_WIDTH: f32 = 56.;
/// Shared widths for the separate selection and status columns.
const TABLE_CHECK_COLUMN: f32 = 34.;
const TABLE_STATUS_COLUMN: f32 = 51.;
/// Container table column defaults; DataTable owns subsequent width changes.
const CONTAINER_EXPAND_COLUMN: f32 = 25.;
const CONTAINER_NAME_COLUMN: f32 = 160.;
const CONTAINER_ID_COLUMN: f32 = 108.;
const CONTAINER_IMAGE_COLUMN: f32 = 160.;
const CONTAINER_PORTS_COLUMN: f32 = 128.;
const CONTAINER_CPU_COLUMN: f32 = 104.;
const CONTAINER_MEMORY_COLUMN: f32 = 176.;
const CONTAINER_CREATED_COLUMN: f32 = 112.;
const CONTAINER_ACTIONS_COLUMN: f32 = 108.;

fn table_control_cell() -> Div {
    // Definite height keeps controls centered even on the first layout pass.
    div()
        .w_full()
        .h(Size::Large.table_row_height())
        .flex()
        .items_center()
        .justify_center()
}

/// Header cell for a text column, vertically centered. Percentage heights are
/// not resolved on the table's first layout pass, so it uses the definite row
/// height. A column flex keeps the name full width, so the column's text
/// alignment (e.g. right) still applies.
fn table_text_header_cell() -> Div {
    div()
        .w_full()
        .h(Size::Large.table_row_height())
        .flex()
        .flex_col()
        .justify_center()
}

fn table_control_header_cell(width: Pixels, cx: &App) -> Div {
    // DataTable reserves space for sorting even on non-sortable columns.
    // Keep narrow headers at their full width and separators out of layout.
    table_control_cell()
        .w(width)
        .flex_shrink_0()
        .relative()
        .child(
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right_0()
                .w(px(1.))
                .bg(cx.theme().border),
        )
}

fn table_horizontal_scrollbar<H: ScrollbarHandle + Clone>(
    handle: &H,
    content_width: Option<Pixels>,
) -> Div {
    let mut scrollbar = Scrollbar::horizontal(handle)
        .mode(ScrollbarMode::Always)
        .viewport_from_layout();
    if let Some(width) = content_width {
        scrollbar = scrollbar.scroll_size(gpui_kit::size(width, px(0.)));
    }
    div()
        .relative()
        .w_full()
        .h(Scrollbar::width())
        .flex_shrink_0()
        .overflow_hidden()
        .child(scrollbar)
}

/// App bar background: Docker Desktop-like brand blue, a deeper navy in
/// dark mode. Accents and indicators use `theme.primary` instead.
fn app_bar_color(cx: &App) -> Hsla {
    if cx.theme().mode.is_dark() {
        rgb(0x1E3A8A).into()
    } else {
        rgb(0x1D63ED).into()
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum WindowButton {
    Minimize,
    Maximize,
    Close,
}

impl RuskerApp {
    /// Top app bar replacing the native caption: brand on the left, empty
    /// space as the drag region, and fixed minimize / maximize / close
    /// buttons in the top-right corner.
    ///
    /// Only the brand and spacer are drag regions, so buttons inside the bar
    /// never get swallowed by the caption hit test. On Windows the buttons
    /// map to native hit-test areas (Snap Layouts on hover, WM_CLOSE on
    /// close, so "hide to tray" still applies); on Linux they act on
    /// click; on macOS the native traffic lights are kept.
    fn render_app_bar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let maximized = window.is_maximized();
        let leading_inset = if cfg!(target_os = "macos") { 80. } else { 16. };
        div()
            .id("app-bar")
            .h(px(APP_BAR_HEIGHT))
            .flex_shrink_0()
            .flex()
            .items_center()
            .bg(app_bar_color(cx))
            .text_color(gpui_kit::white())
            .child(
                drag_region(div().id("app-bar-brand"))
                    .h_full()
                    .pl(px(leading_inset))
                    .pr_4()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        gpui_kit::img(crate::APP_LOGO_PATH)
                            .size(px(36.))
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex()
                            .items_baseline()
                            .gap_1()
                            .child(div().text_xl().font_bold().child("rusker"))
                            .child(div().text_xl().child("desktop")),
                    ),
            )
            .child(drag_region(div().id("app-bar-drag")).flex_1().h_full())
            .when_some(self.render_app_bar_update_button(cx), |this, pill| {
                this.child(pill)
            })
            .child(
                div()
                    .id("app-bar-settings")
                    .size(px(40.))
                    .mr_2()
                    .rounded_md()
                    .flex()
                    .items_center()
                    .justify_center()
                    .cursor_pointer()
                    .hover(|style| style.bg(gpui_kit::white().opacity(0.16)))
                    .child(Icon::new(IconName::Settings).size(px(20.)))
                    .on_click(cx.listener(|this, _, _, cx| this.navigate(Page::Settings, cx))),
            )
            .when(!cfg!(target_os = "macos"), |this| {
                this.child(self.window_button(WindowButton::Minimize, maximized))
                    .child(self.window_button(WindowButton::Maximize, maximized))
                    .child(self.window_button(WindowButton::Close, maximized))
            })
    }

    fn window_button(&self, button: WindowButton, maximized: bool) -> impl IntoElement {
        let (id, icon, area) = match button {
            WindowButton::Minimize => (
                "window-minimize",
                IconName::WindowMinimize,
                WindowControlArea::Min,
            ),
            WindowButton::Maximize if maximized => (
                "window-restore",
                IconName::WindowRestore,
                WindowControlArea::Max,
            ),
            WindowButton::Maximize => (
                "window-maximize",
                IconName::WindowMaximize,
                WindowControlArea::Max,
            ),
            WindowButton::Close => (
                "window-close",
                IconName::WindowClose,
                WindowControlArea::Close,
            ),
        };
        let has_tray = self.tray.is_some();
        let is_close = button == WindowButton::Close;
        div()
            .id(id)
            .cursor_pointer()
            .w(px(WINDOW_BUTTON_WIDTH))
            .h_full()
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .when(is_close, |this| {
                this.hover(|style| style.bg(rgb(0xE81123)))
                    .active(|style| style.bg(rgb(0xC50F1F)))
            })
            .when(!is_close, |this| {
                this.hover(|style| style.bg(gpui_kit::white().opacity(0.16)))
                    .active(|style| style.bg(gpui_kit::white().opacity(0.24)))
            })
            .child(Icon::new(icon).size(px(20.)))
            .when(cfg!(windows), |this| this.window_control_area(area))
            .when(cfg!(target_os = "linux"), |this| {
                this.on_mouse_down(MouseButton::Left, |_, window, cx| {
                    window.prevent_default();
                    cx.stop_propagation();
                })
                .on_click(move |_, window, cx| {
                    cx.stop_propagation();
                    match button {
                        WindowButton::Minimize => window.minimize_window(),
                        WindowButton::Maximize => window.zoom_window(),
                        // Same behaviour as `on_window_should_close`.
                        WindowButton::Close if has_tray => hide_window_to_tray(window),
                        WindowButton::Close => window.remove_window(),
                    }
                })
            })
    }

    /// Bottom status bar: engine state on the left (aligned with the
    /// sidebar), engine resources and counts in the middle, versions right.
    fn render_status_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let (label, color) = self.engine_status(cx);
        let engine = &self.snapshot.engine;
        let mut facts: Vec<String> = Vec::new();
        if self.connected {
            if engine.cpus > 0 {
                facts.push(t!("app.statusbar.cpus", count = engine.cpus).to_string());
            }
            if engine.memory_bytes > 0 {
                facts.push(
                    t!(
                        "app.statusbar.memory",
                        size = format_bytes(engine.memory_bytes)
                    )
                    .to_string(),
                );
            }
            facts.push(
                t!(
                    "app.statusbar.containers",
                    running = self.snapshot.running_containers(),
                    total = self.snapshot.containers.len()
                )
                .to_string(),
            );
            facts.push(t!("app.statusbar.images", count = self.snapshot.images.len()).to_string());
            facts
                .push(t!("app.statusbar.volumes", count = self.snapshot.volumes.len()).to_string());
            if let Some(gpu) = self
                .runtime_snapshot
                .gpu
                .available
                .then(|| self.runtime_snapshot.gpu.name.clone())
                .flatten()
            {
                facts.push(format!("GPU {gpu}"));
            }
        }
        let engine_version = (self.connected && !engine.version.is_empty())
            .then(|| format!("Docker Engine {} · {}", engine.version, engine.architecture));

        div()
            .h(px(30.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .border_t_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().sidebar)
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .child(
                div()
                    .w(px(self.sidebar_width()))
                    .h_full()
                    .flex_shrink_0()
                    .px_4()
                    .flex()
                    .items_center()
                    .when(self.sidebar_collapsed, |this| this.justify_center())
                    .gap_2()
                    .border_r_1()
                    .border_color(cx.theme().border)
                    .child(self.render_status_dot(color))
                    .when(!self.sidebar_collapsed, |this| {
                        this.child(div().font_medium().text_color(color).child(label))
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_4()
                    .overflow_hidden()
                    .children(
                        facts
                            .into_iter()
                            .map(|fact| div().flex_shrink_0().child(fact)),
                    ),
            )
            .child(
                div()
                    .px_4()
                    .flex()
                    .items_center()
                    .gap_4()
                    .flex_shrink_0()
                    .when_some(engine_version, |this, version| this.child(version))
                    .child(format!("v{}", rusker_desktop::update::CURRENT_VERSION)),
            )
    }

    /// Status bar dot; breathes while the engine starts or stops.
    fn render_status_dot(&self, color: Hsla) -> Div {
        let dot = div().size(px(8.)).rounded_full().bg(color);
        if !self.wants_motion() {
            return dot;
        }
        let t = self.motion_epoch.elapsed().as_secs_f32() / STATUS_PULSE_PERIOD_SECS;
        dot.opacity(pulsating_between(0.25, 1.)(t.fract()))
    }

    /// Engine state shown in the status bar, combining the Docker API
    /// connection with the managed runtime's lifecycle.
    fn engine_status(&self, cx: &App) -> (String, Hsla) {
        if self.quitting {
            return (t!("app.status.engine_stopping").into(), cx.theme().warning);
        }
        match self
            .engine_transition
            .or(self.recovering().then_some(EngineTransition::Recovering))
        {
            Some(EngineTransition::Stopping) => {
                return (t!("app.status.engine_stopping").into(), cx.theme().warning)
            }
            Some(EngineTransition::Starting) => {
                return (t!("app.status.engine_starting").into(), cx.theme().warning)
            }
            Some(EngineTransition::Recovering) => {
                return (
                    t!("app.status.engine_restarting").into(),
                    cx.theme().warning,
                )
            }
            _ => {}
        }
        if self.connected {
            return (t!("app.status.engine_running").into(), cx.theme().success);
        }
        if self.resource_saver_active() {
            return (t!("app.status.saver").into(), cx.theme().info);
        }
        if let Some(busy) = &self.runtime_busy {
            return (
                busy.trim_end_matches('…').to_string() + "…",
                cx.theme().warning,
            );
        }
        // Backend readiness precedes the original action's fresh snapshot.
        // Read the live session rather than the periodically polled snapshot:
        // during that gap connected/loading can both be false, even though
        // the engine is already handling the request that woke it.
        let session_running = self.manages_engine()
            && self
                .runtime_host
                .as_ref()
                .is_some_and(RuntimeHostService::engine_session_running);
        if let Some(label) = engine_reconnect_label(
            session_running,
            self.connected,
            self.busy.is_some(),
            self.loading,
        ) {
            return (label, cx.theme().warning);
        }
        let label = if cfg!(windows) && !self.runtime_snapshot.installed && self.manages_engine() {
            t!("app.status.not_installed")
        } else {
            t!("app.status.stopped")
        };
        (label.into_owned(), cx.theme().danger)
    }
}

/// A live managed session must not be labelled stopped merely because the
/// action/snapshot that establishes the UI connection has not completed yet.
fn engine_reconnect_label(
    session_running: bool,
    connected: bool,
    busy: bool,
    loading: bool,
) -> Option<String> {
    if connected {
        None
    } else if session_running && busy {
        Some(t!("app.status.recovering").into())
    } else if session_running || loading {
        Some(t!("app.status.connecting").into())
    } else {
        None
    }
}

#[cfg(test)]
mod container_list_tests {
    use super::{container_list_name, group_container_list, ContainerListItem};
    use rusker_desktop::model::ContainerSummary;

    fn container(id: &str, compose_project: Option<&str>) -> ContainerSummary {
        ContainerSummary {
            id: id.into(),
            name: id.into(),
            compose_project: compose_project.map(str::to_owned),
            ..ContainerSummary::default()
        }
    }

    #[test]
    fn nested_names_remove_the_first_project_name_occurrence() {
        for (name, expected) in [
            ("shop-web-1", "web-1"),
            ("shop-shop-web-1", "shop-web-1"),
            ("custom-shop-web-1", "custom-web-1"),
            ("shop_database_1", "shop_database_1"),
            ("other-web-1", "other-web-1"),
        ] {
            let mut member = container(name, Some("shop"));
            member.compose_replace = Some("frontend".into());
            assert_eq!(container_list_name(&member, true), expected);
            assert_eq!(container_list_name(&member, false), name);
        }
        assert_eq!(
            container_list_name(&container("shop-web-1", None), true),
            "shop-web-1"
        );
    }

    #[test]
    fn compose_services_group_at_the_projects_first_occurrence() {
        let items = group_container_list(vec![
            container("web", Some("shop")),
            container("standalone", None),
            container("database", Some("shop")),
            container("proxy", Some("edge")),
        ]);

        assert_eq!(items.len(), 3);
        match &items[0] {
            ContainerListItem::ComposeProject {
                project,
                containers,
            } => {
                assert_eq!(project, "shop");
                assert_eq!(
                    containers
                        .iter()
                        .map(|container| container.id.as_str())
                        .collect::<Vec<_>>(),
                    ["web", "database"]
                );
            }
            other => panic!("expected shop project, got {other:?}"),
        }
        assert!(matches!(
            &items[1],
            ContainerListItem::Container(container) if container.id == "standalone"
        ));
        assert!(matches!(
            &items[2],
            ContainerListItem::ComposeProject { project, .. } if project == "edge"
        ));
    }
}

#[cfg(test)]
mod engine_status_tests {
    use super::engine_reconnect_label;

    #[test]
    fn wake_up_action_is_not_reported_as_stopped_before_snapshot() {
        // Saver has cleared, but action deliberately sets loading=false and
        // connected remains false until its full snapshot has arrived.
        assert_eq!(
            engine_reconnect_label(true, false, true, false).as_deref(),
            Some("Engine recovering…")
        );
        // Also covers an external CLI wake-up before the next UI poll.
        assert_eq!(
            engine_reconnect_label(true, false, false, false).as_deref(),
            Some("Connecting to Engine…")
        );
    }

    #[test]
    fn actual_stop_and_success_do_not_get_a_reconnect_label() {
        assert_eq!(engine_reconnect_label(false, false, false, false), None);
        assert_eq!(engine_reconnect_label(false, false, true, false), None);
        assert_eq!(engine_reconnect_label(true, true, true, false), None);
        assert_eq!(
            engine_reconnect_label(false, false, false, true).as_deref(),
            Some("Connecting to Engine…")
        );
    }
}

/// Marks an element as a window drag region: native caption hit-testing on
/// Windows, `start_window_move` elsewhere. Double-click maximizes.
fn drag_region(element: Stateful<Div>) -> Stateful<Div> {
    if cfg!(windows) {
        return element.window_control_area(WindowControlArea::Drag);
    }
    element.on_mouse_down(MouseButton::Left, |event, window, _| {
        if event.click_count >= 2 {
            if cfg!(target_os = "macos") {
                window.titlebar_double_click();
            } else {
                window.zoom_window();
            }
        } else {
            window.start_window_move();
        }
    })
}

pub fn apply_theme(preference: ThemePreference, cx: &mut App) {
    match preference {
        ThemePreference::System => {
            cx.set_window_appearance(None);
            let mode = ThemeMode::from(cx.window_appearance());
            change_theme(mode, cx);
        }
        ThemePreference::Light => {
            cx.set_window_appearance(Some(WindowAppearance::Light));
            change_theme(ThemeMode::Light, cx);
        }
        ThemePreference::Dark => {
            cx.set_window_appearance(Some(WindowAppearance::Dark));
            change_theme(ThemeMode::Dark, cx);
        }
    }
}

/// The saved disk location, `None` for the default.
/// Pointing-hand cursor for enabled controls; gpui-component buttons and
/// switches otherwise show the arrow.
trait PointerCursor: gpui_kit::Styled + Sized {
    fn pointer(self, enabled: bool) -> Self {
        if enabled {
            self.cursor_pointer()
        } else {
            self.cursor_default()
        }
    }
}

impl<T: gpui_kit::Styled> PointerCursor for T {}

#[derive(Clone, Copy)]
enum CalloutKind {
    Info,
    Warning,
}

/// Tinted notice box with an icon and a title, like Docker Desktop's
/// "WSL2 backend" panel.
fn callout(
    kind: CalloutKind,
    title: impl Into<SharedString>,
    body: impl IntoElement,
    cx: &App,
) -> Div {
    let (color, icon) = match kind {
        CalloutKind::Info => (cx.theme().info, AssetIcon::Info),
        CalloutKind::Warning => (cx.theme().warning, AssetIcon::TriangleAlert),
    };
    let body: AnyElement = body.into_any_element();
    div()
        .p_5()
        .rounded_lg()
        .bg(color.opacity(0.1))
        .border_1()
        .border_color(color.opacity(0.25))
        .flex()
        .gap_3()
        .child(Icon::new(icon).text_color(color))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap_2()
                .text_sm()
                .child(div().text_base().font_semibold().child(title.into()))
                .child(body),
        )
}

fn form_field(
    label: impl Into<SharedString>,
    input: &Entity<InputState>,
    hint: impl Into<SharedString>,
    cx: &App,
) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_2()
        .child(div().text_sm().font_medium().child(label.into()))
        .child(Input::new(input))
        .child(
            div()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(hint.into()),
        )
}

/// Hides the main window to the system tray. Unlike minimizing, the window
/// leaves the taskbar and Alt+Tab, so only the tray icon remains.
fn hide_window_to_tray(window: &Window) {
    #[cfg(windows)]
    if let Some(hwnd) = window_hwnd(window) {
        // Hiding also removes the taskbar button and the Alt+Tab entry.
        unsafe { ShowWindowAsync(hwnd, SW_HIDE) };
        return;
    }
    // GPUI exposes no window hiding on other backends; minimizing is the
    // closest state that keeps the process (and its tray icon) running.
    window.minimize_window();
}

/// Brings the main window back from the tray and focuses it.
fn show_window_from_tray(window: &Window) {
    #[cfg(windows)]
    if let Some(hwnd) = window_hwnd(window) {
        // A hidden window cannot be activated. A minimized window is still
        // "visible" here; `activate_window` restores that one itself.
        if unsafe { IsWindowVisible(hwnd) } == 0 {
            unsafe { ShowWindow(hwnd, SW_SHOW) };
        }
    }
    window.activate_window();
}

#[cfg(windows)]
fn window_hwnd(window: &Window) -> Option<windows_sys::Win32::Foundation::HWND> {
    use raw_window_handle::RawWindowHandle;

    match raw_window_handle::HasWindowHandle::window_handle(window)
        .ok()?
        .as_raw()
    {
        RawWindowHandle::Win32(handle) => {
            Some(handle.hwnd.get() as windows_sys::Win32::Foundation::HWND)
        }
        _ => None,
    }
}

async fn await_engine<T>(handle: JoinHandle<Result<T, EngineError>>) -> Result<T, EngineError> {
    handle
        .await
        .map_err(|error| EngineError::Task(error.to_string()))?
}

async fn await_runtime_host<T>(
    handle: JoinHandle<Result<T, RuntimeHostError>>,
) -> Result<T, RuntimeHostError> {
    handle
        .await
        .map_err(|error| RuntimeHostError::Task(error.to_string()))?
}

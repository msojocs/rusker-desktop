//! Settings page state, form validation, unified multi-step apply pipeline, and
//! section views.

use std::{
    collections::{BTreeMap, BTreeSet},
    path::PathBuf,
    time::Duration,
};

use gpui_kit::{
    assets::IconName as AssetIcon,
    base::{Disableable as _, StyledExt as _},
    component::{
        button::{Button, ButtonVariants as _},
        input::{Editor, EditorState, Input, InputEvent, InputState},
        menu::{DropdownMenu as _, PopupMenuItem},
        popover::Popover,
        slider::{Slider, SliderEvent, SliderState},
        switch::Switch,
        ActiveTheme as _, Icon, IconName, Sizable as _,
    },
    div, ease_out_quint,
    prelude::FluentBuilder as _,
    px, rgb, Anchor, Animation, AnimationExt as _, App, AppContext as _, Context, Div, Entity,
    InteractiveElement as _, IntoElement, ParentElement as _, PathPromptOptions, ScrollHandle,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window,
};
use rusker_desktop::{
    runtime_host::{
        same_path, validate_daemon_config, ProxyApplyOutcome, MANAGED_DOCKER_HOST, WSL_DOCKER_HOST,
    },
    settings::{
        apply_client_proxy, docker_client_config_path, AppSettings, DockerProxySettings,
        LanguagePreference, NetworkingMode, PortBinding, ProxyMode, ResolvedProxy, SettingsStore,
        ThemePreference, DEFAULT_DOCKER_SUBNET, RESOURCE_SAVER_MAX_SECS, RESOURCE_SAVER_MIN_SECS,
    },
};

use super::{
    apply_theme, await_runtime_host, brand_color, callout, form_field, CalloutKind,
    PointerCursor as _, RuntimeOperation, RuskerApp,
};
use crate::ui::{button, detail_row, muted};

/// Sections of the settings page, in scroll order (Docker Desktop-style
/// right-hand navigation).
#[derive(Clone, Copy, PartialEq, Eq)]
enum SettingsSection {
    General,
    Updates,
    VmResources,
    ResourceSaver,
    Proxies,
    Network,
    WslIntegration,
    DockerEngine,
    DesktopImport,
}

impl SettingsSection {
    fn visible() -> Vec<Self> {
        let mut sections = vec![
            Self::General,
            Self::Updates,
            Self::VmResources,
            Self::ResourceSaver,
            Self::Proxies,
        ];
        if cfg!(windows) {
            sections.push(Self::Network);
            sections.push(Self::WslIntegration);
            sections.push(Self::DockerEngine);
            sections.push(Self::DesktopImport);
        }
        sections
    }

    fn title(self) -> String {
        match self {
            Self::General => t!("app.settings_section.general").into(),
            Self::Updates => t!("updates.title").into(),
            Self::VmResources => t!("app.settings_section.vm_resources").into(),
            Self::ResourceSaver => t!("app.settings_section.resource_saver").into(),
            Self::Proxies => t!("app.settings_section.proxies").into(),
            Self::Network => t!("app.settings_section.network").into(),
            Self::WslIntegration => t!("app.settings_section.wsl_integration").into(),
            Self::DockerEngine => "Docker Engine".into(),
            Self::DesktopImport => t!("app.settings_section.desktop_import").into(),
        }
    }
}

const WSLCONFIG_DOCS_URL: &str =
    "https://learn.microsoft.com/windows/wsl/wsl-config#configuration-settings-for-wslconfig";
const DAEMON_CONFIG_DOCS_URL: &str =
    "https://docs.docker.com/reference/cli/dockerd/#daemon-configuration-file";
const NETWORKING_DOCS_URL: &str = "https://docs.docker.com/engine/network/";

/// Encapsulates all draft inputs, editor state, navigation scroll, and apply
/// progress owned by the Settings page.
pub(super) struct SettingsUiState {
    /// Edits not yet applied. Proxy addresses and the Resource Saver
    /// threshold live in their input states instead.
    pub(super) draft: AppSettings,
    pub(super) store: Option<SettingsStore>,
    pub(super) warning: Option<String>,
    pub(super) notice: Option<String>,
    /// "Apply" is still running its background pipeline.
    pub(super) applying: bool,
    pub(super) error: Option<String>,
    scroll: ScrollHandle,
    nav_target: Option<usize>,
    http_proxy_input: Entity<InputState>,
    https_proxy_input: Entity<InputState>,
    no_proxy_input: Entity<InputState>,
    container_http_proxy_input: Entity<InputState>,
    container_https_proxy_input: Entity<InputState>,
    container_no_proxy_input: Entity<InputState>,
    /// Network section: IPv4 subnet of the default bridge.
    network_subnet_input: Entity<InputState>,
    /// Docker Engine section: `daemon.json` without `proxies`.
    daemon_editor: Entity<EditorState>,
    /// The text last read from the engine (None: not loaded).
    daemon_loaded: Option<String>,
    daemon_loading: bool,
    daemon_error: Option<String>,
    daemon_task: Option<Task<()>>,
    saver_threshold_input: Entity<InputState>,
    saver_slider: Entity<SliderState>,
}

impl SettingsUiState {
    pub(super) fn new(
        settings: &AppSettings,
        store: Option<SettingsStore>,
        warning: Option<String>,
        window: &mut Window,
        cx: &mut Context<RuskerApp>,
    ) -> (Self, Vec<Subscription>) {
        let http_proxy_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.docker_proxy.http_proxy.clone())
        });
        let https_proxy_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.docker_proxy.https_proxy.clone())
        });
        let no_proxy_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.docker_proxy.no_proxy.clone())
        });
        let container_http_proxy_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.container_proxy.http_proxy.clone())
        });
        let container_https_proxy_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.container_proxy.https_proxy.clone())
        });
        let container_no_proxy_input = cx.new(|cx| {
            InputState::new(window, cx).default_value(settings.container_proxy.no_proxy.clone())
        });
        let network_subnet_input =
            cx.new(|cx| InputState::new(window, cx).default_value(settings.network.subnet.clone()));
        let daemon_editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .line_number(true)
        });
        let threshold = settings.resource_saver.threshold_secs;
        let saver_threshold_input =
            cx.new(|cx| InputState::new(window, cx).default_value(threshold.to_string()));
        let saver_slider = cx.new(|_| {
            SliderState::new()
                .min(RESOURCE_SAVER_MIN_SECS as f32)
                .max(RESOURCE_SAVER_MAX_SECS as f32)
                .step(30.)
                .default_value(threshold as f32)
        });

        let mut subscriptions = Vec::new();
        for input in [
            &http_proxy_input,
            &https_proxy_input,
            &no_proxy_input,
            &container_http_proxy_input,
            &container_https_proxy_input,
            &container_no_proxy_input,
            &network_subnet_input,
        ] {
            subscriptions.push(cx.subscribe_in(input, window, |_, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }));
        }
        subscriptions.push(
            cx.subscribe_in(&daemon_editor, window, |_, _, event, _, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
        );
        subscriptions.push(cx.subscribe_in(
            &saver_threshold_input,
            window,
            |this, input, event, window, cx| {
                if !matches!(event, InputEvent::Change) {
                    return;
                }
                if let Ok(seconds) = input.read(cx).value().trim().parse::<u64>() {
                    if (RESOURCE_SAVER_MIN_SECS..=RESOURCE_SAVER_MAX_SECS).contains(&seconds) {
                        this.settings_ui.saver_slider.update(cx, |slider, cx| {
                            slider.set_value(seconds as f32, window, cx);
                        });
                    }
                }
                cx.notify();
            },
        ));
        subscriptions.push(cx.subscribe_in(
            &saver_slider,
            window,
            |this, _, event: &SliderEvent, window, cx| {
                let SliderEvent::Change(value) = event else {
                    return;
                };
                let seconds = value.start().round() as u64;
                this.settings_ui
                    .saver_threshold_input
                    .update(cx, |input, cx| {
                        input.set_value(seconds.to_string(), window, cx);
                    });
                cx.notify();
            },
        ));

        let state = Self {
            draft: settings.clone(),
            store,
            warning,
            notice: None,
            applying: false,
            error: None,
            scroll: ScrollHandle::new(),
            nav_target: None,
            http_proxy_input,
            https_proxy_input,
            no_proxy_input,
            container_http_proxy_input,
            container_https_proxy_input,
            container_no_proxy_input,
            network_subnet_input,
            daemon_editor,
            daemon_loaded: None,
            daemon_loading: false,
            daemon_error: None,
            daemon_task: None,
            saver_threshold_input,
            saver_slider,
        };
        (state, subscriptions)
    }

    pub(super) fn apply_placeholders(&self, window: &mut Window, cx: &mut Context<RuskerApp>) {
        let subnet = t!("app.placeholder.subnet", subnet = DEFAULT_DOCKER_SUBNET);
        for (input, placeholder) in [
            (&self.http_proxy_input, t!("app.placeholder.http_proxy")),
            (&self.https_proxy_input, t!("app.placeholder.https_proxy")),
            (&self.no_proxy_input, "localhost,127.0.0.1,::1".into()),
            (
                &self.container_http_proxy_input,
                t!("app.placeholder.container_http_proxy"),
            ),
            (
                &self.container_https_proxy_input,
                t!("app.placeholder.https_proxy"),
            ),
            (
                &self.container_no_proxy_input,
                "localhost,127.0.0.1,::1".into(),
            ),
            (&self.network_subnet_input, subnet),
        ] {
            let placeholder = SharedString::from(placeholder.into_owned());
            input.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx)
            });
        }
    }
}

/// Steps required for one "Apply" operation, computed up-front before spawning
/// the single sequential orchestration task.
#[derive(Clone, Debug, PartialEq, Eq)]
struct SettingsApplyPlan {
    integration_changes: Vec<(String, bool)>,
    disk_move: Option<PathBuf>,
    daemon_config: Option<String>,
    apply_engine_config: bool,
}

impl SettingsApplyPlan {
    fn needs_runtime(&self) -> bool {
        !self.integration_changes.is_empty()
            || self.disk_move.is_some()
            || self.apply_engine_config
    }
}

impl RuskerApp {
    /// Reads the managed `daemon.json` into the Docker Engine editor.
    pub(super) fn load_daemon_config(&mut self, cx: &mut Context<Self>) {
        if !self.manages_engine()
            || self.settings_ui.daemon_loading
            || self.desktop_import_running()
        {
            return;
        }
        let Some(host) = self.runtime_host.clone() else {
            return;
        };
        self.settings_ui.daemon_loading = true;
        self.settings_ui.daemon_error = None;
        let handle = host.read_daemon_config();
        let window = self.window_handle;
        self.settings_ui.daemon_task = Some(cx.spawn(async move |this, cx| {
            let result = await_runtime_host(handle).await;
            _ = this.update(cx, |this, cx| {
                this.settings_ui.daemon_loading = false;
                match result {
                    Ok(text) => {
                        let editor = this.settings_ui.daemon_editor.clone();
                        let value = text.clone();
                        _ = cx.update_window(window, |_, window, cx| {
                            editor.update(cx, |state, cx| state.set_value(value, window, cx));
                        });
                        this.settings_ui.daemon_loaded = Some(text);
                    }
                    Err(error) => {
                        this.settings_ui.daemon_loaded = None;
                        this.settings_ui.daemon_error = Some(error.to_string());
                    }
                }
                cx.notify();
            });
        }));
    }

    /// The edited `daemon.json` text when it differs from the loaded file.
    pub(super) fn daemon_pending(&self, cx: &App) -> Option<String> {
        let loaded = self.settings_ui.daemon_loaded.as_ref()?;
        let value = self.settings_ui.daemon_editor.read(cx).value().to_string();
        (value.trim() != loaded.trim()).then_some(value)
    }

    fn set_runtime_integration(
        &mut self,
        distribution: String,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        // Only drafted; takes effect when the settings are applied.
        let integrations = &mut self.settings_ui.draft.wsl.integrations;
        if enabled {
            integrations.insert(distribution, true);
        } else {
            integrations.remove(&distribution);
        }
        self.settings_ui.notice = None;
        self.settings_ui.error = None;
        cx.notify();
    }

    fn proxy_draft(&self, cx: &App) -> DockerProxySettings {
        DockerProxySettings {
            mode: self.settings_ui.draft.docker_proxy.mode,
            http_proxy: self
                .settings_ui
                .http_proxy_input
                .read(cx)
                .value()
                .to_string(),
            https_proxy: self
                .settings_ui
                .https_proxy_input
                .read(cx)
                .value()
                .to_string(),
            no_proxy: self.settings_ui.no_proxy_input.read(cx).value().to_string(),
        }
    }

    fn container_proxy_draft(&self, cx: &App) -> DockerProxySettings {
        DockerProxySettings {
            mode: self.settings_ui.draft.container_proxy.mode,
            http_proxy: self
                .settings_ui
                .container_http_proxy_input
                .read(cx)
                .value()
                .to_string(),
            https_proxy: self
                .settings_ui
                .container_https_proxy_input
                .read(cx)
                .value()
                .to_string(),
            no_proxy: self
                .settings_ui
                .container_no_proxy_input
                .read(cx)
                .value()
                .to_string(),
        }
    }

    /// The settings as currently edited, normalized but not validated.
    fn collect_settings(&self, cx: &App) -> Result<AppSettings, String> {
        let threshold = self
            .settings_ui
            .saver_threshold_input
            .read(cx)
            .value()
            .trim()
            .parse::<u64>()
            .map_err(|_| t!("app.error.threshold_integer").to_string())?;
        let mut candidate = self.settings_ui.draft.clone();
        candidate.docker_proxy = self.proxy_draft(cx);
        candidate.container_proxy = self.container_proxy_draft(cx);
        candidate.resource_saver.threshold_secs = threshold;
        candidate.network.subnet = self
            .settings_ui
            .network_subnet_input
            .read(cx)
            .value()
            .to_string();
        Ok(candidate.normalized())
    }

    fn settings_dirty(&self, cx: &App) -> bool {
        self.daemon_pending(cx).is_some()
            || self
                .collect_settings(cx)
                .map_or(true, |candidate| candidate != self.settings)
    }

    /// Target of a disk move the candidate settings ask for, if any.
    fn pending_disk_move(&self, candidate: &AppSettings) -> Option<PathBuf> {
        if !self.manages_engine()
            || !self.runtime_snapshot.installed
            || candidate.vm == self.settings.vm
        {
            return None;
        }
        let target = disk_location_setting(candidate)?;
        match &self.runtime_snapshot.disk_location {
            Some(current) if same_path(current, &target) => None,
            _ => Some(target),
        }
    }

    fn disk_location_display(&self) -> String {
        if let Some(location) = disk_location_setting(&self.settings_ui.draft) {
            return location.display().to_string();
        }
        if let Some(location) = &self.runtime_snapshot.disk_location {
            return location.display().to_string();
        }
        self.runtime_host
            .as_ref()
            .map(|host| host.default_disk_location().display().to_string())
            .unwrap_or_else(|| t!("app.not_available").into())
    }

    fn browse_disk_location(&mut self, cx: &mut Context<Self>) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some(t!("app.select").into()),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = paths.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            _ = this.update(cx, |this, cx| {
                this.settings_ui.draft.vm.disk_image_location = path.display().to_string();
                this.settings_ui.notice = None;
                this.settings_ui.error = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn discard_settings(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let saved = self.settings.clone();
        self.settings_ui.draft = saved.clone();
        for (input, value) in [
            (
                &self.settings_ui.http_proxy_input,
                saved.docker_proxy.http_proxy.clone(),
            ),
            (
                &self.settings_ui.https_proxy_input,
                saved.docker_proxy.https_proxy.clone(),
            ),
            (
                &self.settings_ui.no_proxy_input,
                saved.docker_proxy.no_proxy.clone(),
            ),
            (
                &self.settings_ui.container_http_proxy_input,
                saved.container_proxy.http_proxy.clone(),
            ),
            (
                &self.settings_ui.container_https_proxy_input,
                saved.container_proxy.https_proxy.clone(),
            ),
            (
                &self.settings_ui.container_no_proxy_input,
                saved.container_proxy.no_proxy.clone(),
            ),
            (
                &self.settings_ui.saver_threshold_input,
                saved.resource_saver.threshold_secs.to_string(),
            ),
            (
                &self.settings_ui.network_subnet_input,
                saved.network.subnet.clone(),
            ),
        ] {
            input.update(cx, |input, cx| input.set_value(value, window, cx));
        }
        self.settings_ui.saver_slider.update(cx, |slider, cx| {
            slider.set_value(saved.resource_saver.threshold_secs as f32, window, cx);
        });
        if let Some(loaded) = self.settings_ui.daemon_loaded.clone() {
            self.settings_ui
                .daemon_editor
                .update(cx, |state, cx| state.set_value(loaded, window, cx));
        }
        apply_theme(saved.theme, cx);
        self.apply_language(saved.language, window, cx);
        self.settings_ui.error = None;
        self.settings_ui.notice = None;
        cx.notify();
    }

    /// "Apply": validates the draft, then runs WSL integration changes, virtual
    /// disk move, settings persistence and Engine config update as one
    /// sequential async flow so steps cannot race or pass stale state.
    fn apply_settings(&mut self, cx: &mut Context<Self>) {
        if self.desktop_import_running() {
            self.settings_ui.error = Some(t!("app.error.settings_importing").into());
            cx.notify();
            return;
        }
        if self.settings_ui.applying {
            return;
        }
        let daemon_config = self.daemon_pending(cx);
        let candidate = match self
            .collect_settings(cx)
            .and_then(|candidate| candidate.validate().map(|()| candidate))
            .and_then(|candidate| match daemon_config.as_deref() {
                Some(text) => validate_daemon_config(text).map(|()| candidate),
                None => Ok(candidate),
            }) {
            Ok(candidate) => candidate,
            Err(error) => {
                self.settings_ui.error = Some(error);
                self.settings_ui.notice = None;
                cx.notify();
                return;
            }
        };
        let Some(store) = self.settings_ui.store.clone() else {
            self.settings_ui.error = Some(t!("app.error.config_dir_settings").into());
            cx.notify();
            return;
        };

        let plan = SettingsApplyPlan {
            integration_changes: integration_changes(
                &self.settings.wsl.integrations,
                &candidate.wsl.integrations,
            ),
            disk_move: self.pending_disk_move(&candidate),
            daemon_config,
            apply_engine_config: self.manages_engine(),
        };

        let container_proxy_changed = candidate.container_proxy != self.settings.container_proxy
            || follows_other_proxy(candidate.container_proxy.mode);

        if !plan.needs_runtime() {
            self.settings_ui.applying = true;
            self.settings_ui.error = None;
            cx.notify();
            let to_save = candidate.clone();
            self._runtime_task = Some(cx.spawn(async move |this, cx| {
                let save_outcome = cx
                    .background_executor()
                    .spawn(async move {
                        store.save(&to_save).map_err(|e| e.to_string())?;
                        let proxy_err = if container_proxy_changed {
                            sync_container_proxy(&to_save).err()
                        } else {
                            None
                        };
                        Ok::<_, String>(proxy_err)
                    })
                    .await;
                _ = this.update(cx, |this, cx| {
                    this.settings_ui.applying = false;
                    match save_outcome {
                        Ok(proxy_err) => {
                            this.apply_saved_settings_in_memory(candidate, None, proxy_err);
                            this.settings_ui.notice =
                                Some(t!("app.notice.settings_saved_external").into());
                        }
                        Err(error) => {
                            this.settings_ui.error = Some(error);
                            this.settings_ui.notice = None;
                        }
                    }
                    cx.notify();
                });
            }));
            return;
        }

        let Some(host) = self.runtime_host.clone() else {
            self.settings_ui.error = Some(t!("app.error.runtime_unavailable_settings").into());
            cx.notify();
            return;
        };
        if self.runtime_busy.is_some() {
            self.settings_ui.error = Some(t!("app.error.runtime_busy").into());
            cx.notify();
            return;
        }

        self.settings_ui.applying = true;
        self.runtime_error = None;
        self.settings_ui.error = None;
        cx.notify();

        self._runtime_task = Some(cx.spawn(async move |this, cx| {
            let mut candidate = candidate;
            let mut applied_integrations = None;
            let mut warning = None;
            let mut disk_restarted_ready = false;

            if !plan.integration_changes.is_empty() {
                let busy: String = t!("app.busy.applying_wsl").into();
                if this
                    .update(cx, |this, cx| {
                        this.runtime_busy = Some(busy.clone());
                        this.settings_ui.notice = Some(busy);
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
                let handle = host.apply_integrations(
                    plan.integration_changes,
                    candidate.wsl.integrations.clone(),
                );
                match await_runtime_host(handle).await {
                    Ok((snapshot, effective, failures)) => {
                        candidate.wsl.integrations = effective.clone();
                        applied_integrations = Some(effective);
                        warning = (!failures.is_empty()).then(|| {
                            t!(
                                "app.warning.wsl_partial",
                                errors = failures.join(t!("app.list_separator").as_ref())
                            )
                            .into()
                        });
                        if this
                            .update(cx, |this, cx| {
                                this.runtime_snapshot = snapshot;
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        _ = this.update(cx, |this, cx| {
                            this.runtime_busy = None;
                            this.settings_ui.applying = false;
                            this.settings_ui.notice = None;
                            this.settings_ui.error =
                                Some(t!("app.error.apply_wsl_failed", error = error).into());
                            cx.notify();
                        });
                        return;
                    }
                }
            }

            if let Some(target) = plan.disk_move {
                if this
                    .update(cx, |this, cx| {
                        this.runtime_busy = Some(t!("app.busy.moving_disk").into());
                        this.settings_ui.notice = Some(t!("app.notice.moving_disk").into());
                        this.connected = false;
                        cx.notify();
                    })
                    .is_err()
                {
                    return;
                }
                // Pass the newly effective integrations rather than the pre-apply snapshot.
                let handle = host.move_disk(target, candidate.wsl.integrations.clone());
                match await_runtime_host(handle).await {
                    Ok(snapshot) => {
                        disk_restarted_ready = snapshot.engine_ready;
                        if this
                            .update(cx, |this, cx| {
                                this.runtime_snapshot = snapshot;
                                cx.notify();
                            })
                            .is_err()
                        {
                            return;
                        }
                    }
                    Err(error) => {
                        let partial_to_save = this
                            .update(cx, |this, cx| {
                                let saved = applied_integrations.take().map(|effective| {
                                    this.settings.wsl.integrations = effective.clone();
                                    this.settings_ui.draft.wsl.integrations = effective;
                                    if let Some(warning) = warning.take() {
                                        this.settings_ui.warning = Some(warning);
                                    }
                                    this.settings.clone()
                                });
                                this.runtime_busy = None;
                                this.settings_ui.applying = false;
                                this.settings_ui.notice = None;
                                this.settings_ui.error =
                                    Some(t!("app.error.move_disk_failed", error = error).into());
                                cx.notify();
                                saved
                            })
                            .ok()
                            .flatten();
                        if let Some(partial) = partial_to_save {
                            let _ = cx
                                .background_executor()
                                .spawn(async move { store.save(&partial) })
                                .await;
                        }
                        return;
                    }
                }
            }

            // Persist settings and sync container proxy off the UI thread.
            let to_save = candidate.clone();
            let save_outcome = cx
                .background_executor()
                .spawn(async move {
                    store.save(&to_save).map_err(|e| e.to_string())?;
                    let proxy_err = if container_proxy_changed {
                        sync_container_proxy(&to_save).err()
                    } else {
                        None
                    };
                    Ok::<_, String>(proxy_err)
                })
                .await;

            let saved = this
                .update(cx, |this, cx| match save_outcome {
                    Ok(proxy_err) => {
                        this.apply_saved_settings_in_memory(
                            candidate.clone(),
                            warning.take(),
                            proxy_err,
                        );
                        if !plan.apply_engine_config {
                            this.runtime_busy = None;
                            this.settings_ui.applying = false;
                            this.settings_ui.notice =
                                Some(t!("app.notice.settings_saved_external").into());
                            if disk_restarted_ready {
                                this.refresh(cx);
                            }
                            cx.notify();
                            return false;
                        }
                        this.runtime_busy = Some(t!("app.busy.applying_engine").into());
                        this.settings_ui.notice =
                            Some(t!("app.notice.settings_saved_applying").into());
                        cx.notify();
                        true
                    }
                    Err(error) => {
                        this.runtime_busy = None;
                        this.settings_ui.applying = false;
                        this.settings_ui.error = Some(error);
                        this.settings_ui.notice = None;
                        if disk_restarted_ready {
                            this.refresh(cx);
                        }
                        cx.notify();
                        false
                    }
                })
                .unwrap_or(false);
            if !saved {
                return;
            }

            let with_daemon = plan.daemon_config.is_some();
            let handle = host.apply_engine_config(
                candidate.docker_proxy.clone(),
                candidate.network.clone(),
                plan.daemon_config,
                candidate.wsl.integrations.clone(),
            );
            let result = await_runtime_host(handle).await;
            _ = this.update(cx, |this, cx| {
                this.runtime_busy = None;
                this.settings_ui.applying = false;
                match result {
                    Ok((outcome, snapshot)) => {
                        let ready = snapshot.engine_ready;
                        this.runtime_snapshot = snapshot;
                        this.settings_ui.notice = Some(
                            match outcome {
                                ProxyApplyOutcome::Restarted => {
                                    t!("app.notice.applied_restarted")
                                }
                                ProxyApplyOutcome::Unchanged => t!("app.notice.applied_unchanged"),
                                ProxyApplyOutcome::Deferred => t!("app.notice.applied_deferred"),
                            }
                            .into(),
                        );
                        if (outcome == ProxyApplyOutcome::Restarted || disk_restarted_ready)
                            && ready
                        {
                            this.refresh(cx);
                        }
                        if with_daemon {
                            // Show the file as written (formatting, key order).
                            this.load_daemon_config(cx);
                        }
                    }
                    Err(error) => {
                        this.settings_ui.notice = None;
                        this.settings_ui.error =
                            Some(t!("app.error.apply_engine_failed", error = error).into());
                        if disk_restarted_ready {
                            this.refresh(cx);
                        }
                    }
                }
                cx.notify();
            });
        }));
    }

    /// Updates in-memory state and live runtime parameters after settings have
    /// been saved on a background thread.
    fn apply_saved_settings_in_memory(
        &mut self,
        candidate: AppSettings,
        warning: Option<String>,
        proxy_sync_error: Option<String>,
    ) {
        if let Some(host) = &self.runtime_host {
            host.set_resource_saver(&candidate.resource_saver);
            host.set_host_networking(candidate.network.host_networking);
            host.set_data_location(disk_location_setting(&candidate));
        }
        self.settings = candidate.clone();
        self.settings_ui.draft = candidate;
        self.settings_ui.warning = warning;
        self.settings_ui.error =
            proxy_sync_error.map(|error| t!("app.error.saved_but", error = error).into());
        self.settings_ui.notice = Some(t!("app.notice.settings_saved").into());
    }

    fn export_proxy_settings(&mut self, cx: &mut Context<Self>) {
        let proxy = self.proxy_draft(cx);
        if let Err(error) = proxy.validate() {
            self.settings_ui.error = Some(error);
            self.settings_ui.notice = None;
            cx.notify();
            return;
        }
        let Some(store) = self.settings_ui.store.clone() else {
            self.settings_ui.error = Some(t!("app.error.config_dir_proxy").into());
            cx.notify();
            return;
        };

        cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move { store.export_proxy(&proxy) })
                .await;
            _ = this.update(cx, |this, cx| {
                match result {
                    Ok(path) => {
                        this.settings_ui.error = None;
                        this.settings_ui.notice = Some(
                            t!(
                                "app.notice.proxy_exported",
                                path = path.display().to_string()
                            )
                            .into(),
                        );
                    }
                    Err(error) => {
                        this.settings_ui.error = Some(error.to_string());
                        this.settings_ui.notice = None;
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn language_button(&self, preference: LanguagePreference, cx: &mut Context<Self>) -> Button {
        let selected = self.settings_ui.draft.language == preference;
        let button = button(SharedString::from(format!("language-{preference:?}")))
            .label(preference.label())
            .pointer(true)
            .on_click(cx.listener(move |this, _, window, cx| {
                this.settings_ui.draft.language = preference;
                this.settings_ui.notice = None;
                this.apply_language(preference, window, cx);
                cx.notify();
            }));
        if selected {
            button.primary()
        } else {
            button.outline()
        }
    }

    fn theme_button(&self, preference: ThemePreference, cx: &mut Context<Self>) -> Button {
        let selected = self.settings_ui.draft.theme == preference;
        let button = button(preference.label())
            .label(preference.label())
            .pointer(true)
            .on_click(cx.listener(move |this, _, _, cx| {
                this.settings_ui.draft.theme = preference;
                this.settings_ui.notice = None;
                apply_theme(preference, cx);
                cx.notify();
            }));
        if selected {
            button.primary()
        } else {
            button.outline()
        }
    }

    /// Engine runtime controls shown at the top of "VM 资源": state of the
    /// dedicated distribution plus install / start / stop.
    fn render_engine_runtime(&self, cx: &mut Context<Self>) -> Div {
        let snapshot = &self.runtime_snapshot;
        let status = if !snapshot.installed {
            t!("app.runtime.not_installed")
        } else if snapshot.engine_ready {
            t!("app.status.engine_running")
        } else if self.resource_saver_active() {
            t!("app.runtime.saver_active_status")
        } else if snapshot.running {
            t!("app.runtime.distro_running")
        } else {
            t!("app.runtime.stopped")
        };
        let busy = self.runtime_busy.is_some() || self.desktop_import_running();
        let gpu_detail = if snapshot.gpu.detail.is_empty() {
            t!("app.runtime.detecting_gpu")
        } else {
            snapshot.gpu.detail.as_str().into()
        };
        let warning = snapshot.warnings.join("\n");

        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(settings_label(t!("app.runtime.wsl_environment"), cx))
            .child(detail_row(t!("app.runtime.distro"), "rusker (WSL2)", cx))
            .child(detail_row(t!("app.runtime.state"), status, cx))
            .child(detail_row(
                t!("app.runtime.windows_endpoint"),
                MANAGED_DOCKER_HOST,
                cx,
            ))
            .child(detail_row(
                t!("app.runtime.wsl_endpoint"),
                WSL_DOCKER_HOST,
                cx,
            ))
            .child(detail_row("NVIDIA GPU", gpu_detail, cx))
            .when_some(self.runtime_busy.clone(), |this, label| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(self.loading_ring(px(16.), None))
                        .child(muted(label, cx)),
                )
            })
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .gap_3()
                    .child(
                        button("install-runtime")
                            .primary()
                            .icon(IconName::HardDrive)
                            .label(if snapshot.installed {
                                t!("app.runtime.repair")
                            } else {
                                t!("app.runtime.install")
                            })
                            .disabled(busy)
                            .pointer(!busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_runtime_operation(RuntimeOperation::Install, cx);
                            })),
                    )
                    .child(
                        button("start-runtime")
                            .outline()
                            .icon(IconName::Play)
                            .label(t!("app.start"))
                            .disabled(busy || !snapshot.installed || snapshot.engine_ready)
                            .pointer(!(busy || !snapshot.installed || snapshot.engine_ready))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_runtime_operation(RuntimeOperation::Start, cx);
                            })),
                    )
                    .child(
                        button("stop-runtime")
                            .outline()
                            .icon(IconName::Square)
                            .label(t!("app.stop"))
                            .disabled(busy || !snapshot.running)
                            .pointer(!(busy || !snapshot.running))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.run_runtime_operation(RuntimeOperation::Stop, cx);
                            })),
                    )
                    .child(
                        button("refresh-runtime")
                            .ghost()
                            .icon(IconName::RefreshCw)
                            .label(t!("app.refresh_status"))
                            .disabled(busy)
                            .pointer(!busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.refresh_runtime_host(cx);
                            })),
                    ),
            )
            .when(!warning.is_empty(), |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child(warning),
                )
            })
            .when_some(self.runtime_error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .when_some(self.runtime_notice.clone(), |this, notice| {
                this.child(div().text_sm().text_color(cx.theme().success).child(notice))
            })
            .child(muted(t!("app.runtime.engine_hint"), cx))
    }

    /// Docker Desktop's "Docker engine" page: edit `daemon.json` directly.
    fn render_docker_engine_settings(&self, cx: &mut Context<Self>) -> Div {
        let managed = self.manages_engine();
        let loaded = self.settings_ui.daemon_loaded.is_some();
        let busy = self.runtime_busy.is_some() || self.desktop_import_running();
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .text_sm()
                    .text_color(cx.theme().muted_foreground)
                    .child(t!("app.daemon.intro_prefix"))
                    .child(
                        div()
                            .id("open-daemon-docs")
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_color(cx.theme().link)
                            .underline()
                            .cursor_pointer()
                            .child(t!("app.daemon.config_file_link"))
                            .child(Icon::new(AssetIcon::ExternalLink).xsmall())
                            .on_click(|_, _, cx| cx.open_url(DAEMON_CONFIG_DOCS_URL)),
                    )
                    .child(t!("app.daemon.intro_suffix")),
            )
            .child(callout(
                CalloutKind::Warning,
                t!("app.daemon.advanced_title"),
                muted(t!("app.daemon.advanced_body"), cx),
                cx,
            ))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(
                        div()
                            .flex_1()
                            .child(settings_label(t!("app.daemon.file_label"), cx)),
                    )
                    .child(
                        button("reload-daemon-config")
                            .ghost()
                            .small()
                            .icon(IconName::Redo)
                            .label(if self.settings_ui.daemon_loading {
                                t!("app.daemon.reading")
                            } else {
                                t!("app.daemon.reload")
                            })
                            .disabled(!managed || self.settings_ui.daemon_loading || busy)
                            .pointer(!(!managed || self.settings_ui.daemon_loading || busy))
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.load_daemon_config(cx);
                                cx.notify();
                            })),
                    ),
            )
            .when(!managed, |this| {
                this.child(muted(t!("app.daemon.unmanaged_hint"), cx))
            })
            .when_some(self.settings_ui.daemon_error.clone(), |this, error| {
                this.child(div().text_sm().text_color(cx.theme().danger).child(error))
            })
            .when(managed, |this| {
                this.child(
                    Editor::new(&self.settings_ui.daemon_editor)
                        .h(px(320.))
                        .disabled(!loaded || busy),
                )
                .child(div().my_2().h(px(1.)).bg(cx.theme().border))
                .child(self.render_docker_context_setting(cx))
            })
    }

    fn render_wsl_integration(&self, cx: &mut Context<Self>) -> Div {
        let snapshot = &self.runtime_snapshot;
        let busy = self.runtime_busy.is_some() || self.desktop_import_running();
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(muted(t!("app.wsl.integration_hint"), cx))
            .when(snapshot.distributions.is_empty(), |this| {
                this.child(muted(t!("app.wsl.no_distros"), cx))
            })
            .children(snapshot.distributions.iter().map(|distribution| {
                let name = distribution.name.clone();
                let saved = self
                    .settings
                    .wsl
                    .integrations
                    .contains_key(&distribution.name);
                let drafted = self
                    .settings_ui
                    .draft
                    .wsl
                    .integrations
                    .contains_key(&distribution.name);
                let switch_disabled = busy
                    || self.settings_ui.store.is_none()
                    || (!drafted && !saved && !snapshot.engine_ready);
                let title = if distribution.is_default {
                    t!("app.wsl.default_distro", name = distribution.name).to_string()
                } else {
                    distribution.name.clone()
                };
                div()
                    .py_2()
                    .flex()
                    .items_center()
                    .gap_3()
                    .child(div().flex_1().font_medium().child(title))
                    .child(
                        div()
                            .text_sm()
                            .text_color(cx.theme().muted_foreground)
                            .child(distribution.state.clone()),
                    )
                    .child(
                        Switch::new(SharedString::from(format!(
                            "wsl-integration-{}",
                            distribution.name
                        )))
                        .checked(drafted)
                        .disabled(switch_disabled)
                        .pointer(!switch_disabled)
                        .on_change(cx.listener(
                            move |this, enabled, _, cx| {
                                this.set_runtime_integration(name.clone(), *enabled, cx);
                            },
                        )),
                    )
            }))
            .child(muted(t!("app.wsl.apply_hint"), cx))
    }

    pub(super) fn render_settings(&self, cx: &mut Context<Self>) -> Div {
        let sections = SettingsSection::visible();
        let active = self.active_settings_section(&sections);
        let content = sections
            .iter()
            .enumerate()
            .map(|(index, section)| {
                let body = match section {
                    SettingsSection::General => self.render_general_settings(cx),
                    SettingsSection::Updates => self.render_update_settings(cx),
                    SettingsSection::VmResources => self.render_vm_settings(cx),
                    SettingsSection::ResourceSaver => self.render_resource_saver_settings(cx),
                    SettingsSection::Proxies => self.render_proxy_settings(cx),
                    SettingsSection::Network => self.render_network_settings(cx),
                    SettingsSection::WslIntegration => self.render_wsl_integration(cx),
                    SettingsSection::DockerEngine => self.render_docker_engine_settings(cx),
                    SettingsSection::DesktopImport => self.render_desktop_import(cx),
                };
                div()
                    .py_6()
                    .when(index + 1 < sections.len(), |this| {
                        this.border_b_1().border_color(cx.theme().border)
                    })
                    .flex()
                    .flex_col()
                    .gap_5()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(div().text_2xl().font_semibold().child(section.title()))
                            .when(*section == SettingsSection::DesktopImport, |this| {
                                let help_open = self.desktop_import.help_open;
                                let weak = cx.weak_entity();
                                this.child(
                                    Popover::new("desktop-import-help-popover")
                                        .open(help_open)
                                        .on_open_change(move |open, _, cx| {
                                            _ = weak.update(cx, |this, cx| {
                                                this.desktop_import.help_open = *open;
                                                cx.notify();
                                            });
                                        })
                                        .trigger(
                                            button("desktop-import-help")
                                                .ghost()
                                                .small()
                                                .icon(AssetIcon::CircleQuestionMark)
                                                .tooltip(if help_open {
                                                    t!("desktop_import.help.hide")
                                                } else {
                                                    t!("desktop_import.help.show")
                                                })
                                                .accessibility_label(if help_open {
                                                    t!("desktop_import.help.hide").into_owned()
                                                } else {
                                                    t!("desktop_import.help.show").into_owned()
                                                }),
                                        )
                                        .when(help_open, |this| {
                                            this.child(self.render_desktop_import_help(cx))
                                        }),
                                )
                            }),
                    )
                    .child(body)
            })
            .collect::<Vec<_>>();

        div()
            .flex_1()
            .min_h_0()
            .flex()
            .flex_col()
            .when_some(self.settings_ui.warning.clone(), |this, warning| {
                this.child(div().px_8().pt_6().child(callout(
                    CalloutKind::Warning,
                    t!("app.settings_warning"),
                    div().child(warning),
                    cx,
                )))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .relative()
                    .flex()
                    .child(
                        div()
                            .id("settings-scroll")
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_y_scroll()
                            .track_scroll(&self.settings_ui.scroll)
                            .px_8()
                            .pb_10()
                            .children(content),
                    )
                    .child(
                        div()
                            .w(px(200.))
                            .flex_shrink_0()
                            .my_6()
                            .border_l_1()
                            .border_color(cx.theme().border)
                            .flex()
                            .flex_col()
                            .children(sections.iter().enumerate().map(|(index, section)| {
                                self.settings_nav_item(index, *section, index == active, cx)
                            })),
                    )
                    .when(self.settings_ui.applying, |this| {
                        this.child(self.render_settings_applying(cx))
                    }),
            )
            .child(self.render_settings_footer(cx))
    }

    /// Docker Desktop-style "Applying settings" veil over the settings
    /// content; it also swallows clicks so nothing is edited mid-apply.
    fn render_settings_applying(&self, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .id("settings-applying")
            .absolute()
            .inset_0()
            .occlude()
            .bg(cx.theme().background.opacity(0.85))
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_3()
            .child(self.loading_ring(px(40.), Some(brand_color(cx))))
            .child(
                div()
                    .text_base()
                    .font_semibold()
                    .text_color(cx.theme().foreground)
                    .child(t!("app.applying_settings")),
            )
            .when_some(self.settings_ui.notice.clone(), |this, notice| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().muted_foreground)
                        .child(notice),
                )
            })
            .with_animation(
                "settings-applying-enter",
                Animation::new(Duration::from_millis(200)).with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta),
            )
    }

    /// The section whose heading is at the top of the scroll view, or the
    /// one last clicked when the view cannot scroll that far.
    fn active_settings_section(&self, sections: &[SettingsSection]) -> usize {
        let top = self
            .settings_ui
            .scroll
            .top_item()
            .min(sections.len().saturating_sub(1));
        let at_bottom = self.settings_ui.scroll.offset().y
            <= -self.settings_ui.scroll.max_offset().y
            && self.settings_ui.scroll.max_offset().y > px(0.);
        match self.settings_ui.nav_target {
            Some(target) if at_bottom && target > top => target,
            _ => top,
        }
    }

    fn settings_nav_item(
        &self,
        index: usize,
        section: SettingsSection,
        selected: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let accent = if cx.theme().mode.is_dark() {
            rgb(0x60A5FA).into()
        } else {
            brand_color(cx)
        };
        div()
            .id(("settings-nav", index))
            .ml(px(-1.))
            .pl_5()
            .py_2()
            .border_l_2()
            .border_color(if selected {
                accent
            } else {
                gpui_kit::transparent_black()
            })
            .text_sm()
            .cursor_pointer()
            .when(selected, |this| this.font_semibold().text_color(accent))
            .when(!selected, |this| {
                this.text_color(cx.theme().muted_foreground)
                    .hover(|style| style.text_color(cx.theme().foreground))
            })
            .child(section.title())
            .on_click(cx.listener(move |this, _, _, cx| {
                this.settings_ui.nav_target = Some(index);
                this.settings_ui.scroll.scroll_to_top_of_item(index);
                cx.notify();
            }))
    }

    fn render_settings_footer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let dirty = self.settings_dirty(cx);
        let applying = self.settings_ui.applying;
        let (message, color) = if let Some(error) = self.settings_ui.error.clone() {
            (error, cx.theme().danger)
        } else if applying {
            (
                self.settings_ui
                    .notice
                    .clone()
                    .unwrap_or_else(|| t!("app.applying_settings_progress").into()),
                cx.theme().muted_foreground,
            )
        } else if dirty {
            (t!("app.unsaved_changes").to_string(), cx.theme().warning)
        } else if let Some(notice) = self.settings_ui.notice.clone() {
            (notice, cx.theme().success)
        } else {
            (
                t!("app.no_unsaved_changes").to_string(),
                cx.theme().muted_foreground,
            )
        };
        let manages_engine = self.manages_engine();
        let apply_blocked = self.settings_ui.store.is_none()
            || self.desktop_import_running()
            || (manages_engine && self.runtime_busy.is_some());
        div()
            .flex_shrink_0()
            .px_8()
            .py_3()
            .border_t_1()
            .border_color(cx.theme().border)
            .flex()
            .items_center()
            .gap_3()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .text_sm()
                    .text_color(color)
                    .child(message),
            )
            .child(
                button("discard-settings")
                    .outline()
                    .label(t!("app.discard_changes"))
                    .disabled(!dirty || applying)
                    .pointer(dirty && !applying)
                    .on_click(cx.listener(|this, _, window, cx| {
                        this.discard_settings(window, cx);
                    })),
            )
            .child(
                button("apply-settings")
                    .primary()
                    .label(t!("app.apply"))
                    .disabled(applying || !dirty || apply_blocked)
                    .pointer(!applying && dirty && !apply_blocked)
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.apply_settings(cx);
                    })),
            )
    }

    fn render_general_settings(&self, cx: &mut Context<Self>) -> Div {
        let config_path = self
            .settings_ui
            .store
            .as_ref()
            .map(|store| store.config_path().display().to_string())
            .unwrap_or_else(|| t!("app.not_available").into());
        div()
            .flex()
            .flex_col()
            .gap_3()
            .child(settings_label(t!("app.general.appearance"), cx))
            .child(
                div()
                    .flex()
                    .gap_2()
                    .child(self.theme_button(ThemePreference::System, cx))
                    .child(self.theme_button(ThemePreference::Light, cx))
                    .child(self.theme_button(ThemePreference::Dark, cx)),
            )
            .child(settings_label(t!("app.settings.language"), cx))
            .child(div().flex().gap_2().children(
                LanguagePreference::ALL.map(|preference| self.language_button(preference, cx)),
            ))
            .child(muted(t!("app.general.theme_hint"), cx))
            .child(muted(t!("app.general.config_path", path = config_path), cx))
    }

    fn render_vm_settings(&self, cx: &mut Context<Self>) -> Div {
        if !self.manages_engine() {
            return div().child(callout(
                CalloutKind::Info,
                t!("app.vm.external_title"),
                muted(t!("app.vm.external_body"), cx),
                cx,
            ));
        }
        let location = self.disk_location_display();
        let move_pending = self.pending_disk_move(&self.settings_ui.draft).is_some();
        let busy = self.runtime_busy.is_some() || self.desktop_import_running();
        div()
            .flex()
            .flex_col()
            .gap_6()
            .child(callout(
                CalloutKind::Info,
                t!("app.vm.wsl_backend_title"),
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(t!("app.vm.wsl_backend_body"))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .items_center()
                            .gap_1()
                            .child(t!("app.vm.wslconfig_prefix"))
                            .child(
                                div()
                                    .id("open-wslconfig-docs")
                                    .flex()
                                    .items_center()
                                    .gap_1()
                                    .font_family(cx.theme().mono_font_family.clone())
                                    .text_color(cx.theme().link)
                                    .underline()
                                    .cursor_pointer()
                                    .child(t!("app.vm.wslconfig_file"))
                                    .child(Icon::new(AssetIcon::ExternalLink).xsmall())
                                    .on_click(|_, _, cx| cx.open_url(WSLCONFIG_DOCS_URL)),
                            )
                            .child(t!("app.vm.wslconfig_suffix")),
                    ),
                cx,
            ))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(settings_label(t!("app.vm.disk_location"), cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_3()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .h(px(36.))
                                    .px_3()
                                    .rounded_md()
                                    .border_1()
                                    .border_color(cx.theme().border)
                                    .bg(cx.theme().muted)
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        Icon::new(AssetIcon::Folder)
                                            .small()
                                            .text_color(cx.theme().muted_foreground),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .text_ellipsis()
                                            .font_family(cx.theme().mono_font_family.clone())
                                            .text_sm()
                                            .child(location),
                                    ),
                            )
                            .child(
                                button("browse-disk-location")
                                    .outline()
                                    .label(t!("app.browse"))
                                    .disabled(busy)
                                    .pointer(!busy)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.browse_disk_location(cx);
                                    })),
                            ),
                    )
                    .child(muted(
                        if self.runtime_snapshot.installed {
                            t!("app.vm.disk_hint_installed")
                        } else {
                            t!("app.vm.disk_hint_new")
                        },
                        cx,
                    ))
                    .when(move_pending, |this| {
                        this.child(
                            div()
                                .text_sm()
                                .text_color(cx.theme().warning)
                                .child(t!("app.vm.disk_move_warning")),
                        )
                    }),
            )
            .child(self.render_engine_runtime(cx))
    }

    fn render_resource_saver_settings(&self, cx: &mut Context<Self>) -> Div {
        let enabled = self.settings_ui.draft.resource_saver.enabled;
        let managed = self.manages_engine();
        let threshold_labels = [
            t!("app.saver.threshold_seconds"),
            t!("app.saver.threshold_minutes", minutes = 10),
            t!("app.saver.threshold_minutes", minutes = 20),
            t!("app.saver.threshold_minutes", minutes = 30),
            t!("app.saver.threshold_minutes", minutes = 40),
            t!("app.saver.threshold_minutes", minutes = 50),
            t!("app.saver.threshold_minutes", minutes = 60),
        ];
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .child(settings_label(t!("app.saver.enable"), cx)),
                    )
                    .child(
                        Switch::new("resource-saver-enabled")
                            .checked(enabled)
                            .disabled(!managed)
                            .pointer(managed)
                            .on_change(cx.listener(|this, enabled, _, cx| {
                                this.settings_ui.draft.resource_saver.enabled = *enabled;
                                this.settings_ui.notice = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(muted(
                if managed {
                    t!("app.saver.hint_managed")
                } else {
                    t!("app.saver.hint_unmanaged")
                },
                cx,
            ))
            .when(self.resource_saver_active(), |this| {
                this.child(callout(
                    CalloutKind::Info,
                    t!("app.saver.active_title"),
                    muted(t!("app.saver.active_body"), cx),
                    cx,
                ))
            })
            .child(
                div()
                    .ml_6()
                    .pl_6()
                    .border_l_2()
                    .border_color(cx.theme().border)
                    .flex()
                    .flex_col()
                    .gap_3()
                    .when(!enabled || !managed, |this| this.opacity(0.5))
                    .child(settings_label(t!("app.saver.threshold"), cx))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_5()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap_2()
                                    .child(
                                        div().w(px(96.)).child(
                                            Input::new(&self.settings_ui.saver_threshold_input)
                                                .disabled(!enabled || !managed),
                                        ),
                                    )
                                    .child(muted(t!("app.saver.seconds_unit"), cx)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .min_w(px(240.))
                                    .flex()
                                    .flex_col()
                                    .gap_2()
                                    .child(
                                        Slider::new(&self.settings_ui.saver_slider)
                                            .disabled(!enabled || !managed)
                                            .pointer(enabled && managed),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .justify_between()
                                            .text_xs()
                                            .text_color(cx.theme().muted_foreground)
                                            .children(
                                                threshold_labels.map(|label| div().child(label)),
                                            ),
                                    ),
                            ),
                    )
                    .child(muted(t!("app.saver.threshold_hint"), cx)),
            )
    }

    fn render_proxy_settings(&self, cx: &mut Context<Self>) -> Div {
        let manages_engine = self.manages_engine();
        let export_path = self
            .settings_ui
            .store
            .as_ref()
            .map(|store| store.proxy_export_path().display().to_string())
            .unwrap_or_else(|| t!("app.not_available").into());
        let mode = self.settings_ui.draft.docker_proxy.mode;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(proxy_heading(
                t!("app.proxy.engine_title"),
                self.proxy_mode_select(
                    "engine-proxy-mode",
                    mode,
                    &ProxyMode::ENGINE,
                    |settings| &mut settings.docker_proxy.mode,
                    cx,
                ),
                cx,
            ))
            .child(muted(t!("app.proxy.engine_hint"), cx))
            .when(mode == ProxyMode::Manual, |this| {
                this.child(proxy_fields(
                    [
                        &self.settings_ui.http_proxy_input,
                        &self.settings_ui.https_proxy_input,
                        &self.settings_ui.no_proxy_input,
                    ],
                    cx,
                ))
            })
            .when(mode == ProxyMode::System, |this| {
                this.child(proxy_summary(
                    &self.settings_ui.draft.docker_proxy.resolve(None),
                    cx,
                ))
            })
            .when(
                mode != ProxyMode::None || self.settings.docker_proxy.mode != ProxyMode::None,
                |this| {
                    this.child(callout(
                        if manages_engine {
                            CalloutKind::Info
                        } else {
                            CalloutKind::Warning
                        },
                        if manages_engine {
                            t!("app.proxy.no_restart")
                        } else {
                            t!("app.proxy.manual_apply")
                        },
                        muted(
                            if manages_engine {
                                t!("app.proxy.managed_hint")
                            } else {
                                t!("app.proxy.unmanaged_hint")
                            },
                            cx,
                        ),
                        cx,
                    ))
                },
            )
            .when(!manages_engine, |this| {
                this.child(
                    div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(
                            button("export-proxy-settings")
                                .outline()
                                .icon(IconName::FileText)
                                .label(t!("app.proxy.export"))
                                .disabled(self.settings_ui.store.is_none())
                                .pointer(self.settings_ui.store.is_some())
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.export_proxy_settings(cx);
                                })),
                        )
                        .child(muted(t!("app.proxy.export_path", path = export_path), cx)),
                )
            })
            .child(div().my_2().h(px(1.)).bg(cx.theme().border))
            .child(self.render_container_proxy_settings(cx))
    }

    /// Docker Desktop's "Containers proxy": outbound traffic from containers.
    fn render_container_proxy_settings(&self, cx: &mut Context<Self>) -> Div {
        let config_path = docker_client_config_path()
            .map(|path| path.display().to_string())
            .unwrap_or_else(|| t!("app.not_available").into());
        let mode = self.settings_ui.draft.container_proxy.mode;
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(proxy_heading(
                t!("app.proxy.container_title"),
                self.proxy_mode_select(
                    "container-proxy-mode",
                    mode,
                    &ProxyMode::CONTAINER,
                    |settings| &mut settings.container_proxy.mode,
                    cx,
                ),
                cx,
            ))
            .child(muted(t!("app.proxy.container_hint"), cx))
            .when(mode == ProxyMode::Manual, |this| {
                this.child(proxy_fields(
                    [
                        &self.settings_ui.container_http_proxy_input,
                        &self.settings_ui.container_https_proxy_input,
                        &self.settings_ui.container_no_proxy_input,
                    ],
                    cx,
                ))
            })
            .when(follows_other_proxy(mode), |this| {
                // Resolved against the edited Engine proxy, so "same as host"
                // previews what applying would give.
                let engine = DockerProxySettings {
                    mode: self.settings_ui.draft.docker_proxy.mode,
                    ..self.proxy_draft(cx)
                };
                let resolved = self
                    .settings_ui
                    .draft
                    .container_proxy
                    .resolve(Some(&engine));
                this.child(proxy_summary(&resolved, cx))
            })
            .child(callout(
                CalloutKind::Info,
                t!("app.proxy.new_containers_only"),
                muted(t!("app.proxy.new_containers_body", path = config_path), cx),
                cx,
            ))
    }

    /// Docker Desktop-style proxy mode drop-down.
    fn proxy_mode_select(
        &self,
        id: &'static str,
        current: ProxyMode,
        options: &'static [ProxyMode],
        field: fn(&mut AppSettings) -> &mut ProxyMode,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        self.settings_select(id, current, options, ProxyMode::label, field, true, cx)
    }

    /// Drop-down editing one drafted setting.
    #[allow(clippy::too_many_arguments)]
    fn settings_select<T: Copy + PartialEq + 'static>(
        &self,
        id: &'static str,
        current: T,
        options: &'static [T],
        label: fn(T) -> String,
        field: fn(&mut AppSettings) -> &mut T,
        enabled: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let weak = cx.weak_entity();
        button(id)
            .outline()
            .label(label(current))
            .dropdown_caret(true)
            .disabled(!enabled)
            .pointer(enabled)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for &option in options {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(label(option))
                            .checked(option == current)
                            .on_click(move |_, _, cx| {
                                _ = weak.update(cx, |this, cx| {
                                    *field(&mut this.settings_ui.draft) = option;
                                    this.settings_ui.notice = None;
                                    this.settings_ui.error = None;
                                    cx.notify();
                                });
                            }),
                    );
                }
                menu.min_w(px(180.))
            })
    }

    /// How published ports reach the LAN under the current WSL networking
    /// mode, plus listen failures. None while no engine session runs.
    fn lan_forward_summary(&self) -> Option<(String, Vec<String>)> {
        let state = &self.lan_forward;
        let mode = state.mode.as_deref()?;
        let text = match mode {
            "mirrored" => t!("app.lan.mirrored").to_string(),
            "nat" | "unknown"
                if self.settings.network.port_binding == PortBinding::LocalhostOnly =>
            {
                t!("app.lan.nat_localhost").to_string()
            }
            "nat" | "unknown" => {
                let ports = if state.forwarded.is_empty() {
                    t!("app.lan.no_ports").to_string()
                } else {
                    let mut list = state
                        .forwarded
                        .iter()
                        .take(12)
                        .map(|(protocol, port)| format!("{} {port}", protocol.label()))
                        .collect::<Vec<_>>()
                        .join(t!("app.list_separator").as_ref());
                    if state.forwarded.len() > 12 {
                        list.push_str(
                            t!("app.lan.more_ports", count = state.forwarded.len()).as_ref(),
                        );
                    }
                    t!("app.lan.forwarded", ports = list).to_string()
                };
                t!("app.lan.nat", ports = ports).to_string()
            }
            other => t!("app.lan.other", mode = other).to_string(),
        };
        Some((text, state.failures.clone()))
    }

    /// Docker Desktop's "Network" section, applied to the managed Engine's
    /// `daemon.json`.
    fn render_network_settings(&self, cx: &mut Context<Self>) -> Div {
        let managed = self.manages_engine();
        let network = &self.settings_ui.draft.network;
        let indented = |cx: &App| {
            div()
                .ml_2()
                .pl_4()
                .border_l_2()
                .border_color(cx.theme().border)
                .flex()
                .flex_col()
                .gap_2()
        };
        div()
            .flex()
            .flex_col()
            .gap_4()
            .child(muted(t!("app.network.hint"), cx))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(settings_label(t!("app.network.subnet"), cx))
                    .child(Input::new(&self.settings_ui.network_subnet_input).disabled(!managed))
                    .child(muted(t!("app.network.subnet_hint"), cx)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_4()
                    .child(
                        div()
                            .flex_1()
                            .child(settings_label(t!("app.network.host_networking"), cx)),
                    )
                    .child(
                        Switch::new("network-host-networking")
                            .checked(network.host_networking)
                            .disabled(!managed)
                            .pointer(managed)
                            .on_change(cx.listener(|this, enabled, _, cx| {
                                this.settings_ui.draft.network.host_networking = *enabled;
                                this.settings_ui.notice = None;
                                this.settings_ui.error = None;
                                cx.notify();
                            })),
                    ),
            )
            .child(muted(t!("app.network.host_networking_hint"), cx))
            .child(proxy_heading(
                t!("app.network.port_binding"),
                self.settings_select(
                    "network-port-binding",
                    network.port_binding,
                    &PortBinding::ALL,
                    PortBinding::label,
                    |settings| &mut settings.network.port_binding,
                    managed,
                    cx,
                ),
                cx,
            ))
            .child(muted(t!("app.network.port_binding_hint"), cx))
            .when_some(self.lan_forward_summary(), |this, (text, failures)| {
                this.child(
                    indented(cx)
                        .child(muted(text, cx))
                        .children(failures.into_iter().map(|failure| {
                            div()
                                .text_sm()
                                .text_color(cx.theme().warning)
                                .child(failure)
                        })),
                )
            })
            .child(proxy_heading(
                t!("app.network.default_mode"),
                self.settings_select(
                    "network-mode",
                    network.mode,
                    &NetworkingMode::ALL,
                    NetworkingMode::label,
                    |settings| &mut settings.network.mode,
                    managed,
                    cx,
                ),
                cx,
            ))
            .child(muted(t!("app.network.default_mode_hint"), cx))
            .when(network.mode == NetworkingMode::DualStack, |this| {
                this.child(indented(cx).child(muted(t!("app.network.ipv6_hint"), cx)))
            })
            .child(callout(
                CalloutKind::Info,
                if managed {
                    t!("app.network.restarts_engine")
                } else {
                    t!("app.proxy.manual_apply")
                },
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_1()
                    .text_color(cx.theme().muted_foreground)
                    .child(if managed {
                        t!("app.network.managed_hint")
                    } else {
                        t!("app.daemon.unmanaged_hint")
                    })
                    .child(
                        div()
                            .id("open-network-docs")
                            .flex()
                            .items_center()
                            .gap_1()
                            .text_color(cx.theme().link)
                            .underline()
                            .cursor_pointer()
                            .child(t!("app.learn_more"))
                            .child(Icon::new(AssetIcon::ExternalLink).xsmall())
                            .on_click(|_, _, cx| cx.open_url(NETWORKING_DOCS_URL)),
                    ),
                cx,
            ))
    }
}

/// `(distribution, enabled)` changes needed to go from `saved` to `draft`.
pub(super) fn integration_changes(
    saved: &BTreeMap<String, bool>,
    draft: &BTreeMap<String, bool>,
) -> Vec<(String, bool)> {
    let enabled =
        |map: &BTreeMap<String, bool>, name: &String| map.get(name).copied().unwrap_or(false);
    saved
        .keys()
        .chain(draft.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|name| enabled(saved, name) != enabled(draft, name))
        .map(|name| (name.clone(), enabled(draft, name)))
        .collect()
}

pub(super) fn disk_location_setting(settings: &AppSettings) -> Option<PathBuf> {
    let location = settings.vm.disk_image_location.trim();
    (!location.is_empty()).then(|| PathBuf::from(location))
}

/// Section title with its mode drop-down on the right.
fn proxy_heading(title: impl Into<SharedString>, select: impl IntoElement, cx: &App) -> Div {
    div()
        .flex()
        .items_center()
        .gap_4()
        .child(div().flex_1().child(settings_label(title, cx)))
        .child(select)
}

/// Manual configuration fields, indented under the heading like Docker
/// Desktop.
fn proxy_fields(inputs: [&Entity<InputState>; 3], cx: &App) -> Div {
    let [http, https, no_proxy] = inputs;
    div()
        .ml_2()
        .pl_4()
        .border_l_2()
        .border_color(cx.theme().border)
        .flex()
        .flex_col()
        .gap_4()
        .child(form_field(
            t!("app.proxy.http_label"),
            http,
            t!("app.proxy.http_hint"),
            cx,
        ))
        .child(form_field(
            t!("app.proxy.https_label"),
            https,
            t!("app.proxy.https_hint"),
            cx,
        ))
        .child(form_field(
            t!("app.proxy.no_proxy_label"),
            no_proxy,
            t!("app.proxy.no_proxy_hint"),
            cx,
        ))
}

/// The addresses a non-manual mode currently resolves to.
fn proxy_summary(proxy: &ResolvedProxy, cx: &App) -> Div {
    let text = if proxy.is_empty() {
        t!("app.proxy.no_proxy_detected").to_string()
    } else {
        let or_none = |value: &str| {
            if value.is_empty() {
                t!("app.proxy.none").to_string()
            } else {
                value.to_string()
            }
        };
        t!(
            "app.proxy.current",
            http = or_none(&proxy.http_proxy),
            https = or_none(&proxy.https_proxy),
            no_proxy = or_none(&proxy.no_proxy)
        )
        .to_string()
    };
    div()
        .ml_2()
        .pl_4()
        .border_l_2()
        .border_color(cx.theme().border)
        .child(muted(text, cx))
}

/// Proxy modes whose addresses come from somewhere else and can change
/// without the setting itself changing.
pub(super) fn follows_other_proxy(mode: ProxyMode) -> bool {
    matches!(mode, ProxyMode::System | ProxyMode::SameAsHost)
}

/// Writes the container proxy into the Docker CLI's `config.json`
/// (`proxies.default`), so `docker run` / `docker build` pass it on.
/// Containers created from Rusker get the variables directly.
pub(super) fn sync_container_proxy(settings: &AppSettings) -> Result<(), String> {
    let path = docker_client_config_path().ok_or_else(|| t!("app.error.client_config_dir"))?;
    apply_client_proxy(&path, &settings.container_proxy_resolved())
        .map(|_| ())
        .map_err(|error| {
            t!(
                "app.error.write_client_proxy",
                path = path.display().to_string(),
                error = error
            )
            .to_string()
        })
}

pub(super) fn settings_label(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_base()
        .font_semibold()
        .text_color(cx.theme().foreground)
        .child(text.into())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn integration_changes_diffs_added_removed_and_unchanged_distros() {
        let saved = BTreeMap::from([("Ubuntu".into(), true), ("Debian".into(), true)]);
        let draft = BTreeMap::from([("Ubuntu".into(), true), ("Alpine".into(), true)]);
        assert_eq!(
            integration_changes(&saved, &draft),
            vec![("Alpine".into(), true), ("Debian".into(), false)]
        );
    }

    #[test]
    fn apply_plan_identifies_when_runtime_orchestration_is_needed() {
        let local_only = SettingsApplyPlan {
            integration_changes: Vec::new(),
            disk_move: None,
            daemon_config: None,
            apply_engine_config: false,
        };
        assert!(!local_only.needs_runtime());

        let with_integrations = SettingsApplyPlan {
            integration_changes: vec![("Ubuntu".into(), true)],
            ..local_only.clone()
        };
        assert!(with_integrations.needs_runtime());

        let with_disk_move = SettingsApplyPlan {
            disk_move: Some(PathBuf::from("D:/rusker-data")),
            ..local_only.clone()
        };
        assert!(with_disk_move.needs_runtime());

        let managed_engine = SettingsApplyPlan {
            apply_engine_config: true,
            ..local_only
        };
        assert!(managed_engine.needs_runtime());
    }
}

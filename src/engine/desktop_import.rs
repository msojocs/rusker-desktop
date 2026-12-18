//! Explicit, non-destructive copies from desktop engines into the managed engine.

use super::*;
#[path = "desktop_import/mounts.rs"]
mod mounts;
#[path = "desktop_import/networks.rs"]
mod networks;
use bollard::models::{ContainerInspectResponse, NetworkConnectRequest};
use bollard::query_parameters::ImportImageOptionsBuilder;
use tokio::sync::watch;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DesktopImportSource {
    #[default]
    DockerDesktop,
    RancherDesktop,
}

impl DesktopImportSource {
    pub fn label(self) -> &'static str {
        match self {
            Self::DockerDesktop => "Docker Desktop",
            Self::RancherDesktop => "Rancher Desktop",
        }
    }

    pub fn connection_hint(self) -> std::borrow::Cow<'static, str> {
        match self {
            Self::DockerDesktop => t!("engine.desktop.hint_docker_desktop"),
            Self::RancherDesktop => t!("engine.desktop.hint_rancher_desktop"),
        }
    }

    #[cfg(any(windows, test))]
    fn pipe(self) -> &'static str {
        match self {
            Self::DockerDesktop => "npipe:////./pipe/dockerDesktopLinuxEngine",
            Self::RancherDesktop => "npipe:////./pipe/docker_engine",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DesktopContainer {
    pub id: String,
    pub name: String,
    pub image: String,
    pub state: String,
    pub compose_project: Option<String>,
    pub compose_service: Option<String>,
    pub compose_working_dir: Option<String>,
    pub compose_config_files: Option<String>,
    pub blocked_reason: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DesktopImportReport {
    pub imported: Vec<String>,
    pub failures: Vec<String>,
}

#[derive(Clone, Debug, Default)]
pub struct DesktopImportProgress {
    /// One-based active container; zero while the batch is being prepared.
    pub current: usize,
    pub completed: usize,
    pub total: usize,
    pub message: String,
}

/// Label carried by every container, volume and network one import batch
/// creates on the target.
const IMPORT_BATCH_LABEL: &str = "com.rusker.desktop.import.batch";

/// A container recreated on the target, with what a rollback needs to undo it.
#[derive(Debug)]
struct ImportedContainer {
    /// Report line: name and new short ID.
    label: String,
    name: String,
    /// Target container ID.
    id: String,
    /// Source IDs of the networks it is attached to.
    networks: Vec<String>,
    /// Source names of the volumes it mounts.
    volumes: Vec<String>,
}

/// Target volumes and networks created by one batch, shared across its
/// containers, with how many imported containers use each.
#[derive(Default)]
struct BatchResources {
    /// Source volume name → target volume.
    volumes: HashMap<String, String>,
    volume_users: HashMap<String, usize>,
    /// Source network ID → target network ID, for every network in use.
    imported_networks: HashMap<String, String>,
    /// The subset this batch created (and may therefore remove).
    created_networks: HashMap<String, String>,
    network_users: HashMap<String, usize>,
}

/// Reorder the selection so each Compose project's members are contiguous,
/// keeping the order of first appearance; other containers stay in place.
fn group_by_project(ids: Vec<String>, projects: &HashMap<String, String>) -> Vec<String> {
    let mut first: HashMap<&str, usize> = HashMap::new();
    let mut keyed: Vec<(usize, String)> = ids
        .into_iter()
        .enumerate()
        .map(|(index, id)| {
            let key = match projects.get(&id) {
                Some(project) => *first.entry(project.as_str()).or_insert(index),
                None => index,
            };
            (key, id)
        })
        .collect();
    // Stable, so members keep their relative order.
    keyed.sort_by_key(|(key, _)| *key);
    keyed.into_iter().map(|(_, id)| id).collect()
}

impl DockerEngine {
    async fn desktop_source(source: DesktopImportSource) -> Result<Self, EngineError> {
        #[cfg(windows)]
        {
            // Never consult DOCKER_HOST or the active Docker context.
            let client = pooled_named_pipe(source.pipe())?;
            let action = t!(
                "engine.desktop.connect_source",
                source = source.label(),
                hint = source.connection_hint()
            )
            .into_owned();
            let client = with_timeout(&action, CONNECT_TIMEOUT, client.negotiate_version()).await?;
            if source == DesktopImportSource::RancherDesktop {
                // Rancher shares docker_engine with other products. Compare daemon IDs
                // against its own WSL socket before reading containers or copying data.
                let mut command = tokio::process::Command::new("wsl.exe");
                command.args([
                    "--distribution",
                    "rancher-desktop",
                    "--exec",
                    "docker",
                    "--host",
                    "unix:///var/run/docker.sock",
                    "info",
                    "--format",
                    "{{.ID}}",
                ]);
                command.kill_on_drop(true).creation_flags(0x08000000);
                let output = timeout(CONNECT_TIMEOUT, command.output())
                    .await
                    .map_err(|_| EngineError::Timeout {
                        action: t!("engine.desktop.verify_rancher_identity").into_owned(),
                        seconds: CONNECT_TIMEOUT.as_secs(),
                    })?
                    .map_err(|error| {
                        EngineError::operation(t!("engine.desktop.verify_rancher_identity"), error)
                    })?;
                if !output.status.success() {
                    return Err(EngineError::operation(
                        t!("engine.desktop.verify_rancher_identity"),
                        t!(
                            "engine.desktop.hint_with_stderr",
                            hint = source.connection_hint(),
                            stderr = String::from_utf8_lossy(&output.stderr).trim()
                        ),
                    ));
                }
                let info = with_timeout(
                    &t!("engine.desktop.verify_rancher_pipe"),
                    REQUEST_TIMEOUT,
                    client.info(),
                )
                .await?;
                verify_rancher_identity(
                    info.id.as_deref(),
                    &String::from_utf8_lossy(&output.stdout),
                )?;
            }
            Ok(Self {
                client,
                managed_wsl: false,
            })
        }
        #[cfg(not(windows))]
        Err(EngineError::operation(
            t!(
                "engine.desktop.connect_source_plain",
                source = source.label()
            ),
            t!("engine.desktop.windows_only"),
        ))
    }

    pub(crate) async fn desktop_containers(
        source: DesktopImportSource,
    ) -> Result<Vec<DesktopContainer>, EngineError> {
        let source = Self::desktop_source(source).await?;
        let containers = with_timeout(
            &t!("engine.desktop.scan_source_containers"),
            REQUEST_TIMEOUT,
            source.client.list_containers(Some(
                ListContainersOptionsBuilder::default().all(true).build(),
            )),
        )
        .await?;
        let mut entries = Vec::new();
        for container in containers {
            let dto = container_dto(container);
            let inspected = with_timeout(
                &t!("engine.desktop.read_source_container_config"),
                REQUEST_TIMEOUT,
                source.client.inspect_container(&dto.id, None),
            )
            .await;
            let blocked_reason = match &inspected {
                Ok(inspect) => scan_blocker(&source, inspect)
                    .await
                    .err()
                    .map(|error| error.to_string()),
                Err(error) => Some(error.to_string()),
            };
            let labels = inspected
                .as_ref()
                .ok()
                .and_then(|inspect| inspect.config.as_ref())
                .and_then(|config| config.labels.as_ref());
            entries.push(DesktopContainer {
                id: dto.id,
                name: dto.name,
                image: dto.image,
                state: dto.state,
                compose_project: labels
                    .and_then(|labels| labels.get(crate::model::COMPOSE_PROJECT_LABEL))
                    .cloned(),
                compose_service: labels
                    .and_then(|labels| labels.get(crate::model::COMPOSE_SERVICE_LABEL))
                    .cloned(),
                compose_working_dir: labels
                    .and_then(|labels| labels.get(crate::model::COMPOSE_WORKING_DIR_LABEL))
                    .cloned(),
                compose_config_files: labels
                    .and_then(|labels| labels.get(crate::model::COMPOSE_CONFIG_FILES_LABEL))
                    .cloned(),
                blocked_reason,
            });
        }
        entries.sort_by_cached_key(|entry| entry.name.to_lowercase());
        Ok(entries)
    }

    pub(crate) async fn import_desktop_containers(
        &self,
        source: DesktopImportSource,
        ids: Vec<String>,
        progress: watch::Sender<DesktopImportProgress>,
    ) -> Result<DesktopImportReport, EngineError> {
        if !self.managed_wsl {
            return Err(EngineError::operation(
                t!("engine.desktop.import_desktop_containers"),
                t!("engine.desktop.target_must_be_managed"),
            ));
        }
        let source = Self::desktop_source(source).await?;
        let source_action = t!("engine.desktop.check_source_engine");
        let target_action = t!("engine.desktop.check_target_engine");
        let (source_info, target_info) = tokio::try_join!(
            with_timeout(&source_action, REQUEST_TIMEOUT, source.client.info()),
            with_timeout(&target_action, REQUEST_TIMEOUT, self.client.info()),
        )?;
        if source_info.id.is_none() || source_info.id == target_info.id {
            return Err(EngineError::operation(
                t!("engine.desktop.import_desktop_containers"),
                t!("engine.desktop.same_engine"),
            ));
        }
        let projects = self
            .validate_compose_import_selection(&source, &ids)
            .await?;
        // Run each Compose project's members back to back, so a failure rolls
        // the project back before any later member of it is attempted.
        let ids = group_by_project(ids, &projects);
        // TempDir is private and removes archives (which can contain secrets) on every exit path.
        let scratch = tempfile::tempdir()
            .map_err(|error| EngineError::operation(t!("engine.desktop.prepare_scratch"), error))?;
        let batch = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        );
        let mut resources = BatchResources::default();
        // Successful members of each project, kept until the batch ends so a
        // later failing member can roll them back.
        let mut project_imports: HashMap<String, Vec<(ImportedContainer, Option<String>)>> =
            HashMap::new();
        let mut failed_projects = std::collections::HashSet::new();
        let mut report = DesktopImportReport::default();
        let mut seen = std::collections::HashSet::new();
        for (index, id) in ids.iter().enumerate() {
            if !seen.insert(id.clone()) {
                continue;
            }
            let _ = progress.send(DesktopImportProgress {
                current: index + 1,
                completed: index,
                total: ids.len(),
                message: t!(
                    "engine.desktop.importing_progress",
                    index = index + 1,
                    total = ids.len(),
                    id = short_id(id)
                )
                .into_owned(),
            });
            let project = projects.get(id);
            if let Some(project) = project.filter(|project| failed_projects.contains(*project)) {
                report.failures.push(
                    t!(
                        "engine.desktop.project_skipped",
                        id = short_id(id),
                        project = project
                    )
                    .into_owned(),
                );
                progress.send_modify(|progress| progress.completed = index + 1);
                continue;
            }
            let mut created_volumes = Vec::new();
            let mut image = None;
            let mut create_started = false;
            let result = self
                .import_desktop_container(
                    &source,
                    id,
                    &mut image,
                    &mut create_started,
                    &batch,
                    scratch.path(),
                    &mut resources.volumes,
                    &mut created_volumes,
                    &mut resources.imported_networks,
                    &mut resources.created_networks,
                    &mut resources.network_users,
                    &progress,
                )
                .await;
            match result {
                Ok(imported) => {
                    for volume in &imported.volumes {
                        *resources.volume_users.entry(volume.clone()).or_default() += 1;
                    }
                    report.imported.push(imported.label.clone());
                    if let Some(project) = project {
                        project_imports
                            .entry(project.clone())
                            .or_default()
                            .push((imported, image));
                    }
                }
                Err(error) => {
                    // Name the failed container so the report matches the
                    // selection list; fall back to the short ID if the source
                    // can no longer be read.
                    let name = timeout(REQUEST_TIMEOUT, source.client.inspect_container(id, None))
                        .await
                        .ok()
                        .and_then(Result::ok)
                        .and_then(|inspect| inspect.name)
                        .map(|name| name.trim_start_matches('/').to_owned())
                        .filter(|name| !name.is_empty());
                    let mut detail = match name {
                        Some(name) => t!(
                            "engine.desktop.named_detail",
                            name = name,
                            id = short_id(id),
                            error = error
                        ),
                        None => t!("engine.desktop.id_detail", id = short_id(id), error = error),
                    }
                    .into_owned();
                    // Only resources created by this attempt are eligible for cleanup.
                    for (original, target) in created_volumes {
                        match self.remove_volume(&target).await {
                            Ok(()) => {
                                resources.volumes.remove(&original);
                            }
                            Err(error) => detail.push_str(&t!(
                                "engine.desktop.leftover_volume_cleanup_failed",
                                target = target,
                                error = error
                            )),
                        }
                    }
                    let mut notes = Vec::new();
                    if let Some(project) = project {
                        failed_projects.insert(project.clone());
                        let members = project_imports.remove(project).unwrap_or_default();
                        notes = self
                            .roll_back_project(
                                project,
                                members,
                                &mut resources,
                                &mut report,
                                &mut detail,
                            )
                            .await;
                    }
                    self.remove_unused_networks(&mut resources, &mut detail)
                        .await;
                    match image {
                        // Nothing was created from the copied image yet, so it
                        // can go. An interrupted create, though, may have
                        // succeeded remotely and still use it.
                        Some(image) if !create_started => {
                            self.remove_copied_image(&image, &mut detail).await;
                        }
                        Some(image) => {
                            detail.push_str(&t!("engine.desktop.interrupted_hint", image = image));
                        }
                        None => {}
                    }
                    report.failures.push(detail);
                    report.failures.extend(notes);
                }
            }
            progress.send_modify(|progress| progress.completed = index + 1);
        }
        Ok(report)
    }

    /// Remove the already imported members of a Compose project whose import
    /// failed, plus the volumes and images only they used, so the project is
    /// either imported whole or not at all. Returns one report line per member.
    async fn roll_back_project(
        &self,
        project: &str,
        members: Vec<(ImportedContainer, Option<String>)>,
        resources: &mut BatchResources,
        report: &mut DesktopImportReport,
        detail: &mut String,
    ) -> Vec<String> {
        let mut notes = Vec::new();
        let mut volumes = Vec::new();
        let mut images = Vec::new();
        for (member, image) in members {
            let options = RemoveContainerOptionsBuilder::default()
                .force(true)
                .v(false)
                .build();
            let removed = with_timeout(
                &t!("engine.desktop.cleanup_imported_container"),
                ACTION_TIMEOUT,
                self.client.remove_container(&member.id, Some(options)),
            )
            .await;
            match removed {
                Ok(()) => {
                    report.imported.retain(|label| label != &member.label);
                    for network in &member.networks {
                        if let Some(users) = resources.network_users.get_mut(network) {
                            *users = users.saturating_sub(1);
                        }
                    }
                    for volume in &member.volumes {
                        if let Some(users) = resources.volume_users.get_mut(volume) {
                            *users = users.saturating_sub(1);
                        }
                    }
                    volumes.extend(member.volumes);
                    images.extend(image);
                    notes.push(
                        t!(
                            "engine.desktop.project_rolled_back",
                            name = member.name,
                            project = project
                        )
                        .into_owned(),
                    );
                }
                // The container stays, and so does everything it uses.
                Err(error) => notes.push(
                    t!(
                        "engine.desktop.project_rollback_failed",
                        name = member.name,
                        project = project,
                        error = error
                    )
                    .into_owned(),
                ),
            }
        }
        for original in volumes {
            if resources.volume_users.get(&original).copied().unwrap_or(0) > 0 {
                continue;
            }
            let Some(target) = resources.volumes.get(&original).cloned() else {
                continue;
            };
            match self.remove_volume(&target).await {
                Ok(()) => {
                    resources.volumes.remove(&original);
                }
                Err(error) => detail.push_str(&t!(
                    "engine.desktop.leftover_volume_cleanup_failed",
                    target = target,
                    error = error
                )),
            }
        }
        for image in images {
            self.remove_copied_image(&image, detail).await;
        }
        notes
    }

    /// Remove networks this batch created that no imported container uses.
    async fn remove_unused_networks(&self, resources: &mut BatchResources, detail: &mut String) {
        let unused: Vec<_> = resources
            .created_networks
            .iter()
            .filter(|(source_id, _)| {
                resources
                    .network_users
                    .get(*source_id)
                    .copied()
                    .unwrap_or(0)
                    == 0
            })
            .map(|(source_id, target_id)| (source_id.clone(), target_id.clone()))
            .collect();
        for (source_id, target_id) in unused {
            let removed = with_timeout(
                &t!("engine.desktop.network_action", name = target_id),
                ACTION_TIMEOUT,
                self.client.remove_network(&target_id),
            )
            .await;
            match removed {
                Ok(()) => {
                    resources.created_networks.remove(&source_id);
                    resources.imported_networks.remove(&source_id);
                }
                Err(error) => detail.push_str(&t!(
                    "engine.desktop.leftover_network_cleanup_failed",
                    target = target_id,
                    error = error
                )),
            }
        }
    }

    /// Remove an image this batch copied. Never forced: an image that some
    /// container still uses (409) or that never finished loading (404) is
    /// left alone without complaint.
    async fn remove_copied_image(&self, image: &str, detail: &mut String) {
        let options = RemoveImageOptionsBuilder::default()
            .force(false)
            .noprune(false)
            .build();
        let error = match timeout(
            ACTION_TIMEOUT,
            self.client.remove_image(image, Some(options), None),
        )
        .await
        {
            Ok(Ok(_))
            | Ok(Err(BollardError::DockerResponseServerError {
                status_code: 404 | 409,
                ..
            })) => return,
            Ok(Err(error)) => error.to_string(),
            Err(_) => EngineError::Timeout {
                action: t!("engine.action.remove_image").into_owned(),
                seconds: ACTION_TIMEOUT.as_secs(),
            }
            .to_string(),
        };
        detail.push_str(&t!(
            "engine.desktop.leftover_image_cleanup_failed",
            image = image,
            error = error
        ));
    }

    /// Checks the selection before anything is copied and returns the Compose
    /// project of each selected container that belongs to one.
    async fn validate_compose_import_selection(
        &self,
        source: &Self,
        ids: &[String],
    ) -> Result<HashMap<String, String>, EngineError> {
        let source_containers = with_timeout(
            &t!("engine.desktop.scan_source_containers"),
            REQUEST_TIMEOUT,
            source.client.list_containers(Some(
                ListContainersOptionsBuilder::default().all(true).build(),
            )),
        )
        .await?;
        let selected: std::collections::HashSet<&str> = ids.iter().map(String::as_str).collect();
        let mut selected_projects = HashMap::new();
        for container in &source_containers {
            let (Some(id), Some(project)) = (
                container.id.as_deref(),
                container
                    .labels
                    .as_ref()
                    .and_then(|labels| labels.get(crate::model::COMPOSE_PROJECT_LABEL)),
            ) else {
                continue;
            };
            for selected in &selected {
                if id == *selected || id.starts_with(selected) {
                    selected_projects.insert(selected.to_string(), project.clone());
                }
            }
        }
        let projects: std::collections::HashSet<String> =
            selected_projects.values().cloned().collect();
        if !projects.is_empty() {
            for project in &projects {
                let members: Vec<&str> = source_containers
                    .iter()
                    .filter(|container| {
                        container
                            .labels
                            .as_ref()
                            .and_then(|labels| labels.get(crate::model::COMPOSE_PROJECT_LABEL))
                            == Some(project)
                    })
                    .filter_map(|container| container.id.as_deref())
                    .collect();
                if members.iter().any(|id| {
                    !selected
                        .iter()
                        .any(|selected| id == selected || id.starts_with(selected))
                }) {
                    return Err(EngineError::operation(
                        t!("engine.desktop.import_desktop_containers"),
                        t!("engine.desktop.compose_group_incomplete", project = project),
                    ));
                }
            }
            let target_containers = with_timeout(
                &t!("engine.desktop.check_target_engine"),
                REQUEST_TIMEOUT,
                self.client.list_containers(Some(
                    ListContainersOptionsBuilder::default().all(true).build(),
                )),
            )
            .await?;
            for project in projects {
                if target_containers.iter().any(|container| {
                    container
                        .labels
                        .as_ref()
                        .and_then(|labels| labels.get(crate::model::COMPOSE_PROJECT_LABEL))
                        == Some(&project)
                }) {
                    return Err(EngineError::operation(
                        t!("engine.desktop.import_desktop_containers"),
                        t!("engine.desktop.compose_project_exists", project = project),
                    ));
                }
            }
        }
        for id in ids {
            let inspect = with_timeout(
                &t!("engine.desktop.read_source_container"),
                REQUEST_TIMEOUT,
                source.client.inspect_container(id, None),
            )
            .await?;
            validate_source(&inspect)?;
            let name = inspect
                .name
                .as_deref()
                .unwrap_or_default()
                .trim_start_matches('/');
            match timeout(REQUEST_TIMEOUT, self.client.inspect_container(name, None)).await {
                Ok(Err(BollardError::DockerResponseServerError {
                    status_code: 404, ..
                })) => {}
                Ok(Ok(_)) => {
                    return Err(EngineError::operation(
                        t!("engine.desktop.import_container"),
                        t!("engine.desktop.target_container_exists", name = name),
                    ));
                }
                Ok(Err(error)) => {
                    return Err(EngineError::operation(
                        t!("engine.desktop.check_target_container_name"),
                        error,
                    ));
                }
                Err(_) => {
                    return Err(EngineError::Timeout {
                        action: t!("engine.desktop.check_target_container_name").into_owned(),
                        seconds: REQUEST_TIMEOUT.as_secs(),
                    });
                }
            }
            let binds = mounts::bind_mounts(&inspect)?;
            mounts::check_bind_paths(&binds).await?;
            // Reject a same-name target image with different content before copying anything.
            let image = source_image_plan(source, &inspect).await?;
            self.target_image_matches(&image).await?;
            for mount in inspect.mounts.as_deref().unwrap_or_default() {
                if mount.typ.as_deref() == Some("volume") {
                    let name = mount.name.as_deref().unwrap_or_default();
                    source.ensure_volume_quiet(name).await?;
                    let volume = with_timeout(
                        &t!("engine.desktop.check_source_volume"),
                        REQUEST_TIMEOUT,
                        source.client.inspect_volume(name),
                    )
                    .await?;
                    if volume.driver != "local" || !volume.options.is_empty() {
                        return Err(EngineError::operation(
                            t!("engine.desktop.import_volume"),
                            t!("engine.desktop.volume_not_plain_local", name = name),
                        ));
                    }
                    self.ensure_volume_absent(&t!("engine.desktop.check_target_volume"), name)
                        .await?;
                }
            }
            for plan in networks::inspect_networks(source, &inspect).await? {
                networks::check_network_absent(self, &plan.name).await?;
            }
        }
        Ok(selected_projects)
    }

    /// Recreate one source container on the target. `create_started` is set
    /// right before the create request: from then on the container may exist
    /// on the target even if this returns an error.
    #[allow(clippy::too_many_arguments)]
    async fn import_desktop_container(
        &self,
        source: &Self,
        id: &str,
        imported_image: &mut Option<String>,
        create_started: &mut bool,
        batch: &str,
        scratch: &Path,
        volumes: &mut HashMap<String, String>,
        created_volumes: &mut Vec<(String, String)>,
        imported_networks: &mut HashMap<String, String>,
        created_networks: &mut HashMap<String, String>,
        network_users: &mut HashMap<String, usize>,
        progress: &watch::Sender<DesktopImportProgress>,
    ) -> Result<ImportedContainer, EngineError> {
        let inspect = with_timeout(
            &t!("engine.desktop.read_source_container"),
            REQUEST_TIMEOUT,
            source.client.inspect_container(id, None),
        )
        .await?;
        validate_source(&inspect)?;
        let planned_bind_mounts = mounts::bind_mounts(&inspect)?;
        mounts::check_bind_paths(&planned_bind_mounts).await?;
        let network_plans = networks::inspect_networks(source, &inspect).await?;
        for plan in &network_plans {
            if !imported_networks.contains_key(&plan.source_id) {
                networks::check_network_absent(self, &plan.name).await?;
            }
        }
        let name = inspect
            .name
            .as_deref()
            .unwrap_or("")
            .trim_start_matches('/');
        if name.is_empty() {
            return Err(EngineError::operation(
                t!("engine.desktop.import_container"),
                t!("engine.desktop.source_container_unnamed"),
            ));
        }
        match timeout(REQUEST_TIMEOUT, self.client.inspect_container(name, None)).await {
            Ok(Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            })) => {}
            Ok(Err(error)) => {
                return Err(EngineError::operation(
                    t!("engine.desktop.check_target_container_name"),
                    error,
                ))
            }
            Ok(Ok(_)) => {
                return Err(EngineError::operation(
                    t!("engine.desktop.import_container"),
                    t!("engine.desktop.target_container_exists", name = name),
                ))
            }
            Err(_) => {
                return Err(EngineError::Timeout {
                    action: t!("engine.desktop.check_target_container_name").into_owned(),
                    seconds: REQUEST_TIMEOUT.as_secs(),
                })
            }
        }
        // Container filesystems are not copied: the container is rebuilt from its
        // original image, and persistent data travels through the named volumes below.
        let image = source_image_plan(source, &inspect).await?;
        self.copy_source_image(source, &image, name, scratch, imported_image, progress)
            .await?;
        let mut body = create_body(&inspect, &image.reference)?;
        // Same batch marker as the volumes and networks, so everything one
        // import created can be found together.
        body.labels
            .get_or_insert_with(HashMap::new)
            .insert(IMPORT_BATCH_LABEL.into(), batch.into());
        let mut used_volumes = Vec::new();
        let mut mounts = body
            .host_config
            .as_mut()
            .unwrap()
            .mounts
            .take()
            .unwrap_or_default();
        mounts.extend(planned_bind_mounts.iter().cloned());
        for mount in inspect.mounts.as_deref().unwrap_or_default() {
            if mount.typ.as_deref() != Some("volume") {
                continue;
            }
            let original = mount.name.as_deref().unwrap();
            // Validate every time, even when another selected container shares the volume.
            source.ensure_volume_quiet(original).await?;
            let target = if let Some(target) = volumes.get(original) {
                target.clone()
            } else {
                let volume = with_timeout(
                    &t!("engine.desktop.check_source_volume"),
                    REQUEST_TIMEOUT,
                    source.client.inspect_volume(original),
                )
                .await?;
                if volume.driver != "local" || !volume.options.is_empty() {
                    return Err(EngineError::operation(
                        t!("engine.desktop.import_volume"),
                        t!("engine.desktop.volume_not_plain_local", name = original),
                    ));
                }
                let target = original.to_string();
                self.ensure_volume_absent(&t!("engine.desktop.check_target_volume"), &target)
                    .await?;
                let mut labels = volume.labels.clone();
                labels.insert(IMPORT_BATCH_LABEL.into(), batch.into());
                with_timeout(
                    &t!("engine.desktop.create_target_volume"),
                    ACTION_TIMEOUT,
                    self.client.create_volume(VolumeCreateRequest {
                        name: Some(target.clone()),
                        labels: (!labels.is_empty()).then_some(labels),
                        ..Default::default()
                    }),
                )
                .await?;
                let created_volume = with_timeout(
                    &t!("engine.desktop.check_target_volume"),
                    REQUEST_TIMEOUT,
                    self.client.inspect_volume(&target),
                )
                .await?;
                if created_volume
                    .labels
                    .get(IMPORT_BATCH_LABEL)
                    .map(String::as_str)
                    != Some(batch)
                {
                    return Err(EngineError::operation(
                        t!("engine.desktop.create_target_volume"),
                        t!("engine.desktop.resource_ownership", name = target),
                    ));
                }
                created_volumes.push((original.to_string(), target.clone()));
                let archive = scratch.join("volume.tar");
                progress.send_modify(|progress| {
                    progress.message = t!(
                        "engine.desktop.copy_volume_progress",
                        name = name,
                        volume = original
                    )
                    .into_owned();
                });
                source.export_volume(original, &archive).await?;
                self.import_volume(&target, &archive).await?;
                tokio::fs::remove_file(&archive).await.map_err(|error| {
                    EngineError::operation(t!("engine.desktop.cleanup_temp_volume_archive"), error)
                })?;
                volumes.insert(original.to_string(), target.clone());
                target
            };
            mounts.push(volume_mount(
                &target,
                mount.destination.as_deref().unwrap(),
                !mount.rw.unwrap_or(true),
            ));
            used_volumes.push(original.to_string());
        }
        body.host_config.as_mut().unwrap().mounts = (!mounts.is_empty()).then_some(mounts);
        // Recheck after the long copy; a separately started source must not be reported as consistent.
        let current = with_timeout(
            &t!("engine.desktop.recheck_source_state"),
            REQUEST_TIMEOUT,
            source.client.inspect_container(id, None),
        )
        .await?;
        validate_source(&current)?;
        for mount in inspect.mounts.as_deref().unwrap_or_default() {
            if let Some(volume) = mount
                .name
                .as_deref()
                .filter(|_| mount.typ.as_deref() == Some("volume"))
            {
                source.ensure_volume_quiet(volume).await?;
            }
        }
        progress.send_modify(|progress| {
            progress.message =
                t!("engine.desktop.create_target_progress", name = name).into_owned();
        });
        let mut attached_networks = Vec::with_capacity(network_plans.len());
        for plan in network_plans {
            let target_id = if let Some(target_id) = imported_networks.get(&plan.source_id) {
                target_id.clone()
            } else {
                let target_id = networks::ensure_network(self, &plan, batch).await?;
                imported_networks.insert(plan.source_id.clone(), target_id.clone());
                created_networks.insert(plan.source_id.clone(), target_id.clone());
                target_id
            };
            attached_networks.push((
                plan.source_id,
                plan.name,
                target_id,
                plan.endpoint,
                plan.primary,
            ));
        }
        if let Some((_, primary_name, _, primary_endpoint, _)) =
            attached_networks.iter().find(|network| network.4)
        {
            let mut value = serde_json::to_value(&body).map_err(|error| {
                EngineError::operation(t!("engine.desktop.convert_container_config"), error)
            })?;
            value["HostConfig"]["NetworkMode"] = primary_name.clone().into();
            let endpoint = serde_json::to_value(primary_endpoint).map_err(|error| {
                EngineError::operation(
                    t!("engine.desktop.network_action", name = primary_name),
                    error,
                )
            })?;
            let endpoints = serde_json::Map::from_iter([(primary_name.clone(), endpoint)]);
            value["NetworkingConfig"] = serde_json::json!({
                "EndpointsConfig": endpoints
            });
            body = serde_json::from_value(value).map_err(|error| {
                EngineError::operation(t!("engine.desktop.convert_container_config"), error)
            })?;
        }
        mounts::check_bind_paths(&planned_bind_mounts).await?;
        *create_started = true;
        let created = with_timeout(
            &t!("engine.desktop.create_imported_container"),
            ACTION_TIMEOUT,
            self.client.create_container(
                Some(CreateContainerOptionsBuilder::default().name(name).build()),
                body,
            ),
        )
        .await?;
        for (_, _, network_id, endpoint, _) in attached_networks.iter().filter(|network| !network.4)
        {
            let request = NetworkConnectRequest {
                container: created.id.clone(),
                endpoint_config: Some(endpoint.clone()),
            };
            if let Err(error) = with_timeout(
                &t!("engine.desktop.network_action", name = network_id),
                ACTION_TIMEOUT,
                self.client.connect_network(network_id, request),
            )
            .await
            {
                let options = RemoveContainerOptionsBuilder::default()
                    .force(true)
                    .v(false)
                    .build();
                if let Err(cleanup) = with_timeout(
                    &t!("engine.desktop.cleanup_imported_container"),
                    ACTION_TIMEOUT,
                    self.client.remove_container(&created.id, Some(options)),
                )
                .await
                {
                    created_volumes.clear();
                    for (source_id, _, _, _, _) in &attached_networks {
                        *network_users.entry(source_id.clone()).or_default() += 1;
                    }
                    return Err(EngineError::operation(
                        t!("engine.desktop.network_action", name = network_id),
                        format!(
                            "{error}; {}",
                            t!(
                                "engine.desktop.leftover_container_cleanup_failed",
                                id = created.id,
                                error = cleanup
                            )
                        ),
                    ));
                }
                return Err(EngineError::operation(
                    t!("engine.desktop.network_action", name = network_id),
                    error,
                ));
            }
        }
        for (source_id, _, _, _, _) in &attached_networks {
            *network_users.entry(source_id.clone()).or_default() += 1;
        }
        Ok(ImportedContainer {
            label: t!(
                "engine.desktop.imported_name",
                name = name,
                id = short_id(&created.id)
            )
            .into_owned(),
            name: name.to_owned(),
            id: created.id,
            networks: attached_networks
                .into_iter()
                .map(|(source_id, _, _, _, _)| source_id)
                .collect(),
            volumes: used_volumes,
        })
    }

    async fn ensure_volume_quiet(&self, name: &str) -> Result<(), EngineError> {
        let filters = HashMap::from([("volume".to_string(), vec![name.to_string()])]);
        let users = with_timeout(
            &t!("engine.desktop.check_source_volume_usage"),
            REQUEST_TIMEOUT,
            self.client.list_containers(Some(
                ListContainersOptionsBuilder::default()
                    .all(true)
                    .filters(&filters)
                    .build(),
            )),
        )
        .await?;
        if users.iter().any(|container| {
            !matches!(
                container
                    .state
                    .as_ref()
                    .map(|state| state.to_string())
                    .as_deref(),
                Some("exited" | "created" | "dead")
            )
        }) {
            return Err(EngineError::operation(
                t!("engine.desktop.import_volume"),
                t!("engine.desktop.volume_in_use", name = name),
            ));
        }
        Ok(())
    }

    /// Returns whether the target already has `image.reference` with the same
    /// layers. A same-name image with different content is never overwritten.
    async fn target_image_matches(&self, image: &SourceImage) -> Result<bool, EngineError> {
        let action = t!("engine.desktop.check_target_image");
        match timeout(REQUEST_TIMEOUT, self.client.inspect_image(&image.reference)).await {
            Ok(Ok(target)) if image_layers(&target) == image.layers => Ok(true),
            Ok(Ok(_)) => Err(EngineError::operation(
                t!("engine.desktop.import_image"),
                t!(
                    "engine.desktop.target_image_conflict",
                    image = image.reference
                ),
            )),
            Ok(Err(BollardError::DockerResponseServerError {
                status_code: 404, ..
            })) => Ok(false),
            Ok(Err(error)) => Err(EngineError::operation(action, error)),
            Err(_) => Err(EngineError::Timeout {
                action: action.into_owned(),
                seconds: REQUEST_TIMEOUT.as_secs(),
            }),
        }
    }

    /// Copies the container's original image (all layers and its tag) with
    /// `docker save`/`docker load` semantics. Skipped when the target already
    /// holds the same image under the same tag.
    async fn copy_source_image(
        &self,
        source: &Self,
        image: &SourceImage,
        name: &str,
        scratch: &Path,
        imported_image: &mut Option<String>,
        progress: &watch::Sender<DesktopImportProgress>,
    ) -> Result<(), EngineError> {
        if self.target_image_matches(image).await? {
            return Ok(());
        }
        *imported_image = Some(image.reference.clone());
        progress.send_modify(|progress| {
            progress.message = t!(
                "engine.desktop.copy_image_progress",
                name = name,
                image = image.reference
            )
            .into_owned();
        });
        let archive = scratch.join("image.tar");
        let mut file = tokio::fs::File::create(&archive).await.map_err(|error| {
            EngineError::operation(t!("engine.desktop.create_temp_archive"), error)
        })?;
        let export = source.client.clone().with_timeout(DATA_TIMEOUT);
        let stream = export.export_images(&[image.reference.as_str()]);
        pin_mut!(stream);
        let copy = async {
            while let Some(chunk) = stream.try_next().await.map_err(|error| {
                EngineError::operation(t!("engine.desktop.export_source_image"), error)
            })? {
                file.write_all(&chunk).await.map_err(|error| {
                    EngineError::operation(t!("engine.desktop.write_temp_archive"), error)
                })?;
            }
            file.flush().await.map_err(|error| {
                EngineError::operation(t!("engine.desktop.write_temp_archive"), error)
            })
        };
        timeout(DATA_TIMEOUT, copy)
            .await
            .map_err(|_| EngineError::Timeout {
                action: t!("engine.desktop.export_source_image").into_owned(),
                seconds: DATA_TIMEOUT.as_secs(),
            })??;
        drop(file);
        let file = tokio::fs::File::open(&archive).await.map_err(|error| {
            EngineError::operation(t!("engine.desktop.read_temp_archive"), error)
        })?;
        let client = self.client.clone().with_timeout(DATA_TIMEOUT);
        let loaded = client.import_image(
            ImportImageOptionsBuilder::default().quiet(true).build(),
            body_try_stream(file_chunks(file)),
            None,
        );
        pin_mut!(loaded);
        let load = async {
            while loaded
                .try_next()
                .await
                .map_err(|error| EngineError::operation(t!("engine.desktop.load_image"), error))?
                .is_some()
            {}
            Ok::<_, EngineError>(())
        };
        timeout(DATA_TIMEOUT, load)
            .await
            .map_err(|_| EngineError::Timeout {
                action: t!("engine.desktop.load_image").into_owned(),
                seconds: DATA_TIMEOUT.as_secs(),
            })??;
        tokio::fs::remove_file(&archive).await.map_err(|error| {
            EngineError::operation(t!("engine.desktop.cleanup_temp_image_archive"), error)
        })?;
        // The source tag could have moved after planning; never create from a different image.
        match self.target_image_matches(image).await {
            Ok(true) => Ok(()),
            Ok(false) | Err(_) => Err(EngineError::operation(
                t!("engine.desktop.load_image"),
                t!(
                    "engine.desktop.image_verify_failed",
                    image = image.reference
                ),
            )),
        }
    }
}

/// The image a source container was created from, addressed by a tag that
/// still points at exactly that image in the source engine.
struct SourceImage {
    reference: String,
    /// Uncompressed layer digests; identical across classic and containerd image stores.
    layers: Vec<String>,
}

fn image_layers(image: &ImageInspect) -> Vec<String> {
    image
        .root_fs
        .as_ref()
        .and_then(|root_fs| root_fs.layers.clone())
        .unwrap_or_default()
}

/// Everything that makes a scanned container unimportable, without touching the target.
async fn scan_blocker(
    source: &DockerEngine,
    inspect: &ContainerInspectResponse,
) -> Result<(), EngineError> {
    validate_source(inspect)?;
    let bind_mounts = mounts::bind_mounts(inspect)?;
    mounts::check_bind_paths(&bind_mounts).await?;
    networks::inspect_networks(source, inspect).await?;
    source_image_plan(source, inspect).await?;
    Ok(())
}

async fn source_image_plan(
    source: &DockerEngine,
    inspect: &ContainerInspectResponse,
) -> Result<SourceImage, EngineError> {
    let configured = inspect
        .config
        .as_ref()
        .and_then(|config| config.image.as_deref())
        .unwrap_or_default();
    // Inspect by the container's image ID, not its name: the name may since
    // have been re-pulled or re-tagged to a different image.
    let id = inspect.image.as_deref().unwrap_or_default();
    let image = with_timeout(
        &t!("engine.desktop.read_source_image"),
        REQUEST_TIMEOUT,
        source.client.inspect_image(id),
    )
    .await?;
    let reference =
        pick_image_reference(configured, image.repo_tags.as_deref().unwrap_or_default())
            .ok_or_else(|| {
                EngineError::operation(
                    t!("engine.desktop.import_image"),
                    t!("engine.desktop.image_untagged", image = configured),
                )
            })?;
    Ok(SourceImage {
        reference,
        layers: image_layers(&image),
    })
}

/// Picks a `repo:tag` that currently names the container's image: the
/// configured reference when it still matches, otherwise the first other tag.
fn pick_image_reference(configured: &str, repo_tags: &[String]) -> Option<String> {
    let wanted = familiar_reference(configured);
    let mut tags: Vec<&String> = repo_tags
        .iter()
        .filter(|tag| familiar_reference(tag).is_some())
        .collect();
    tags.sort();
    tags.iter()
        .find(|tag| wanted.is_some() && familiar_reference(tag) == wanted)
        .or_else(|| tags.first())
        .map(|tag| (*tag).clone())
}

/// Normalizes `docker.io/library/nginx` and `nginx` to `nginx:latest` for
/// comparison. Digests, raw IDs and `<none>` tags have no usable form.
fn familiar_reference(reference: &str) -> Option<String> {
    if reference.contains("<none>") {
        return None;
    }
    let image = crate::container::ImageTagReference::parse(reference);
    let tag = image.default_tag()?;
    let mut repository = image.repository.as_str();
    for prefix in ["docker.io/", "index.docker.io/"] {
        repository = repository.strip_prefix(prefix).unwrap_or(repository);
    }
    if let Some(official) = repository
        .strip_prefix("library/")
        .filter(|name| !name.contains('/'))
    {
        repository = official;
    }
    (!repository.is_empty()).then(|| format!("{repository}:{tag}"))
}

#[cfg(any(windows, test))]
fn verify_rancher_identity(pipe_id: Option<&str>, wsl_id: &str) -> Result<(), EngineError> {
    let wsl_id = wsl_id.trim();
    if wsl_id.is_empty() || pipe_id != Some(wsl_id) {
        return Err(EngineError::operation(
            t!("engine.desktop.verify_rancher_identity"),
            t!("engine.desktop.rancher_identity_mismatch"),
        ));
    }
    Ok(())
}

fn validate_source(inspect: &ContainerInspectResponse) -> Result<(), EngineError> {
    let reject = |message| {
        Err(EngineError::operation(
            t!("engine.desktop.import_source_container"),
            message,
        ))
    };
    let state = inspect.state.as_ref();
    if state.is_none_or(|state| {
        state.running != Some(false)
            || state.paused.unwrap_or(false)
            || state.restarting.unwrap_or(false)
    }) {
        return reject(t!("engine.desktop.stop_source_first"));
    }
    if inspect
        .platform
        .as_deref()
        .is_some_and(|platform| platform != "linux")
    {
        return reject(t!("engine.desktop.linux_only"));
    }
    if inspect.config.is_none() {
        return reject(t!("engine.desktop.missing_container_config"));
    }
    for mount in inspect.mounts.as_deref().unwrap_or_default() {
        match mount.typ.as_deref() {
            Some("volume")
                if mount.name.as_deref().is_some_and(|name| !name.is_empty())
                    && mount
                        .destination
                        .as_deref()
                        .is_some_and(|path| path.starts_with('/')) => {}
            Some("tmpfs" | "bind") => {}
            _ => return reject(t!("engine.desktop.unsupported_mounts")),
        }
    }
    if let Some(host) = &inspect.host_config {
        if host.mounts.as_ref().is_some_and(|mounts| {
            mounts.iter().any(|mount| {
                !matches!(
                    mount.typ,
                    Some(MountType::VOLUME | MountType::TMPFS | MountType::BIND)
                )
            })
        }) {
            return reject(t!("engine.desktop.unsupported_mounts"));
        }
        // Bind mounts are planned separately from Docker's resolved mount list;
        // volume declarations are copied through the shared-volume path below.
        if host
            .network_mode
            .as_deref()
            .is_some_and(|mode| mode.starts_with("container:"))
            || host.links.as_ref().is_some_and(|links| !links.is_empty())
            || host
                .volumes_from
                .as_ref()
                .is_some_and(|volumes| !volumes.is_empty())
            || [&host.ipc_mode, &host.pid_mode, &host.uts_mode]
                .iter()
                .any(|mode| {
                    mode.as_deref()
                        .is_some_and(|mode| mode.starts_with("container:"))
                })
        {
            return reject(t!("engine.desktop.custom_network_deps"));
        }
        if host
            .devices
            .as_ref()
            .is_some_and(|devices| !devices.is_empty())
        {
            return reject(t!("engine.desktop.host_devices"));
        }
        if host.mounts.as_ref().is_some_and(|mounts| {
            mounts.iter().any(|mount| {
                mount.volume_options.as_ref().is_some_and(|options| {
                    options
                        .subpath
                        .as_deref()
                        .is_some_and(|path| !path.is_empty())
                })
            })
        }) {
            return reject(t!("engine.desktop.volume_subpath"));
        }
    }
    Ok(())
}

fn create_body(
    inspect: &ContainerInspectResponse,
    image: &str,
) -> Result<ContainerCreateBody, EngineError> {
    validate_source(inspect)?;
    // Docker's Config and create request share wire field names, including healthcheck and stop signal.
    let config = serde_json::to_value(inspect.config.as_ref().unwrap()).map_err(|error| {
        EngineError::operation(t!("engine.desktop.convert_container_config"), error)
    })?;
    let mut body: ContainerCreateBody = serde_json::from_value(config).map_err(|error| {
        EngineError::operation(t!("engine.desktop.convert_container_config"), error)
    })?;
    body.image = Some(image.into());
    if let Some(labels) = body.labels.as_mut() {
        // Preserve Compose's ownership marker, but force a later `compose up`
        // to reconcile the imported runtime configuration instead of reusing it.
        if labels.contains_key("com.docker.compose.config-hash") {
            labels.insert(
                "com.docker.compose.config-hash".into(),
                "rusker-import".into(),
            );
        }
        labels.remove("com.docker.compose.image");
    }
    let mut host = inspect.host_config.clone().unwrap_or_default();
    host.binds = None;
    host.mounts = host.mounts.take().map(|mounts| {
        mounts
            .into_iter()
            .filter(|mount| mount.typ == Some(MountType::TMPFS))
            .collect()
    });
    host.container_id_file = None;
    body.host_config = Some(host);
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn inspect(value: serde_json::Value) -> ContainerInspectResponse {
        serde_json::from_value(value).unwrap()
    }

    async fn mock_engine(
        responses: Vec<(&'static str, u16, String)>,
    ) -> (DockerEngine, tokio::task::JoinHandle<Vec<String>>) {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (path, status, body) in responses {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                loop {
                    let mut buffer = [0; 4096];
                    let read = socket.read(&mut buffer).await.unwrap();
                    assert_ne!(read, 0);
                    request.extend_from_slice(&buffer[..read]);
                    let Some(end) = request.windows(4).position(|bytes| bytes == b"\r\n\r\n")
                    else {
                        continue;
                    };
                    let headers = String::from_utf8_lossy(&request[..end]).to_ascii_lowercase();
                    if headers.contains("transfer-encoding: chunked") {
                        if request.ends_with(b"0\r\n\r\n") {
                            break;
                        }
                    } else {
                        let length: usize = headers
                            .lines()
                            .find_map(|line| line.strip_prefix("content-length:"))
                            .map(|length| length.trim().parse().unwrap())
                            .unwrap_or(0);
                        if request.len() >= end + 4 + length {
                            break;
                        }
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                assert!(request.lines().next().unwrap().contains(path), "{request}");
                requests.push(request);
                let response = format!("HTTP/1.1 {status} OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                socket.write_all(response.as_bytes()).await.unwrap();
            }
            requests
        });
        (
            DockerEngine {
                client: Docker::connect_with_http(
                    &format!("http://{address}"),
                    15,
                    bollard::API_DEFAULT_VERSION,
                )
                .unwrap(),
                managed_wsl: true,
            },
            task,
        )
    }

    fn source_image_json() -> String {
        json!({"Id":"sha256:old","RepoTags":["old:latest"],"RootFS":{"Type":"layers","Layers":["sha256:layer"]}}).to_string()
    }

    fn not_found() -> String {
        json!({"message":"not found"}).to_string()
    }

    #[test]
    fn picks_the_configured_tag_when_it_still_names_the_image() {
        let tags = |values: &[&str]| values.iter().map(|tag| tag.to_string()).collect::<Vec<_>>();
        for (configured, repo_tags, expected) in [
            ("nginx", tags(&["nginx:latest"]), Some("nginx:latest")),
            (
                "docker.io/library/nginx:1.27",
                tags(&["nginx:1.27"]),
                Some("nginx:1.27"),
            ),
            (
                "registry:5000/team/app",
                tags(&["registry:5000/team/app:latest"]),
                Some("registry:5000/team/app:latest"),
            ),
            (
                "app:v1",
                tags(&["zeta:1", "app:v1", "alpha:2"]),
                Some("app:v1"),
            ),
            // The configured tag moved to a newer image; another tag still names this one.
            ("app:latest", tags(&["app:v1", "app:old"]), Some("app:old")),
            (
                &format!("nginx@sha256:{}", "a".repeat(64)),
                tags(&["nginx:1.27"]),
                Some("nginx:1.27"),
            ),
            ("app", tags(&["<none>:<none>"]), None),
            ("app", Vec::new(), None),
        ] {
            assert_eq!(
                pick_image_reference(configured, &repo_tags).as_deref(),
                expected,
                "{configured} {repo_tags:?}"
            );
        }
    }

    #[tokio::test]
    async fn copies_original_image_and_recreates_stopped_container_without_mutating_source() {
        let config = json!({"Name":"/example","Image":"sha256:old","State":{"Running":false},"Config":{"Image":"old","Cmd":["sleep","30"],"Env":["SECRET=example"]},"HostConfig":{"NetworkMode":"bridge"}}).to_string();
        let (source, source_task) = mock_engine(vec![
            ("/containers/source/json", 200, config.clone()),
            ("/images/sha256:old/json", 200, source_image_json()),
            ("/images/get?", 200, "image-stream".into()),
            ("/containers/source/json", 200, config),
        ])
        .await;
        let (target, target_task) = mock_engine(vec![
            ("/containers/example/json", 404, not_found()),
            ("/images/old:latest/json", 404, not_found()),
            (
                "/images/load?",
                200,
                "{\"stream\":\"Loaded image: old:latest\\n\"}\n".into(),
            ),
            ("/images/old:latest/json", 200, source_image_json()),
            (
                "/containers/create?name=example",
                201,
                json!({"Id":"new-container","Warnings":[]}).to_string(),
            ),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (progress, _) = watch::channel(DesktopImportProgress::default());
        let mut imported_image = None;
        let result = timeout(
            Duration::from_secs(5),
            target.import_desktop_container(
                &source,
                "source",
                &mut imported_image,
                &mut false,
                "test",
                scratch.path(),
                &mut HashMap::new(),
                &mut Vec::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &progress,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.label.contains("example"));
        assert_eq!(imported_image.as_deref(), Some("old:latest"));
        let requests = target_task.await.unwrap();
        assert!(requests[2].starts_with("POST "));
        assert!(requests[2].contains("image-stream"));
        assert!(requests[4].contains("SECRET=example"));
        assert!(requests[4].contains("\"Image\":\"old:latest\""));
        assert!(requests[4].contains("\"com.rusker.desktop.import.batch\":\"test\""));
        let requests = source_task.await.unwrap();
        assert!(requests[2].contains("names=old%3Alatest"));
        assert!(requests.iter().all(|request| request.starts_with("GET ")));
        assert!(!requests.iter().any(|request| request.contains("/export")));
        assert!(!scratch.path().join("image.tar").exists());
    }

    #[tokio::test]
    async fn reuses_an_identical_target_image_without_copying() {
        let config = json!({"Name":"/example","Image":"sha256:old","State":{"Running":false},"Config":{"Image":"old"}}).to_string();
        let (source, source_task) = mock_engine(vec![
            ("/containers/source/json", 200, config.clone()),
            ("/images/sha256:old/json", 200, source_image_json()),
            ("/containers/source/json", 200, config),
        ])
        .await;
        let (target, target_task) = mock_engine(vec![
            ("/containers/example/json", 404, not_found()),
            // Different ID (e.g. containerd vs classic store) but the same layers.
            (
                "/images/old:latest/json",
                200,
                json!({"Id":"sha256:other-store-id","RootFS":{"Type":"layers","Layers":["sha256:layer"]}}).to_string(),
            ),
            (
                "/containers/create?name=example",
                201,
                json!({"Id":"new-container","Warnings":[]}).to_string(),
            ),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (progress, _) = watch::channel(DesktopImportProgress::default());
        let mut imported_image = None;
        timeout(
            Duration::from_secs(5),
            target.import_desktop_container(
                &source,
                "source",
                &mut imported_image,
                &mut false,
                "test",
                scratch.path(),
                &mut HashMap::new(),
                &mut Vec::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &progress,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(imported_image.is_none());
        assert_eq!(source_task.await.unwrap().len(), 3);
        assert_eq!(target_task.await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn refuses_to_overwrite_a_different_target_image_with_the_same_tag() {
        let config = json!({"Name":"/example","Image":"sha256:old","State":{"Running":false},"Config":{"Image":"old"}}).to_string();
        let (source, source_task) = mock_engine(vec![
            ("/containers/source/json", 200, config),
            ("/images/sha256:old/json", 200, source_image_json()),
        ])
        .await;
        let (target, target_task) = mock_engine(vec![
            ("/containers/example/json", 404, not_found()),
            (
                "/images/old:latest/json",
                200,
                json!({"Id":"sha256:new","RootFS":{"Type":"layers","Layers":["sha256:changed"]}})
                    .to_string(),
            ),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (progress, _) = watch::channel(DesktopImportProgress::default());
        let error = timeout(
            Duration::from_secs(5),
            target.import_desktop_container(
                &source,
                "source",
                &mut None,
                &mut false,
                "test",
                scratch.path(),
                &mut HashMap::new(),
                &mut Vec::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &progress,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("old:latest"), "{error}");
        assert_eq!(source_task.await.unwrap().len(), 2);
        assert_eq!(target_task.await.unwrap().len(), 2);
    }

    #[tokio::test]
    async fn copies_volume_data_and_preserves_compose_volume_name() {
        let config = json!({"Name":"/with-volume","Image":"sha256:old","State":{"Running":false},"Config":{"Image":"old","Cmd":["true"],"Volumes":{"/data":{}}},"Mounts":[{"Type":"volume","Name":"data","Destination":"/data","RW":false}]}).to_string();
        let source_volume = json!({"Name":"data","Driver":"local","Mountpoint":"/volumes/data","Labels":{},"Options":{},"Scope":"local"}).to_string();
        let (source, source_task) = mock_engine(vec![
            ("/containers/source/json", 200, config.clone()),
            ("/images/sha256:old/json", 200, source_image_json()),
            ("/images/get?", 200, "image-stream".into()),
            ("/containers/json?", 200, "[]".into()),
            ("/volumes/data", 200, source_volume.clone()),
            ("/images/busybox:1.37/json", 200, "{}".into()),
            (
                "/containers/create",
                201,
                json!({"Id":"source-helper","Warnings":[]}).to_string(),
            ),
            (
                "/containers/source-helper/archive?",
                200,
                "volume-stream".into(),
            ),
            ("/containers/source-helper?", 204, String::new()),
            ("/containers/source/json", 200, config),
            ("/containers/json?", 200, "[]".into()),
        ])
        .await;
        let (target, target_task) = mock_engine(vec![
            ("/containers/with-volume/json", 404, not_found()),
            ("/images/old:latest/json", 404, not_found()),
            ("/images/load?", 200, "{\"stream\":\"Loaded\"}\n".into()),
            ("/images/old:latest/json", 200, source_image_json()),
            ("/volumes/data", 404, not_found()),
            (
                "/volumes/create",
                201,
                json!({"Name":"data","Driver":"local","Mountpoint":"/volumes/data","Labels":{"com.rusker.desktop.import.batch":"test"},"Options":{},"Scope":"local"}).to_string(),
            ),
            (
                "/volumes/data",
                200,
                json!({"Name":"data","Driver":"local","Mountpoint":"/volumes/data","Labels":{"com.rusker.desktop.import.batch":"test"},"Options":{},"Scope":"local"}).to_string(),
            ),
            ("/images/busybox:1.37/json", 200, "{}".into()),
            (
                "/containers/create",
                201,
                json!({"Id":"target-helper","Warnings":[]}).to_string(),
            ),
            ("/containers/target-helper/archive?", 200, String::new()),
            ("/containers/target-helper?", 204, String::new()),
            (
                "/containers/create?name=with-volume",
                201,
                json!({"Id":"new-container","Warnings":[]}).to_string(),
            ),
        ])
        .await;
        let scratch = tempfile::tempdir().unwrap();
        let (progress, _) = watch::channel(DesktopImportProgress::default());
        let mut volumes = HashMap::new();
        let mut created = Vec::new();
        let mut imported_networks = HashMap::new();
        let mut created_networks = HashMap::new();
        let mut network_users = HashMap::new();
        timeout(
            Duration::from_secs(5),
            target.import_desktop_container(
                &source,
                "source",
                &mut None,
                &mut false,
                "test",
                scratch.path(),
                &mut volumes,
                &mut created,
                &mut imported_networks,
                &mut created_networks,
                &mut network_users,
                &progress,
            ),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(created.len(), 1);
        assert_eq!(volumes["data"], "data");
        let requests = target_task.await.unwrap();
        assert!(requests[9].starts_with("PUT "));
        assert!(requests[9].contains("volume-stream"));
        let body = requests[11].split("\r\n\r\n").nth(1).unwrap();
        let body: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["Image"], "old:latest");
        assert_eq!(body["HostConfig"]["Mounts"][0]["Source"], "data");
        assert_eq!(body["HostConfig"]["Mounts"][0]["ReadOnly"], true);
        let requests = source_task.await.unwrap();
        assert!(requests[6].contains("\"ReadOnly\":true"));
        assert!(!requests.iter().any(|request| request.contains("/start")));
    }

    #[tokio::test]
    async fn name_conflict_does_not_export_or_overwrite_anything() {
        let config = json!({"Name":"/existing","State":{"Running":false},"Config":{"Image":"old"}})
            .to_string();
        let (source, source_task) =
            mock_engine(vec![("/containers/source/json", 200, config)]).await;
        let (target, target_task) =
            mock_engine(vec![("/containers/existing/json", 200, "{}".into())]).await;
        let scratch = tempfile::tempdir().unwrap();
        let (progress, _) = watch::channel(DesktopImportProgress::default());
        let error = timeout(
            Duration::from_secs(5),
            target.import_desktop_container(
                &source,
                "source",
                &mut None,
                &mut false,
                "test",
                scratch.path(),
                &mut HashMap::new(),
                &mut Vec::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &mut HashMap::new(),
                &progress,
            ),
        )
        .await
        .unwrap()
        .unwrap_err();
        assert!(error.to_string().contains("already exists"));
        assert_eq!(source_task.await.unwrap().len(), 1);
        assert_eq!(target_task.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refuses_volume_shared_with_a_running_source_container() {
        let (source, task) = mock_engine(vec![(
            "/containers/json?",
            200,
            json!([{"Id":"other","State":"running"}]).to_string(),
        )])
        .await;
        let error = source.ensure_volume_quiet("shared-data").await.unwrap_err();
        assert!(error.to_string().contains("shared-data"));
        assert!(error.to_string().contains("stop all of them first"));
        assert_eq!(task.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn refuses_an_unmanaged_destination_before_connecting_to_desktop() {
        let (mut target, task) = mock_engine(Vec::new()).await;
        target.managed_wsl = false;
        let (progress, _) = watch::channel(DesktopImportProgress::default());
        let error = target
            .import_desktop_containers(
                DesktopImportSource::DockerDesktop,
                vec!["source".into()],
                progress,
            )
            .await
            .unwrap_err();
        assert!(error.to_string().contains("managed engine"));
        assert!(task.await.unwrap().is_empty());
    }

    #[test]
    fn desktop_sources_use_explicit_endpoints() {
        assert_eq!(
            DesktopImportSource::default(),
            DesktopImportSource::DockerDesktop
        );
        assert_eq!(
            DesktopImportSource::DockerDesktop.pipe(),
            "npipe:////./pipe/dockerDesktopLinuxEngine"
        );
        assert_eq!(
            DesktopImportSource::RancherDesktop.pipe(),
            "npipe:////./pipe/docker_engine"
        );
        assert!(DesktopImportSource::RancherDesktop
            .connection_hint()
            .contains("containerd"));
    }

    #[test]
    fn rancher_requires_matching_nonempty_daemon_ids() {
        assert!(verify_rancher_identity(Some("rancher-id"), "rancher-id\n").is_ok());
        for (pipe, wsl) in [
            (Some("docker-desktop-id"), "rancher-id"),
            (None, "rancher-id"),
            (Some(""), ""),
            (Some("rancher-id"), ""),
        ] {
            assert!(verify_rancher_identity(pipe, wsl).is_err());
        }
    }

    #[test]
    fn preserves_config_but_replaces_image_and_host_mounts() {
        let source = inspect(
            json!({"State":{"Running":false},"Platform":"linux","Config":{"Image":"old","Cmd":["sleep","30"],"Entrypoint":["sh"],"Env":["A=b"],"User":"1000","WorkingDir":"/data","ExposedPorts":{"80/tcp":{}},"Labels":{"app":"test","com.docker.compose.project":"shop","com.docker.compose.service":"web","com.docker.compose.image":"source-image","com.docker.compose.config-hash":"stale-hash"}},"HostConfig":{"Binds":["data:/data"],"PortBindings":{"80/tcp":[{"HostPort":"8080"}]},"Memory":1024},"Mounts":[{"Type":"volume","Name":"data","Destination":"/data"}]}),
        );
        let body = create_body(&source, "new:latest").unwrap();
        assert_eq!(body.image.as_deref(), Some("new:latest"));
        assert_eq!(body.cmd.unwrap(), ["sleep", "30"]);
        assert_eq!(body.env.unwrap(), ["A=b"]);
        assert_eq!(body.user.as_deref(), Some("1000"));
        assert_eq!(body.exposed_ports.unwrap(), ["80/tcp"]);
        let labels = body.labels.unwrap();
        assert_eq!(
            labels
                .get(crate::model::COMPOSE_PROJECT_LABEL)
                .map(String::as_str),
            Some("shop")
        );
        assert_eq!(
            labels
                .get(crate::model::COMPOSE_SERVICE_LABEL)
                .map(String::as_str),
            Some("web")
        );
        assert!(!labels.contains_key("com.docker.compose.image"));
        assert_eq!(
            labels
                .get("com.docker.compose.config-hash")
                .map(String::as_str),
            Some("rusker-import")
        );
        let host = body.host_config.unwrap();
        assert!(host.binds.is_none());
        assert_eq!(host.memory, Some(1024));
        assert_eq!(
            host.port_bindings.unwrap()["80/tcp"].as_ref().unwrap()[0]
                .host_port
                .as_deref(),
            Some("8080")
        );
    }

    #[test]
    fn rejects_running_container_namespace_and_unsupported_mounts() {
        for extra in [
            json!({"State":{"Running":true}}),
            json!({"HostConfig":{"NetworkMode":"container:other"}}),
            json!({"HostConfig":{"IpcMode":"container:other"}}),
            json!({"Mounts":[{"Type":"volume","Name":"data"}]}),
            json!({"Platform":"windows"}),
        ] {
            let mut value = json!({"State":{"Running":false},"Config":{"Image":"alpine"}});
            value
                .as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            assert!(validate_source(&inspect(value.clone())).is_err(), "{value}");
        }
    }

    #[test]
    fn compose_members_run_back_to_back_in_first_seen_order() {
        let projects = HashMap::from([
            ("web".to_string(), "shop".to_string()),
            ("db".to_string(), "shop".to_string()),
            ("api".to_string(), "blog".to_string()),
        ]);
        let ids = ["web", "solo", "api", "db", "other"]
            .map(String::from)
            .to_vec();
        assert_eq!(
            group_by_project(ids, &projects),
            ["web", "db", "solo", "api", "other"]
        );
    }

    fn imported(name: &str) -> ImportedContainer {
        ImportedContainer {
            label: format!("{name} (new)"),
            name: name.into(),
            id: format!("{name}-id"),
            networks: vec!["net".into()],
            volumes: vec!["data".into()],
        }
    }

    fn shared_resources() -> BatchResources {
        BatchResources {
            volumes: HashMap::from([("data".into(), "data".into())]),
            volume_users: HashMap::from([("data".into(), 1)]),
            imported_networks: HashMap::from([("net".into(), "target-net".into())]),
            created_networks: HashMap::from([("net".into(), "target-net".into())]),
            network_users: HashMap::from([("net".into(), 1)]),
        }
    }

    #[tokio::test]
    async fn failed_project_removes_its_imported_members_and_their_resources() {
        let (target, target_task) = mock_engine(vec![
            ("/containers/web-id?", 204, String::new()),
            ("/volumes/data", 204, String::new()),
            // Still used by a container outside the project: kept, no complaint.
            (
                "/images/web:latest",
                409,
                json!({"message":"image is in use"}).to_string(),
            ),
            ("/networks/target-net", 204, String::new()),
        ])
        .await;
        let mut resources = shared_resources();
        let mut report = DesktopImportReport {
            imported: vec!["web (new)".into(), "solo (new)".into()],
            failures: Vec::new(),
        };
        let mut detail = String::new();
        let notes = timeout(Duration::from_secs(5), async {
            let notes = target
                .roll_back_project(
                    "shop",
                    vec![(imported("web"), Some("web:latest".into()))],
                    &mut resources,
                    &mut report,
                    &mut detail,
                )
                .await;
            target
                .remove_unused_networks(&mut resources, &mut detail)
                .await;
            notes
        })
        .await
        .unwrap();
        assert_eq!(report.imported, ["solo (new)"]);
        assert_eq!(notes.len(), 1);
        assert!(notes[0].contains("web"), "{notes:?}");
        assert!(detail.is_empty(), "{detail}");
        assert!(resources.volumes.is_empty());
        assert!(resources.created_networks.is_empty());
        let requests = target_task.await.unwrap();
        assert!(requests
            .iter()
            .all(|request| request.starts_with("DELETE ")));
        // Volumes are kept on container removal; they go only once unused.
        assert!(requests[0].contains("v=false"), "{}", requests[0]);
    }

    #[tokio::test]
    async fn member_that_cannot_be_removed_keeps_what_it_uses() {
        let (target, target_task) = mock_engine(vec![(
            "/containers/web-id?",
            500,
            json!({"message":"busy"}).to_string(),
        )])
        .await;
        let mut resources = shared_resources();
        let mut report = DesktopImportReport {
            imported: vec!["web (new)".into()],
            failures: Vec::new(),
        };
        let mut detail = String::new();
        let notes = timeout(Duration::from_secs(5), async {
            let notes = target
                .roll_back_project(
                    "shop",
                    vec![(imported("web"), Some("web:latest".into()))],
                    &mut resources,
                    &mut report,
                    &mut detail,
                )
                .await;
            // Its network is still in use, so nothing is removed here either.
            target
                .remove_unused_networks(&mut resources, &mut detail)
                .await;
            notes
        })
        .await
        .unwrap();
        assert_eq!(report.imported, ["web (new)"]);
        assert_eq!(notes.len(), 1);
        assert_eq!(resources.volumes.len(), 1);
        assert_eq!(resources.created_networks.len(), 1);
        assert_eq!(target_task.await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn copied_image_cleanup_ignores_missing_images() {
        let (target, target_task) =
            mock_engine(vec![("/images/old:latest", 404, not_found())]).await;
        let mut detail = String::new();
        timeout(
            Duration::from_secs(5),
            target.remove_copied_image("old:latest", &mut detail),
        )
        .await
        .unwrap();
        assert!(detail.is_empty(), "{detail}");
        assert!(target_task.await.unwrap()[0].starts_with("DELETE "));
    }
}

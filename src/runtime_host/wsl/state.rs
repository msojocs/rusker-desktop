//! Shared state types for the managed WSL2 runtime host: snapshots,
//! Resource Saver, automatic recovery tracking, supervisor session handle, and
//! proxy error status.

use std::{
    collections::BTreeMap,
    path::PathBuf,
    sync::{
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, MutexGuard,
    },
    time::Duration,
};

use tokio::process::Child;

use crate::settings::ResourceSaverSettings;

#[derive(Clone, Debug, Default)]
pub struct NvidiaGpuStatus {
    pub available: bool,
    pub name: Option<String>,
    pub detail: String,
}

#[derive(Clone, Debug)]
pub struct WslDistribution {
    pub name: String,
    pub state: String,
    pub is_default: bool,
    pub integration_enabled: bool,
}

/// Automatic restart of an engine that went away unexpectedly, like Docker
/// Desktop restarting its WSL distribution after `wsl --shutdown`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum EngineRecovery {
    #[default]
    Idle,
    /// The session ended unexpectedly and is being restarted.
    Restarting { attempt: u32 },
    /// Gave up after repeated failures; a manual start is needed.
    Failed(String),
}

#[derive(Default)]
pub(crate) struct RecoveryStatus {
    /// The state, and how many recoveries have succeeded so far (the app
    /// reconnects when it changes).
    state: Mutex<(EngineRecovery, u64)>,
    on_change: Mutex<Option<Arc<tokio::sync::watch::Sender<u64>>>>,
}

impl RecoveryStatus {
    pub(super) fn with_notifier(notifier: Arc<tokio::sync::watch::Sender<u64>>) -> Self {
        Self {
            on_change: Mutex::new(Some(notifier)),
            ..Self::default()
        }
    }

    fn notify(&self) {
        if let Some(tx) = self
            .on_change
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            tx.send_modify(|version| *version = version.wrapping_add(1));
        }
    }

    pub(crate) fn get(&self) -> (EngineRecovery, u64) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    pub(super) fn set(&self, recovery: EngineRecovery) {
        if let EngineRecovery::Failed(message) = &recovery {
            crate::diagnostics::log_error("runtime_host.recovery", message);
        }
        let changed = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let changed = state.0 != recovery;
            state.0 = recovery;
            changed
        };
        if changed {
            self.notify();
        }
    }

    pub(super) fn recovered(&self) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.0 = EngineRecovery::Idle;
            state.1 += 1;
        }
        self.notify();
    }

    /// A successful (manual) start ends a failed recovery.
    pub(super) fn clear_failure(&self) {
        let changed = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(state.0, EngineRecovery::Failed(_)) {
                state.0 = EngineRecovery::Idle;
                true
            } else {
                false
            }
        };
        if changed {
            self.notify();
        }
    }
}

#[derive(Clone, Debug)]
pub struct RuntimeHostSnapshot {
    pub supported: bool,
    pub installed: bool,
    pub running: bool,
    pub engine_ready: bool,
    pub gpu: NvidiaGpuStatus,
    pub distributions: Vec<WslDistribution>,
    pub warnings: Vec<String>,
    /// The engine is paused in its live WSL session and resumes on the next
    /// Windows client connection.
    pub resource_saver_active: bool,
    /// Directory holding the managed distribution's `ext4.vhdx`.
    pub disk_location: Option<PathBuf>,
}

// `supported` is only `true` on Windows; elsewhere every field is the type
// default and clippy would suggest deriving.
#[cfg_attr(not(windows), allow(clippy::derivable_impls))]
impl Default for RuntimeHostSnapshot {
    fn default() -> Self {
        Self {
            supported: cfg!(windows),
            installed: false,
            running: false,
            engine_ready: false,
            gpu: NvidiaGpuStatus::default(),
            distributions: Vec::new(),
            warnings: Vec::new(),
            resource_saver_active: false,
            disk_location: None,
        }
    }
}

/// Resource Saver configuration and live state, shared between the idle
/// monitor, the named pipe proxy (which wakes the engine) and the UI.
pub(crate) struct ResourceSaver {
    enabled: AtomicBool,
    threshold_secs: AtomicU64,
    active: AtomicBool,
    integrations_enabled: AtomicBool,
    connections: AtomicUsize,
    on_change: Mutex<Option<Arc<tokio::sync::watch::Sender<u64>>>>,
}

impl Default for ResourceSaver {
    fn default() -> Self {
        let defaults = ResourceSaverSettings::default();
        Self {
            // Off until the app pushes the saved settings.
            enabled: AtomicBool::new(false),
            threshold_secs: AtomicU64::new(defaults.threshold_secs),
            active: AtomicBool::new(false),
            integrations_enabled: AtomicBool::new(false),
            connections: AtomicUsize::new(0),
            on_change: Mutex::new(None),
        }
    }
}

impl ResourceSaver {
    pub(super) fn with_notifier(notifier: Arc<tokio::sync::watch::Sender<u64>>) -> Self {
        Self {
            on_change: Mutex::new(Some(notifier)),
            ..Self::default()
        }
    }

    pub(crate) fn configure(&self, settings: &ResourceSaverSettings) {
        self.threshold_secs
            .store(settings.threshold_secs, Ordering::Relaxed);
        self.enabled.store(settings.enabled, Ordering::Relaxed);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    pub(crate) fn set_integrations(&self, integrations: &BTreeMap<String, bool>) {
        self.integrations_enabled.store(
            integrations.values().any(|enabled| *enabled),
            Ordering::SeqCst,
        );
    }

    pub(crate) fn can_pause(&self) -> bool {
        self.enabled() && !self.integrations_enabled.load(Ordering::SeqCst)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn threshold(&self) -> Duration {
        Duration::from_secs(self.threshold_secs.load(Ordering::Relaxed))
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::SeqCst)
    }

    pub(super) fn set_active(&self, active: bool) {
        if self.active.swap(active, Ordering::SeqCst) != active {
            if let Some(tx) = self
                .on_change
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
            {
                tx.send_modify(|version| *version = version.wrapping_add(1));
            }
        }
    }

    /// Open Windows pipe connections; any of them keeps the engine awake.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn connections(&self) -> usize {
        self.connections.load(Ordering::SeqCst)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn track_connection(self: &Arc<Self>) -> ConnectionGuard {
        self.connections.fetch_add(1, Ordering::SeqCst);
        ConnectionGuard(self.clone())
    }
}

pub(crate) struct ConnectionGuard(Arc<ResourceSaver>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.connections.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The backend-held `wsl.exe` session that runs dockerd and keeps the managed
/// distribution alive. Dropping the child kills `wsl.exe` (`kill_on_drop`).
#[derive(Default)]
pub(crate) struct EngineSession {
    child: Mutex<Option<Child>>,
}

impl EngineSession {
    fn guard(&self) -> MutexGuard<'_, Option<Child>> {
        self.child
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub(crate) fn is_running(&self) -> bool {
        let mut guard = self.guard();
        let alive = match guard.as_mut() {
            Some(child) => matches!(child.try_wait(), Ok(None)),
            None => false,
        };
        if !alive {
            *guard = None;
        }
        alive
    }

    pub(super) fn replace(&self, child: Child) {
        *self.guard() = Some(child);
    }

    pub(super) fn take(&self) -> Option<Child> {
        self.guard().take()
    }
}

/// Last error from the named pipe proxy, surfaced as a snapshot warning and
/// recorded in diagnostics so errors are not silently overwritten.
#[derive(Default)]
pub(crate) struct ProxyStatus {
    error: Mutex<Option<String>>,
}

impl ProxyStatus {
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn set_error(&self, message: String) {
        crate::diagnostics::log_error("runtime_host.pipe_proxy", &message);
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = Some(message);
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn clear(&self) {
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = None;
    }

    pub(super) fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

/// What saving the Engine proxy settings did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyApplyOutcome {
    /// Engine not running; the config is written before its next start.
    Deferred,
    /// `daemon.json` already matched.
    Unchanged,
    /// `daemon.json` updated and dockerd restarted.
    Restarted,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn status_notifier_pushes_on_saver_and_recovery_transitions() {
        let (tx, mut rx) = tokio::sync::watch::channel(0u64);
        let notifier = Arc::new(tx);
        let saver = ResourceSaver::with_notifier(notifier.clone());
        let recovery = RecoveryStatus::with_notifier(notifier);

        saver.set_active(true);
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), 1);

        // Idempotent write does not trigger a spurious wake-up.
        saver.set_active(true);
        assert!(!rx.has_changed().unwrap());

        recovery.set(EngineRecovery::Restarting { attempt: 1 });
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), 2);

        recovery.recovered();
        rx.changed().await.unwrap();
        assert_eq!(*rx.borrow_and_update(), 3);
        assert_eq!(recovery.get(), (EngineRecovery::Idle, 1));
    }
}

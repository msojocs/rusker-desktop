//! Container transparent proxy (eBPF), Windows side.
//!
//! While enabled and an engine session runs, one long-lived `wsl.exe`
//! session runs `rusker-vm-proxy --tproxy 23128` (the same embedded helper
//! as the Engine relay) in the managed distribution. The helper loads cgroup
//! eBPF programs that steer container DNS and TCP connections, answers
//! proxied names with fake IPs and relays proxied connections as
//! `CONNECT name:port` over the Engine relay with the containers profile,
//! so Windows applies the container proxy setting (see `engine_proxy` and
//! `http_proxy::Profile`). Details: `helpers/vm-proxy/src/tproxy/mod.rs`.
//!
//! Rules travel over the helper's stdin and apply to new connections at
//! once; disabling the proxy ends the session, and the kernel programs
//! detach with the helper process, for running containers too. The helper
//! reports every relayed connection on stdout (`open`/`up`/`stat`/`close`
//! lines); they feed the live connection list of the Container proxy page.

use std::{
    collections::{BTreeMap, VecDeque},
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc, Mutex,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use tokio::sync::watch;

use crate::{
    settings::{rule_title, RuleAction, TransparentProxySettings},
    tproxy_rules::Action,
};

/// Closed connections kept for the list.
const RECENT: usize = 200;
/// The helper reports byte counts only when they change: a connection
/// without a report for this long is idle.
const IDLE: std::time::Duration = std::time::Duration::from_secs(2);

/// Titles of the deciding rule and of the action, for the list.
fn labels(
    settings: &TransparentProxySettings,
    rule: Option<usize>,
    action: Action,
) -> (String, String) {
    let rule = match rule {
        Some(index) => settings
            .rules
            .get(index)
            .map(|rule| rule_title(rule, index))
            .unwrap_or_else(|| t!("settings.rule_untitled", number = index + 1).into_owned()),
        None => t!("container_proxy.default_rule").into_owned(),
    };
    let action = match action {
        Action::Direct => RuleAction::Direct.label(&settings.servers),
        Action::Block => RuleAction::Block.label(&settings.servers),
        Action::Proxy(id) => RuleAction::Proxy(id).label(&settings.servers),
    };
    (rule, action)
}

/// One connection relayed by the transparent proxy. Connections kept
/// direct in the kernel are not listed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxyConnection {
    pub id: u64,
    /// Source address inside the VM.
    pub source: String,
    /// Container name; empty when unknown.
    pub container: String,
    /// Domain name, or the address when none is known.
    pub host: String,
    pub port: u16,
    /// Index of the deciding rule; None: the default rule.
    pub rule: Option<usize>,
    pub action: Action,
    /// The rule's title and the action's text when the connection opened
    /// (rules and servers may change while it runs).
    pub rule_label: String,
    pub action_label: String,
    /// Unix seconds.
    pub started: i64,
    /// The upstream (target or proxy) accepted the connection.
    pub connected: bool,
    /// Unix seconds; None while open.
    pub closed: Option<i64>,
    pub sent: u64,
    pub received: u64,
    /// Bytes per second over the last report.
    pub send_rate: u64,
    pub receive_rate: u64,
    pub error: Option<String>,
}

/// Snapshot of the connection list, newest first.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ProxyConnections {
    pub active: Vec<ProxyConnection>,
    pub recent: Vec<ProxyConnection>,
    /// Totals of the current helper session, closed connections included.
    pub total_sent: u64,
    pub total_received: u64,
    pub total_connections: u64,
}

#[derive(Default)]
struct ConnectionTable {
    active: BTreeMap<u64, (ProxyConnection, Option<Instant>)>,
    recent: VecDeque<ProxyConnection>,
    closed_sent: u64,
    closed_received: u64,
    opened: u64,
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs() as i64)
}

impl ConnectionTable {
    /// Applies one event line from the helper; false if it is not one.
    fn apply(&mut self, line: &str, settings: &TransparentProxySettings) -> bool {
        let fields: Vec<&str> = line.split('\t').collect();
        let id = fields.get(1).and_then(|id| id.parse::<u64>().ok());
        match (fields.first().copied(), id) {
            (Some("open"), Some(id)) if fields.len() == 8 => {
                let Some(action) = Action::parse(fields[7]) else {
                    return false;
                };
                self.opened += 1;
                let rule = fields[6].parse().ok();
                let (rule_label, action_label) = labels(settings, rule, action);
                let connection = ProxyConnection {
                    id,
                    source: fields[2].to_string(),
                    container: fields[3].to_string(),
                    host: fields[4].to_string(),
                    port: fields[5].parse().unwrap_or(0),
                    rule,
                    action,
                    rule_label,
                    action_label,
                    started: now(),
                    connected: false,
                    closed: None,
                    sent: 0,
                    received: 0,
                    send_rate: 0,
                    receive_rate: 0,
                    error: None,
                };
                self.active.insert(id, (connection, None));
                true
            }
            (Some("up"), Some(id)) => {
                if let Some((connection, _)) = self.active.get_mut(&id) {
                    connection.connected = true;
                }
                true
            }
            (Some("stat"), Some(id)) if fields.len() == 4 => {
                if let Some((connection, at)) = self.active.get_mut(&id) {
                    let sent = fields[2].parse().unwrap_or(connection.sent);
                    let received = fields[3].parse().unwrap_or(connection.received);
                    // Reports come once a second while bytes flow; after an
                    // idle stretch only the last second counts.
                    let elapsed = at.map_or(1.0, |at| at.elapsed().as_secs_f64().clamp(0.2, 1.5));
                    connection.send_rate =
                        (sent.saturating_sub(connection.sent) as f64 / elapsed) as u64;
                    connection.receive_rate =
                        (received.saturating_sub(connection.received) as f64 / elapsed) as u64;
                    connection.sent = sent;
                    connection.received = received;
                    *at = Some(Instant::now());
                }
                true
            }
            (Some("close"), Some(id)) if fields.len() >= 4 => {
                if let Some((mut connection, _)) = self.active.remove(&id) {
                    connection.sent = fields[2].parse().unwrap_or(connection.sent);
                    connection.received = fields[3].parse().unwrap_or(connection.received);
                    connection.send_rate = 0;
                    connection.receive_rate = 0;
                    connection.closed = Some(now());
                    connection.error = fields
                        .get(4)
                        .map(|error| error.trim().to_string())
                        .filter(|error| !error.is_empty());
                    self.closed_sent += connection.sent;
                    self.closed_received += connection.received;
                    self.recent.push_front(connection);
                    self.recent.truncate(RECENT);
                }
                true
            }
            _ => false,
        }
    }

    /// A new helper session: its connection IDs start over.
    fn session_ended(&mut self) {
        let ended = now();
        let active = std::mem::take(&mut self.active);
        for (_, (mut connection, _)) in active.into_iter().rev() {
            connection.closed = Some(ended);
            connection.send_rate = 0;
            connection.receive_rate = 0;
            self.closed_sent += connection.sent;
            self.closed_received += connection.received;
            self.recent.push_front(connection);
        }
        self.recent.truncate(RECENT);
    }

    fn snapshot(&self) -> ProxyConnections {
        let active: Vec<ProxyConnection> = self
            .active
            .values()
            .rev()
            .map(|(connection, at)| {
                let mut connection = connection.clone();
                if at.is_none_or(|at| at.elapsed() > IDLE) {
                    connection.send_rate = 0;
                    connection.receive_rate = 0;
                }
                connection
            })
            .collect();
        ProxyConnections {
            total_sent: self.closed_sent + active.iter().map(|c| c.sent).sum::<u64>(),
            total_received: self.closed_received + active.iter().map(|c| c.received).sum::<u64>(),
            total_connections: self.opened,
            active,
            recent: self.recent.iter().cloned().collect(),
        }
    }
}

pub(crate) struct TransparentProxyState {
    settings: watch::Sender<TransparentProxySettings>,
    /// The helper reported `ready` for the current rules.
    active: AtomicBool,
    error: Mutex<Option<String>>,
    notifier: Arc<watch::Sender<u64>>,
    connections: Mutex<ConnectionTable>,
}

impl TransparentProxyState {
    pub(crate) fn with_notifier(notifier: Arc<watch::Sender<u64>>) -> Self {
        Self {
            settings: watch::channel(TransparentProxySettings::default()).0,
            active: AtomicBool::new(false),
            error: Mutex::new(None),
            notifier,
            connections: Mutex::default(),
        }
    }

    /// Takes effect immediately (new connections).
    pub(crate) fn configure(&self, settings: &TransparentProxySettings) {
        self.settings.send_if_modified(|current| {
            if current == settings {
                false
            } else {
                *current = settings.clone();
                true
            }
        });
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn subscribe(&self) -> watch::Receiver<TransparentProxySettings> {
        self.settings.subscribe()
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Relaxed)
    }

    pub(crate) fn connections(&self) -> ProxyConnections {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .snapshot()
    }

    /// Clears closed connections and the totals (not the open ones).
    pub(crate) fn clear_connections(&self) {
        let mut table = self.connections.lock().unwrap_or_else(|p| p.into_inner());
        table.recent.clear();
        table.closed_sent = 0;
        table.closed_received = 0;
        table.opened = table.active.len() as u64;
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn connection_event(&self, line: &str) -> bool {
        let settings = self.settings.borrow();
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .apply(line, &settings)
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn session_ended(&self) {
        self.connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .session_ended();
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn set_status(&self, active: bool, error: Option<String>) {
        let changed = {
            let mut current = self.error.lock().unwrap_or_else(|p| p.into_inner());
            let new_error = *current != error;
            if let Some(detail) = error.as_ref().filter(|_| new_error) {
                crate::diagnostics::log_error("runtime_host.transparent_proxy", detail);
            }
            let changed = new_error || self.active.load(Ordering::Relaxed) != active;
            *current = error;
            self.active.store(active, Ordering::Relaxed);
            changed
        };
        if changed {
            self.notifier
                .send_modify(|version| *version = version.wrapping_add(1));
        }
    }
}

#[cfg(windows)]
pub(super) use session::serve;

#[cfg(windows)]
mod session {
    use std::{
        process::Stdio,
        sync::Arc,
        time::{Duration, Instant},
    };

    use tokio::{
        io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
        process::{Child, ChildStdin},
        sync::watch,
        time::{sleep, timeout},
    };

    use super::TransparentProxyState;
    use crate::{
        runtime_host::{
            engine_proxy::{install_vm_proxy, ENGINE_PROXY_PORT},
            wsl::{managed_command, WslHost},
        },
        settings::TransparentProxySettings,
    };

    const POLL: Duration = Duration::from_secs(1);
    const RETRY: Duration = Duration::from_secs(5);
    const MAX_RETRY: Duration = Duration::from_secs(60);

    enum Event {
        /// A status line from the helper; None once its stdout closed.
        Line(Option<String>),
        /// The settings changed (false: the sender is gone).
        Settings(bool),
        Tick,
    }

    /// Keeps the helper running while enabled and an engine session lives.
    pub(in crate::runtime_host) async fn serve(host: Arc<WslHost>) {
        let state = host.transparent_proxy_state();
        let mut settings = state.subscribe();
        let mut retry = RETRY;
        loop {
            let enabled = settings.borrow_and_update().enabled;
            if !enabled || !host.session_running() {
                state.set_status(false, None);
                retry = RETRY;
                tokio::select! {
                    _ = settings.changed() => {}
                    _ = sleep(POLL) => {}
                }
                continue;
            }
            let started = Instant::now();
            if let Some(error) = run(&host, &state, &mut settings).await {
                state.set_status(false, Some(error));
                // A helper that cannot start (e.g. the kernel refuses the
                // programs) is retried less and less often; one that ran for
                // a while restarts quickly. Changed settings retry at once.
                if started.elapsed() > MAX_RETRY {
                    retry = RETRY;
                }
                tokio::select! {
                    _ = settings.changed() => {}
                    _ = sleep(retry) => {}
                }
                retry = (retry * 2).min(MAX_RETRY);
            }
        }
    }

    async fn send(stdin: &mut ChildStdin, settings: &TransparentProxySettings) -> bool {
        stdin
            .write_all(settings.helper_config().as_bytes())
            .await
            .is_ok()
            && stdin.flush().await.is_ok()
    }

    /// One helper session. Returns an error to show when it ended
    /// unexpectedly; None when disabled or the engine session ended.
    async fn run(
        host: &Arc<WslHost>,
        state: &Arc<TransparentProxyState>,
        settings: &mut watch::Receiver<TransparentProxySettings>,
    ) -> Option<String> {
        let path = match install_vm_proxy().await {
            Ok(path) => path,
            Err(error) => return Some(error),
        };
        let mut command = managed_command("root");
        command
            .arg(path)
            .arg("--tproxy")
            .arg(ENGINE_PROXY_PORT.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return Some(t!("runtime_host.error.tproxy_start", error = error).into_owned());
            }
        };
        let (Some(mut stdin), Some(stdout), Some(mut stderr)) =
            (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            return Some(t!("runtime_host.error.engine_proxy_stdio_unavailable").into_owned());
        };
        // Drained continuously so a chatty helper never blocks on it.
        let stderr_task = tokio::spawn(async move {
            let mut kept = Vec::new();
            let mut buffer = [0u8; 4096];
            while let Ok(read) = stderr.read(&mut buffer).await {
                if read == 0 {
                    break;
                }
                kept.extend_from_slice(&buffer[..read]);
                if kept.len() > 4096 {
                    kept.drain(..kept.len() - 4096);
                }
            }
            String::from_utf8_lossy(&kept).trim().to_string()
        });

        let current = settings.borrow_and_update().clone();
        let mut lines = BufReader::new(stdout).lines();
        let mut last_error = None;
        // Some(()): the helper went away; None: stopped on purpose.
        let outcome = if send(&mut stdin, &current).await {
            loop {
                // `next_line` and `changed` are cancel safe.
                let event = tokio::select! {
                    line = lines.next_line() => Event::Line(line.ok().flatten()),
                    changed = settings.changed() => Event::Settings(changed.is_ok()),
                    _ = sleep(POLL) => Event::Tick,
                };
                match event {
                    Event::Line(Some(line)) if line == "ready" => {
                        last_error = None;
                        state.set_status(true, None);
                    }
                    Event::Line(Some(line)) if state.connection_event(&line) => {}
                    Event::Line(Some(line)) => {
                        if let Some(detail) = line.strip_prefix("error ") {
                            let message = t!("runtime_host.error.tproxy_failed", detail = detail)
                                .into_owned();
                            last_error = Some(message.clone());
                            state.set_status(state.is_active(), Some(message));
                        }
                    }
                    Event::Line(None) => break Some(()),
                    Event::Settings(false) => break None,
                    Event::Settings(true) => {
                        let next = settings.borrow_and_update().clone();
                        if !next.enabled {
                            break None;
                        }
                        if !send(&mut stdin, &next).await {
                            break Some(());
                        }
                    }
                    Event::Tick => {
                        if !host.session_running() {
                            break None;
                        }
                    }
                }
            }
        } else {
            Some(())
        };

        drop(stdin);
        let stderr = finish(child, stderr_task).await;
        state.session_ended();
        if outcome.is_none() {
            state.set_status(false, None);
        }
        outcome.map(|()| {
            last_error.unwrap_or_else(|| {
                if stderr.is_empty() {
                    t!("runtime_host.error.tproxy_unexpected_exit").into_owned()
                } else {
                    t!("runtime_host.error.tproxy_exited", stderr = stderr).into_owned()
                }
            })
        })
    }

    async fn finish(mut child: Child, stderr: tokio::task::JoinHandle<String>) -> String {
        // Closing stdin makes the helper exit (and detach its programs); kill
        // it if it does not.
        if timeout(Duration::from_secs(2), child.wait()).await.is_err() {
            let _ = child.start_kill();
            let _ = child.wait().await;
        }
        timeout(Duration::from_secs(2), stderr)
            .await
            .ok()
            .and_then(Result::ok)
            .unwrap_or_default()
            .chars()
            .take(1024)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{ProxyRule, RuleAction};

    #[test]
    fn helper_config_lists_enabled_rules() {
        let settings = TransparentProxySettings {
            enabled: true,
            default_action: RuleAction::Block,
            rules: vec![
                ProxyRule {
                    targets: "*.example.com".into(),
                    action: RuleAction::Proxy(2),
                    ..ProxyRule::default()
                },
                ProxyRule {
                    enabled: false,
                    ..ProxyRule::default()
                },
                ProxyRule {
                    containers: "db".into(),
                    ports: "5432".into(),
                    ..ProxyRule::default()
                },
            ],
            ..TransparentProxySettings::default()
        };
        assert_eq!(
            settings.helper_config(),
            "default BLOCK\nrule 0\t\t*.example.com\t\tPROXY 2\nrule 2\tdb\t\t5432\tDIRECT\ncommit\n"
        );
    }

    #[test]
    fn connection_events_build_the_list() {
        let mut table = ConnectionTable::default();
        let settings = TransparentProxySettings {
            servers: vec![crate::settings::ProxyServer {
                id: 2,
                protocol: crate::settings::ProxyProtocol::Socks5,
                host: "127.0.0.1".into(),
                port: 1080,
                ..Default::default()
            }],
            rules: vec![ProxyRule {
                name: "Web".into(),
                ..ProxyRule::default()
            }],
            ..TransparentProxySettings::default()
        };
        assert!(table.apply(
            "open\t1\t172.17.0.2\tweb\texample.com\t443\t0\tPROXY 2",
            &settings
        ));
        assert!(table.apply("open\t2\t172.17.0.3\t\t1.2.3.4\t80\t-\tBLOCK", &settings));
        assert!(table.apply("up\t1", &settings));
        assert!(table.apply("stat\t1\t100\t2000", &settings));
        assert!(table.apply("close\t2\t0\t0\tblocked", &settings));
        assert!(!table.apply("ready", &settings));
        assert!(!table.apply("open\tx", &settings));
        let snapshot = table.snapshot();
        assert_eq!(snapshot.active.len(), 1);
        let web = &snapshot.active[0];
        assert_eq!(
            (
                web.container.as_str(),
                web.host.as_str(),
                web.port,
                web.rule
            ),
            ("web", "example.com", 443, Some(0))
        );
        assert_eq!(web.action, Action::Proxy(2));
        assert_eq!(web.rule_label, "Web");
        assert_eq!(web.action_label, "Proxy SOCKS5 127.0.0.1:1080");
        assert!(web.connected);
        assert_eq!((web.sent, web.received), (100, 2000));
        assert_eq!(snapshot.recent.len(), 1);
        assert_eq!(snapshot.recent[0].rule, None);
        assert_eq!(snapshot.recent[0].error.as_deref(), Some("blocked"));
        assert_eq!(snapshot.total_connections, 2);
        assert_eq!(snapshot.total_received, 2000);
        table.session_ended();
        let snapshot = table.snapshot();
        assert!(snapshot.active.is_empty());
        assert_eq!(snapshot.recent.len(), 2);
        assert_eq!(snapshot.recent[0].id, 1);
    }

    #[test]
    fn status_changes_notify() {
        let (tx, mut rx) = watch::channel(0u64);
        let state = TransparentProxyState::with_notifier(Arc::new(tx));
        rx.borrow_and_update();
        state.set_status(true, None);
        assert!(rx.has_changed().unwrap());
        rx.borrow_and_update();
        state.set_status(true, None);
        assert!(!rx.has_changed().unwrap());
        state.set_status(false, Some("boom".into()));
        assert!(rx.has_changed().unwrap());
        assert_eq!(state.error().as_deref(), Some("boom"));
        assert!(!state.is_active());
    }
}

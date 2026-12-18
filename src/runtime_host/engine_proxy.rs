//! Engine HTTP proxy, the counterpart of Docker Desktop's
//! `http.docker.internal:3128`.
//!
//! dockerd runs inside the WSL2 VM, so a proxy such as `127.0.0.1:7890`
//! written straight into its `daemon.json` points at the VM's own loopback
//! in NAT mode, not at the proxy running on Windows. Docker Desktop never
//! hands dockerd the user's addresses: `docker info` always shows
//! `http.docker.internal:3128`, an in-VM endpoint whose connections reach
//! `com.docker.backend` on Windows, and the backend's HTTP proxy decides per
//! request whether to use the upstream proxy or connect directly. Rusker
//! does the same:
//!
//! - dockerd always uses [`ENGINE_PROXY_URL`] for HTTP and HTTPS, whatever
//!   the proxy mode, so changing proxy settings never touches `daemon.json`
//!   or restarts dockerd. `NO_PROXY` is applied on Windows, not by dockerd.
//! - Every connection to that endpoint is served by the Windows-side
//!   forward proxy in [`super::http_proxy`], which resolves the settings for
//!   each request (re-reading the system proxy) and supports `http://` and
//!   `https://` upstreams.
//!
//! Transport (instead of Docker Desktop's Hyper-V socket): one long-lived
//! `wsl.exe` session runs `rusker-vm-proxy` (`helpers/vm-proxy`, a static
//! Linux binary built by `build.rs` and embedded in the app, like Docker
//! Desktop's own VM binaries) in the managed distribution. It listens on
//! `127.0.0.1:23128` there and multiplexes every accepted connection over its
//! stdin/stdout as frames (`kind: u8, id: u32, len: u32, payload`). Like the
//! named pipe proxy this needs no Windows listener, firewall rule,
//! administrator rights or socket service registration, and does not depend
//! on the WSL networking mode.

use std::sync::Mutex;

use serde_json::{Map, Value};

use crate::settings::{DockerProxySettings, ProxyServer, ResolvedProxy};

use super::http_proxy::Profile;

#[cfg(any(windows, test))]
use super::mux_frame::{
    encode_frame as frame, read_frame, CLOSE, CREDIT, DATA, EOF, MAX_PAYLOAD, OPEN, READY, WINDOW,
};

/// In-VM port of the relay. Below Linux's ephemeral range (32768+), so
/// outgoing connections never hold it.
pub const ENGINE_PROXY_PORT: u16 = 23128;
/// Proxy address written into the managed dockerd's `daemon.json`.
pub const ENGINE_PROXY_URL: &str = "http://127.0.0.1:23128";

/// The VM side, built for the VM's architecture by `build.rs`.
#[cfg(windows)]
const VM_PROXY: &[u8] = include_bytes!(env!("RUSKER_VM_PROXY_BIN"));

#[cfg(all(test, windows))]
pub(super) fn embedded_helper_for_test() -> &'static [u8] {
    VM_PROXY
}
/// Where versions of the VM side are installed, one directory per content
/// hash, so an app upgrade installs its own copy and removes older ones.
#[cfg_attr(not(windows), allow(dead_code))]
const VM_PROXY_ROOT: &str = "/usr/local/libexec/rusker";

/// Installs `$2` (stdin) as `$1`'s binary and removes other versions.
#[cfg_attr(not(windows), allow(dead_code))]
const INSTALL_VM_PROXY_SCRIPT: &str = r#"set -eu
root=/usr/local/libexec/rusker
dir="$root/$1"
mkdir -p "$dir"
cat > "$dir/rusker-vm-proxy.new"
chmod 0755 "$dir/rusker-vm-proxy.new"
mv -f "$dir/rusker-vm-proxy.new" "$dir/rusker-vm-proxy"
for old in "$root"/*; do
    [ "$old" = "$dir" ] || rm -rf -- "$old"
done
"#;

/// The `proxies` object of the managed dockerd's `daemon.json`: always the
/// relay, like Docker Desktop's `http.docker.internal:3128`.
pub(crate) fn daemon_proxies() -> Map<String, Value> {
    ResolvedProxy {
        http_proxy: ENGINE_PROXY_URL.into(),
        https_proxy: ENGINE_PROXY_URL.into(),
        no_proxy: String::new(),
    }
    .engine_proxies()
}

/// Engine proxy settings as the relay sees them, plus its last error.
#[derive(Default)]
pub(crate) struct EngineProxyState {
    settings: Mutex<DockerProxySettings>,
    /// Proxy servers of the container transparent proxy
    /// (`http_proxy::Profile::Server`).
    servers: Mutex<Vec<ProxyServer>>,
    error: Mutex<Option<String>>,
}

impl EngineProxyState {
    /// Takes effect for the next request; nothing restarts.
    pub(crate) fn configure(&self, settings: &DockerProxySettings) {
        *self.settings.lock().unwrap_or_else(|p| p.into_inner()) = settings.clone();
    }

    /// Like [`Self::configure`], for the transparent proxy's servers.
    pub(crate) fn configure_servers(&self, servers: &[ProxyServer]) {
        *self.servers.lock().unwrap_or_else(|p| p.into_inner()) = servers.to_vec();
    }

    /// Upstream addresses for one request. The system proxy is read again
    /// each time, like Docker Desktop's system proxy mode. A proxy server of
    /// the transparent proxy is used for everything (no `NO_PROXY`: the
    /// rules already chose it); an unknown one (removed meanwhile) refuses.
    #[cfg_attr(not(windows), allow(dead_code))]
    fn upstream(&self, profile: Profile) -> ResolvedProxy {
        match profile {
            Profile::Engine => self
                .settings
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .resolve(None),
            Profile::Server(id) => {
                let url = self
                    .servers
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .iter()
                    .find(|server| server.id == id)
                    .map(ProxyServer::url)
                    // Unroutable: the connection fails instead of going direct.
                    .unwrap_or_else(|| "http://0.0.0.0:9".into());
                ResolvedProxy {
                    http_proxy: url.clone(),
                    https_proxy: url,
                    no_proxy: String::new(),
                }
            }
        }
    }

    #[cfg_attr(not(windows), allow(dead_code))]
    fn set_error(&self, message: Option<String>) {
        if let Some(detail) = &message {
            crate::diagnostics::log_error("runtime_host.engine_proxy", detail);
        }
        *self.error.lock().unwrap_or_else(|p| p.into_inner()) = message;
    }

    pub(crate) fn error(&self) -> Option<String> {
        self.error.lock().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

#[cfg(any(windows, test))]
mod session {
    use std::{
        collections::HashMap,
        future::Future,
        io,
        sync::{Arc, Mutex},
    };

    use tokio::{
        io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _, DuplexStream},
        sync::{mpsc, watch, Semaphore},
    };

    use super::*;

    enum Inbound {
        Data(Vec<u8>),
        Eof,
        Close,
    }

    struct Entry {
        input: mpsc::Sender<Inbound>,
        credit: Arc<Semaphore>,
    }

    struct Inner {
        entries: Mutex<HashMap<u32, Entry>>,
        output: mpsc::Sender<Vec<u8>>,
        closed: watch::Sender<bool>,
    }

    #[derive(Clone)]
    struct Session(Arc<Inner>);

    impl Session {
        fn is_closed(&self) -> bool {
            *self.0.closed.borrow()
        }

        fn close(&self) {
            self.0.closed.send_replace(true);
        }

        async fn closed(&self) {
            let mut closed = self.0.closed.subscribe();
            if !*closed.borrow_and_update() {
                let _ = closed.changed().await;
            }
        }
    }

    /// Runs one multiplexed HTTP proxy relay session over stdio.
    ///
    /// Returns `true` when the session ended unexpectedly (helper exit, I/O
    /// error or protocol violation), and `false` when stopped via `stop`.
    /// Frame reads run on a dedicated task that is only cancelled on permanent
    /// session teardown, avoiding partial-frame loss from `select!` ticks.
    pub(super) async fn run_session<R, W, F, Fut>(
        mut reader: R,
        mut writer: W,
        mut stop: watch::Receiver<bool>,
        on_ready: impl Fn() + Send + Sync + 'static,
        serve_conn: F,
    ) -> bool
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
        F: Fn(DuplexStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (output, mut out_rx) = mpsc::channel::<Vec<u8>>(256);
        let (closed, _) = watch::channel(false);
        let session = Session(Arc::new(Inner {
            entries: Mutex::new(HashMap::new()),
            output,
            closed,
        }));
        let serve_conn = Arc::new(serve_conn);

        let writer_session = session.clone();
        let writer_task = tokio::spawn(async move {
            tokio::select! {
                _ = writer_session.closed() => {}
                _ = async {
                    while let Some(bytes) = out_rx.recv().await {
                        writer.write_all(&bytes).await?;
                    }
                    Ok::<_, io::Error>(())
                } => {}
            }
            writer_session.close();
        });

        let reader_session = session.clone();
        let reader_task = tokio::spawn(async move {
            tokio::select! {
                _ = reader_session.closed() => {}
                _ = async {
                    loop {
                        let (kind, id, payload) = read_frame(&mut reader).await?;
                        match kind {
                            READY => on_ready(),
                            OPEN => {
                                let (tx, rx) = mpsc::channel(WINDOW + 2);
                                let credit = Arc::new(Semaphore::new(WINDOW));
                                {
                                    let mut entries = reader_session
                                        .0
                                        .entries
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner());
                                    if entries.contains_key(&id) {
                                        return Err::<(), io::Error>(io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            "duplicate proxy stream id",
                                        ));
                                    }
                                    entries.insert(
                                        id,
                                        Entry {
                                            input: tx,
                                            credit: credit.clone(),
                                        },
                                    );
                                }
                                let conn_session = reader_session.clone();
                                let handler = serve_conn.clone();
                                tokio::spawn(async move {
                                    connection(conn_session, id, rx, credit, handler).await;
                                });
                            }
                            CLOSE => {
                                let removed = reader_session
                                    .0
                                    .entries
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .remove(&id);
                                if let Some(entry) = removed {
                                    let _ = entry.input.try_send(Inbound::Close);
                                }
                            }
                            CREDIT => {
                                let entries = reader_session
                                    .0
                                    .entries
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                if let Some(entry) = entries.get(&id) {
                                    if entry.credit.available_permits() >= WINDOW {
                                        return Err(io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            "excess proxy credits",
                                        ));
                                    }
                                    entry.credit.add_permits(1);
                                }
                            }
                            DATA | EOF => {
                                let message = if kind == DATA {
                                    Inbound::Data(payload)
                                } else {
                                    Inbound::Eof
                                };
                                let entries = reader_session
                                    .0
                                    .entries
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner());
                                if let Some(entry) = entries.get(&id) {
                                    if entry.input.try_send(message).is_err() {
                                        return Err(io::Error::new(
                                            io::ErrorKind::InvalidData,
                                            "proxy stream window exceeded",
                                        ));
                                    }
                                }
                            }
                            _ => {
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    "unexpected proxy frame",
                                ));
                            }
                        }
                    }
                } => {}
            }
            reader_session.close();
            reader_session
                .0
                .entries
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear();
        });

        let unexpected = if *stop.borrow() {
            false
        } else {
            tokio::select! {
                _ = async {
                    while !*stop.borrow_and_update() {
                        if stop.changed().await.is_err() {
                            std::future::pending::<()>().await;
                        }
                    }
                } => false,
                _ = session.closed() => !*stop.borrow(),
            }
        };

        session.close();
        let _ = tokio::join!(reader_task, writer_task);
        unexpected
    }

    /// Bridges one relayed connection into the Windows-side HTTP proxy through
    /// an in-memory duplex pipe, enforcing the bidirectional credit window and
    /// preserving directional half-closes.
    async fn connection<F, Fut>(
        session: Session,
        id: u32,
        mut inbound: mpsc::Receiver<Inbound>,
        credit: Arc<Semaphore>,
        serve_conn: Arc<F>,
    ) where
        F: Fn(DuplexStream) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ()> + Send + 'static,
    {
        let (proxy_side, relay_side) = tokio::io::duplex(MAX_PAYLOAD);
        let (mut from_proxy, mut to_proxy) = tokio::io::split(relay_side);
        let proxy = serve_conn(proxy_side);
        let drain = async {
            let mut buffer = vec![0; MAX_PAYLOAD];
            loop {
                let Ok(permit) = credit.acquire().await else {
                    return;
                };
                let read = match from_proxy.read(&mut buffer).await {
                    Ok(read) => read,
                    Err(_) => return,
                };
                let kind = if read == 0 { EOF } else { DATA };
                if session
                    .0
                    .output
                    .send(frame(kind, id, &buffer[..read]))
                    .await
                    .is_err()
                {
                    session.close();
                    return;
                }
                if read == 0 {
                    return;
                }
                permit.forget();
            }
        };
        // Ends only when the VM closes the connection (or the relay stops):
        // client EOF half-closes towards the proxy while the response drains.
        let feed = async {
            let mut open = true;
            while let Some(message) = inbound.recv().await {
                match message {
                    Inbound::Data(data) if open => {
                        if to_proxy.write_all(&data).await.is_ok() {
                            if session.0.output.send(frame(CREDIT, id, &[])).await.is_err() {
                                session.close();
                                return;
                            }
                        } else {
                            open = false;
                        }
                    }
                    Inbound::Eof if open => {
                        let _ = to_proxy.shutdown().await;
                        open = false;
                    }
                    Inbound::Close => break,
                    _ => {}
                }
            }
        };
        tokio::select! {
            _ = async { tokio::join!(proxy, drain) } => {}
            _ = feed => {}
            _ = session.closed() => {}
        }
        session
            .0
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&id);
        if !session.is_closed() {
            tokio::select! {
                _ = session.0.output.send(frame(CLOSE, id, &[])) => {}
                _ = session.closed() => {}
            }
        }
    }
}

#[cfg(windows)]
pub(super) use relay::{install_vm_proxy, serve};

#[cfg(windows)]
mod relay {
    use std::{process::Stdio, sync::Arc, time::Duration};

    use tokio::{
        io::AsyncReadExt,
        process::Child,
        sync::watch,
        time::{sleep, timeout},
    };

    use super::*;
    use crate::runtime_host::{
        http_proxy,
        wsl::{execute, execute_with_input, managed_command, WslHost, COMMAND_TIMEOUT},
    };

    const POLL: Duration = Duration::from_secs(1);
    const RETRY: Duration = Duration::from_secs(3);

    /// `<root>/<content hash>/rusker-vm-proxy` for the embedded build.
    fn vm_proxy_path() -> &'static (String, String) {
        static PATH: std::sync::OnceLock<(String, String)> = std::sync::OnceLock::new();
        PATH.get_or_init(|| {
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(VM_PROXY);
            let version: String = digest[..8]
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let path = format!("{VM_PROXY_ROOT}/{version}/rusker-vm-proxy");
            (version, path)
        })
    }

    /// Copies the embedded VM side into the distribution unless this build
    /// is already there.
    pub(in crate::runtime_host) async fn install_vm_proxy() -> Result<&'static str, String> {
        // HTTP and Docker API relays share the same embedded binary/install.
        static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
        let _guard = INSTALL.lock().await;
        let (version, path) = vm_proxy_path();
        let mut check = managed_command("root");
        check.args(["/usr/bin/test", "-x", path]);
        if execute(
            check,
            t!("runtime_host.action.check_engine_proxy_relay"),
            COMMAND_TIMEOUT,
        )
        .await
        .is_ok()
        {
            return Ok(path);
        }
        let mut install = managed_command("root");
        install
            .args(["/bin/sh", "-c", INSTALL_VM_PROXY_SCRIPT, "rusker-install"])
            .arg(version);
        execute_with_input(
            install,
            VM_PROXY,
            t!("runtime_host.action.install_engine_proxy_relay"),
            COMMAND_TIMEOUT,
        )
        .await
        .map_err(|error| error.to_string())?;
        Ok(path)
    }

    /// Runs the relay while an engine session is alive; restarts it if it
    /// exits. dockerd always points at it, so it is needed even without an
    /// upstream proxy (requests then go out directly from Windows).
    pub(in crate::runtime_host) async fn serve(host: Arc<WslHost>) {
        let state = host.engine_proxy_state();
        loop {
            sleep(POLL).await;
            if !host.session_running() {
                state.set_error(None);
                continue;
            }
            if let Some(error) = run(&host, &state).await {
                state.set_error(Some(error));
                sleep(RETRY).await;
            }
        }
    }

    /// One relay session. Returns an error to show when it ended
    /// unexpectedly; None when the engine session ended.
    async fn run(host: &Arc<WslHost>, state: &Arc<EngineProxyState>) -> Option<String> {
        let path = match install_vm_proxy().await {
            Ok(path) => path,
            Err(error) => return Some(error),
        };
        let mut command = managed_command("root");
        command
            .arg(path)
            .arg(ENGINE_PROXY_PORT.to_string())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(error) => {
                return Some(
                    t!("runtime_host.error.start_engine_proxy_relay", error = error).into_owned(),
                );
            }
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Some(t!("runtime_host.error.engine_proxy_stdio_unavailable").into_owned());
        };

        let (stop_tx, stop_rx) = watch::channel(false);
        let monitor_host = host.clone();
        let monitor = tokio::spawn(async move {
            let mut check = tokio::time::interval(POLL);
            loop {
                check.tick().await;
                if !monitor_host.session_running() {
                    stop_tx.send_replace(true);
                    break;
                }
            }
        });

        let ready_state = state.clone();
        let conn_state = state.clone();
        let unexpected = session::run_session(
            stdout,
            stdin,
            stop_rx,
            move || ready_state.set_error(None),
            move |proxy_side| {
                let state = conn_state.clone();
                async move {
                    let _ =
                        http_proxy::serve(proxy_side, move |profile| state.upstream(profile)).await;
                }
            },
        )
        .await;

        monitor.abort();
        let stderr = finish(child).await;
        unexpected.then(|| {
            if stderr.is_empty() {
                t!("runtime_host.error.engine_proxy_unexpected_exit").into_owned()
            } else {
                t!("runtime_host.error.engine_proxy_exited", stderr = stderr).into_owned()
            }
        })
    }

    async fn finish(mut child: Child) -> String {
        let _ = child.start_kill();
        let mut stderr = String::new();
        if let Some(mut pipe) = child.stderr.take() {
            let _ = timeout(Duration::from_secs(2), pipe.read_to_string(&mut stderr)).await;
        }
        let _ = child.wait().await;
        stderr.trim().chars().take(1024).collect()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            atomic::{AtomicBool, Ordering},
            Arc,
        },
        time::Duration,
    };

    use tokio::{
        io::{AsyncReadExt as _, AsyncWriteExt as _},
        sync::watch,
    };

    use super::*;
    use crate::{
        runtime_host::mux_frame::{parse_header, HEADER_LEN},
        settings::ProxyMode,
    };

    #[test]
    fn dockerd_always_uses_the_relay() {
        let proxies = daemon_proxies();
        assert_eq!(proxies["http-proxy"], ENGINE_PROXY_URL);
        assert_eq!(proxies["https-proxy"], ENGINE_PROXY_URL);
        // NO_PROXY is applied on Windows, like Docker Desktop.
        assert!(proxies.get("no-proxy").is_none());
    }

    #[test]
    fn upstream_follows_the_settings() {
        let state = EngineProxyState::default();
        assert!(state.upstream(Profile::Engine).is_empty());
        state.configure(&DockerProxySettings {
            mode: ProxyMode::Manual,
            http_proxy: "http://127.0.0.1:7890".into(),
            https_proxy: "https://proxy.example.com:8443".into(),
            no_proxy: "localhost".into(),
        });
        let upstream = state.upstream(Profile::Engine);
        assert_eq!(upstream.http_proxy, "http://127.0.0.1:7890");
        assert_eq!(upstream.https_proxy, "https://proxy.example.com:8443");
        assert_eq!(upstream.no_proxy, "localhost");

        // Transparent proxy servers by ID.
        assert_eq!(
            state.upstream(Profile::Server(1)).https_proxy,
            "http://0.0.0.0:9"
        );
        state.configure_servers(&[crate::settings::ProxyServer {
            id: 1,
            protocol: crate::settings::ProxyProtocol::Socks5,
            host: "127.0.0.1".into(),
            port: 1080,
            ..Default::default()
        }]);
        let server = state.upstream(Profile::Server(1));
        assert_eq!(server.https_proxy, "socks5://127.0.0.1:1080");
        assert_eq!(server.http_proxy, server.https_proxy);
        assert!(server.no_proxy.is_empty());
    }

    #[test]
    fn tproxy_helper_uses_the_profile_header() {
        let source = include_str!("../../helpers/vm-proxy/src/tproxy/mod.rs");
        assert!(source.contains(&format!(
            "PROFILE_HEADER: &str = \"{}\"",
            super::super::http_proxy::PROFILE_HEADER
        )));
    }

    #[test]
    fn frames_round_trip() {
        let encoded = frame(DATA, 0x0102_0304, b"abc");
        let header: [u8; HEADER_LEN] = encoded[..HEADER_LEN].try_into().unwrap();
        assert_eq!(parse_header(&header), (DATA, 0x0102_0304, 3));
        assert_eq!(&encoded[HEADER_LEN..], b"abc");
    }

    #[test]
    fn vm_proxy_matches_protocol_constants() {
        let source = include_str!("../../helpers/vm-proxy/src/main.rs");
        for (name, value) in [
            ("OPEN", OPEN),
            ("DATA", DATA),
            ("EOF", EOF),
            ("CLOSE", CLOSE),
            ("READY", READY),
            ("CREDIT", CREDIT),
        ] {
            assert!(
                source.contains(&format!("const {name}: u8 = {value};")),
                "{name}"
            );
        }
        assert!(source.contains(&format!("const HEADER_LEN: usize = {HEADER_LEN};")));
        assert!(source.contains("const MAX_PAYLOAD: usize = 256 * 1024;"));
        assert!(source.contains(&format!("const WINDOW: usize = {WINDOW};")));
        assert_eq!(MAX_PAYLOAD, 256 * 1024);
        // Listens on the VM loopback only, never on all interfaces.
        assert!(source.contains("TcpListener::bind((\"127.0.0.1\", port))"));
        assert!(INSTALL_VM_PROXY_SCRIPT.contains(VM_PROXY_ROOT));
    }

    #[tokio::test]
    async fn session_preserves_fragmented_frames_and_credit_window() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (host_io, vm_io) = tokio::io::duplex(MAX_PAYLOAD * 4);
            let (host_read, host_write) = tokio::io::split(host_io);
            let (mut vm_read, mut vm_write) = tokio::io::split(vm_io);
            let (stop_tx, stop_rx) = watch::channel(false);
            let ready = Arc::new(AtomicBool::new(false));
            let ready_flag = ready.clone();

            let response_len = MAX_PAYLOAD * (WINDOW + 3);
            let runner = tokio::spawn(session::run_session(
                host_read,
                host_write,
                stop_rx,
                move || ready_flag.store(true, Ordering::SeqCst),
                move |mut proxy_side| async move {
                    let mut req = Vec::new();
                    proxy_side.read_to_end(&mut req).await.unwrap();
                    assert_eq!(req, b"GET http://example.test/ HTTP/1.1\r\n\r\n");
                    proxy_side
                        .write_all(&vec![0x5a; response_len])
                        .await
                        .unwrap();
                    proxy_side.shutdown().await.unwrap();
                },
            ));

            // Write READY and OPEN + fragmented DATA in tiny chunks to exercise
            // partial reads while other tasks run concurrently.
            let mut wire = Vec::new();
            wire.extend_from_slice(&frame(READY, 0, &[]));
            wire.extend_from_slice(&frame(OPEN, 1, &[]));
            wire.extend_from_slice(&frame(
                DATA,
                1,
                b"GET http://example.test/ HTTP/1.1\r\n\r\n",
            ));
            wire.extend_from_slice(&frame(EOF, 1, &[]));
            for chunk in wire.chunks(3) {
                vm_write.write_all(chunk).await.unwrap();
                tokio::task::yield_now().await;
            }

            let mut received = 0usize;
            let mut got_credit = false;
            let mut got_eof = false;
            loop {
                let (kind, id, payload) = read_frame(&mut vm_read).await.unwrap();
                assert_eq!(id, 1);
                match kind {
                    CREDIT => got_credit = true,
                    DATA => {
                        assert!(payload.iter().all(|b| *b == 0x5a));
                        received += payload.len();
                        vm_write.write_all(&frame(CREDIT, 1, &[])).await.unwrap();
                    }
                    EOF => got_eof = true,
                    CLOSE => break,
                    other => panic!("unexpected frame kind {other}"),
                }
            }
            assert!(ready.load(Ordering::SeqCst));
            assert!(got_credit);
            assert!(got_eof);
            assert_eq!(received, response_len);

            stop_tx.send_replace(true);
            let unexpected = runner.await.unwrap();
            assert!(!unexpected);
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn slow_proxy_stream_does_not_block_fast_stream() {
        tokio::time::timeout(Duration::from_secs(5), async {
            let (host_io, vm_io) = tokio::io::duplex(MAX_PAYLOAD * 4);
            let (host_read, host_write) = tokio::io::split(host_io);
            let (mut vm_read, mut vm_write) = tokio::io::split(vm_io);
            let (stop_tx, stop_rx) = watch::channel(false);

            let runner = tokio::spawn(session::run_session(
                host_read,
                host_write,
                stop_rx,
                || {},
                |mut proxy_side| async move {
                    let mut first = [0u8; 4];
                    if proxy_side.read_exact(&mut first).await.is_err() {
                        return;
                    }
                    if &first == b"SLOW" {
                        // Never read further; blocks its own stream only.
                        std::future::pending::<()>().await;
                    } else {
                        proxy_side.write_all(b"FAST_OK").await.unwrap();
                        proxy_side.shutdown().await.unwrap();
                    }
                },
            ));

            // Saturate stream 1's duplex buffer within the credit window.
            vm_write.write_all(&frame(OPEN, 1, &[])).await.unwrap();
            vm_write.write_all(&frame(DATA, 1, b"SLOW")).await.unwrap();
            for _ in 0..3 {
                vm_write
                    .write_all(&frame(DATA, 1, &vec![7; MAX_PAYLOAD]))
                    .await
                    .unwrap();
            }

            // Stream 2 must still complete promptly while stream 1 is stalled.
            vm_write.write_all(&frame(OPEN, 2, &[])).await.unwrap();
            vm_write.write_all(&frame(DATA, 2, b"FAST")).await.unwrap();
            vm_write.write_all(&frame(EOF, 2, &[])).await.unwrap();

            let mut fast_body = Vec::new();
            loop {
                let (kind, id, payload) = read_frame(&mut vm_read).await.unwrap();
                if id == 2 {
                    match kind {
                        DATA => {
                            fast_body.extend_from_slice(&payload);
                            vm_write.write_all(&frame(CREDIT, 2, &[])).await.unwrap();
                        }
                        CLOSE => break,
                        _ => {}
                    }
                }
            }
            assert_eq!(fast_body, b"FAST_OK");

            stop_tx.send_replace(true);
            assert!(!runner.await.unwrap());
        })
        .await
        .unwrap();
    }
}

//! Windows named pipe -> WSL2 relay, the counterpart of Docker Desktop's
//! `\\.\pipe\docker_engine` proxy.
//!
//! One persistent multiplexed helper session serves all pipe clients. No TCP
//! listener, per-client WSL command, or dependency on WSL networking mode.

use std::{
    io,
    pin::Pin,
    process::Stdio,
    sync::{
        atomic::{AtomicBool, Ordering},
        Arc,
    },
    task::{Context, Poll},
    time::Duration,
};

use tokio::{
    io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt, ReadBuf},
    net::windows::named_pipe::{NamedPipeServer, PipeMode, ServerOptions},
    sync::{Mutex, RwLock},
};

use super::{
    docker_api_transport::{Session, Stream},
    engine_proxy::install_vm_proxy,
    path_translation::forward_requests,
    wsl::{managed_command, WslHost, MANAGED_PIPE},
};

#[derive(Default)]
struct Transport(Mutex<Option<Session>>);

impl Transport {
    async fn connect(&self, host: &Arc<WslHost>) -> io::Result<Stream> {
        let session = {
            let _span = crate::diagnostics::PerfSpan::new("docker_api.session_connect");
            let mut current = self.0.lock().await;
            if current.as_ref().is_some_and(Session::is_closed) {
                *current = None;
            }
            if current.is_none() {
                let path = install_vm_proxy().await.map_err(io::Error::other)?;
                let mut command = managed_command("root");
                command
                    .arg(path)
                    .arg("--docker-api")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null());
                let mut child = command.spawn()?;
                let stdin = child
                    .stdin
                    .take()
                    .ok_or_else(|| io::Error::other("helper stdin missing"))?;
                let stdout = child
                    .stdout
                    .take()
                    .ok_or_else(|| io::Error::other("helper stdout missing"))?;
                let session = Session::start(stdout, stdin).await?;
                let monitor = session.clone();
                let host = host.clone();
                tokio::spawn(async move {
                    let mut check = tokio::time::interval(Duration::from_secs(1));
                    loop {
                        tokio::select! {
                            _ = child.wait() => break,
                            _ = monitor.closed() => break,
                            _ = check.tick() => { if !host.session_running() { break; } }
                        }
                    }
                    monitor.close();
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                });
                *current = Some(session);
            }
            current.as_ref().unwrap().clone()
        };
        // Failure invalidates this session via its dispatcher. Never replay an
        // OPEN/request on a new session: the next pipe client reconnects.
        session.open().await
    }
}

/// Accepts pipe clients until the runtime shuts down. Failure to create the
/// first instance (for example another Rusker instance already owns the pipe)
/// is reported through the host's proxy status instead of silently retrying
/// forever.
pub(super) async fn serve(host: Arc<WslHost>, lock: Arc<RwLock<()>>) {
    let status = host.proxy_status();
    let mut server = match create(true) {
        Ok(server) => server,
        Err(error) => {
            status.set_error(
                t!(
                    "runtime_host.error.create_pipe_failed",
                    pipe = MANAGED_PIPE,
                    error = error
                )
                .into_owned(),
            );
            return;
        }
    };
    status.clear();
    let transport = Arc::new(Transport::default());
    loop {
        if server.connect().await.is_err() {
            // A client that connected and vanished before we accepted it; drop
            // this instance and keep listening.
            tokio::time::sleep(Duration::from_millis(50)).await;
            match create(false) {
                Ok(next) => server = next,
                Err(error) => {
                    status.set_error(
                        t!(
                            "runtime_host.error.recreate_pipe_failed",
                            pipe = MANAGED_PIPE,
                            error = error
                        )
                        .into_owned(),
                    );
                    return;
                }
            }
            continue;
        }
        // Create the next instance before serving, so clients never see
        // ERROR_FILE_NOT_FOUND between connections.
        let next = match create(false) {
            Ok(next) => next,
            Err(error) => {
                status.set_error(
                    t!(
                        "runtime_host.error.recreate_pipe_failed",
                        pipe = MANAGED_PIPE,
                        error = error
                    )
                    .into_owned(),
                );
                return;
            }
        };
        let client = std::mem::replace(&mut server, next);
        let host = host.clone();
        let lock = lock.clone();
        let transport = transport.clone();
        tokio::spawn(async move {
            if let Err(error) = relay(client, &host, &lock, &transport).await {
                host.proxy_status().set_error(
                    t!("runtime_host.error.docker_api_relay_failed", error = error).into_owned(),
                );
            }
        });
    }
}

fn create(first: bool) -> io::Result<NamedPipeServer> {
    // Message mode matches dockerd's own Windows listener: go-winio clients
    // (the Docker CLI) then support CloseWrite via a zero-length message,
    // which `docker exec -i` / `attach` rely on to signal stdin EOF.
    ServerOptions::new()
        .first_pipe_instance(first)
        .pipe_mode(PipeMode::Message)
        .reject_remote_clients(true)
        .create(MANAGED_PIPE)
}

async fn relay(
    pipe: NamedPipeServer,
    host: &Arc<WslHost>,
    lock: &RwLock<()>,
    transport: &Transport,
) -> io::Result<()> {
    let gone = Arc::new(AtomicBool::new(false));
    let result = relay_client(ClientPipe::new(pipe, gone.clone()), host, lock, transport).await;
    // A client that stops reading a stream (`logs -f`, `stats`, attach…)
    // just closes its end; dockerd's next output then fails to reach the
    // pipe. That ends the connection normally and is not a relay failure.
    match result {
        Err(_) if gone.load(Ordering::Relaxed) => Ok(()),
        result => result,
    }
}

async fn relay_client(
    mut pipe: ClientPipe<NamedPipeServer>,
    host: &Arc<WslHost>,
    lock: &RwLock<()>,
    transport: &Transport,
) -> io::Result<()> {
    let _span = crate::diagnostics::PerfSpan::new("docker_api.pipe_relay");
    // Read the start of the first request to tell an event subscription
    // apart; it is forwarded unchanged ahead of the rest of the pipe.
    let mut first = vec![0; FIRST_READ];
    let read = pipe.read(&mut first).await?;
    first.truncate(read);
    let saver = host.resource_saver();
    // Counted for the whole connection so Resource Saver never stops an
    // engine that a client (pull, logs -f, attach…) is still talking to.
    // An event subscription is only a listener: it must not keep an idle
    // engine awake, and simply waits while the engine is paused.
    let _connection = (!is_event_subscription(&first)).then(|| saver.track_connection());
    // Join lifecycle transitions without blocking on concurrent read-only
    // probes (`snapshot`, `read_daemon_config`, idle checks).
    wake(host, lock).await?;
    let stream = transport.connect(host).await?;
    let (mut stdout, stdin) = tokio::io::split(stream);
    let (pipe_read, mut pipe_write) = tokio::io::split(pipe);

    let downstream = tokio::io::copy(&mut stdout, &mut pipe_write);
    let upstream = forward_until_eof(std::io::Cursor::new(first).chain(pipe_read), stdin);
    // The connection ends when the daemon side ends (or a write to the pipe
    // fails because the client went away). Client EOF only half-closes.
    tokio::select! {
        result = downstream => { result?; }
        result = upstream => { result?; }
    }
    let _ = pipe_write.flush().await;
    Ok(())
}

/// Enough for a request line; one read never waits for more than the client
/// already sent.
const FIRST_READ: usize = 8 * 1024;

/// Windows errors for a pipe whose client closed its end: ERROR_BROKEN_PIPE,
/// ERROR_NO_DATA ("the pipe is being closed"), ERROR_PIPE_NOT_CONNECTED.
fn is_client_gone(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::BrokenPipe
        || matches!(error.raw_os_error(), Some(109 | 232 | 233))
}

/// The client side of a relayed connection. Records when an error means the
/// client went away, so the relay can tell that from a real failure.
struct ClientPipe<T> {
    inner: T,
    gone: Arc<AtomicBool>,
}

impl<T> ClientPipe<T> {
    fn new(inner: T, gone: Arc<AtomicBool>) -> Self {
        Self { inner, gone }
    }

    fn check<R>(&self, poll: Poll<io::Result<R>>) -> Poll<io::Result<R>> {
        if let Poll::Ready(Err(error)) = &poll {
            if is_client_gone(error) {
                self.gone.store(true, Ordering::Relaxed);
            }
        }
        poll
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for ClientPipe<T> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_read(cx, buf);
        self.check(poll)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for ClientPipe<T> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let poll = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.check(poll)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_flush(cx);
        self.check(poll)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let poll = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.check(poll)
    }
}

/// Whether a connection opens with `GET /[vX.Y/]events`, Docker's event
/// stream. Anything else (or a request line not yet complete) counts as a
/// normal client.
fn is_event_subscription(first: &[u8]) -> bool {
    let Some(end) = first.windows(2).position(|pair| pair == b"\r\n") else {
        return false;
    };
    let Ok(line) = std::str::from_utf8(&first[..end]) else {
        return false;
    };
    let mut parts = line.split(' ');
    let (Some("GET"), Some(target)) = (parts.next(), parts.next()) else {
        return false;
    };
    let path = target.split('?').next().unwrap_or_default();
    let path = path.strip_prefix('/').unwrap_or(path);
    let path = match path.split_once('/') {
        Some((version, rest)) if version.starts_with('v') => rest,
        _ => path,
    };
    path == "events"
}

/// Hold the original connection until the engine is ready. Do not retry or
/// replay mutations: no request bytes have been forwarded yet.
///
/// Fast path: when the engine is already running and not paused, a shared read
/// lock suffices, so read-only host probes never stall Docker API traffic.
/// Only resuming Resource Saver or recovering a lost engine upgrades to the
/// exclusive write lock (re-checking state after acquiring it).
async fn wake(host: &WslHost, lock: &RwLock<()>) -> io::Result<()> {
    {
        let _span = crate::diagnostics::PerfSpan::new("docker_api.wake_lock");
        let _read = lock.read().await;
        if !host.resource_saver().is_active() && !host.engine_lost() {
            if host.session_running() {
                return Ok(());
            }
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                t!("runtime_host.error.engine_stopped_manually").into_owned(),
            ));
        }
    }
    let _guard = {
        let _span = crate::diagnostics::PerfSpan::new("docker_api.wake_write_lock");
        lock.write().await
    };
    let _span = crate::diagnostics::PerfSpan::new("docker_api.wake");
    let result = if host.resource_saver().is_active() {
        host.resume_resource_saver().await
    } else if host.engine_lost() {
        host.recover(1).await
    } else if host.session_running() {
        Ok(())
    } else {
        return Err(io::Error::new(
            io::ErrorKind::NotConnected,
            t!("runtime_host.error.engine_stopped_manually").into_owned(),
        ));
    };
    result.map_err(|error| {
        host.proxy_status().set_error(error.to_string());
        io::Error::other(error.to_string())
    })
}

async fn forward_until_eof(
    pipe_read: impl tokio::io::AsyncRead + Unpin,
    mut stdin: tokio::io::WriteHalf<Stream>,
) -> io::Result<()> {
    // Ok(0) is CloseWrite or disconnect. EOF half-closes only the helper's
    // Unix socket write side; output from exec/attach must still drain.
    forward_requests(pipe_read, &mut stdin).await?;
    stdin.shutdown().await?;
    std::future::pending::<io::Result<()>>().await
}

#[cfg(test)]
#[path = "proxy_transport_tests.rs"]
mod transport_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    /// A pipe end whose every operation fails with `error`.
    struct Failing(fn() -> io::Error);

    impl AsyncRead for Failing {
        fn poll_read(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Err((self.0)()))
        }
    }

    impl AsyncWrite for Failing {
        fn poll_write(
            self: Pin<&mut Self>,
            _: &mut Context<'_>,
            _: &[u8],
        ) -> Poll<io::Result<usize>> {
            Poll::Ready(Err((self.0)()))
        }
        fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err((self.0)()))
        }
        fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Err((self.0)()))
        }
    }

    #[tokio::test]
    async fn client_pipe_flags_only_client_disconnects() {
        // ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED.
        for error in [
            (|| io::Error::from_raw_os_error(109)) as fn() -> io::Error,
            || io::Error::from_raw_os_error(232),
            || io::Error::from_raw_os_error(233),
        ] {
            let gone = Arc::new(AtomicBool::new(false));
            let mut pipe = ClientPipe::new(Failing(error), gone.clone());
            assert!(pipe.write_all(b"data").await.is_err());
            assert!(gone.load(Ordering::Relaxed), "{}", error());

            let gone = Arc::new(AtomicBool::new(false));
            let mut pipe = ClientPipe::new(Failing(error), gone.clone());
            assert!(pipe.read(&mut [0; 4]).await.is_err());
            assert!(gone.load(Ordering::Relaxed), "{}", error());
        }
        // Anything else is a real failure and must still be reported.
        let gone = Arc::new(AtomicBool::new(false));
        let mut pipe = ClientPipe::new(
            Failing(|| io::Error::from_raw_os_error(5)), // ERROR_ACCESS_DENIED
            gone.clone(),
        );
        assert!(pipe.write_all(b"data").await.is_err());
        assert!(!gone.load(Ordering::Relaxed));
    }

    #[test]
    fn only_event_subscriptions_skip_resource_saver_tracking() {
        for request in [
            "GET /events HTTP/1.1\r\n",
            "GET /v1.47/events HTTP/1.1\r\nHost: docker\r\n\r\n",
            "GET /v1.47/events?filters=%7B%22type%22%3A%5B%22container%22%5D%7D HTTP/1.1\r\n",
        ] {
            assert!(is_event_subscription(request.as_bytes()), "{request}");
        }
        for request in [
            "",
            "GET /v1.47/events",
            "GET /v1.47/containers/json HTTP/1.1\r\n",
            "POST /v1.47/events HTTP/1.1\r\n",
            "GET /v1.47/containers/events/logs HTTP/1.1\r\n",
            "GET /v1.47/eventsx HTTP/1.1\r\n",
        ] {
            assert!(!is_event_subscription(request.as_bytes()), "{request}");
        }
    }

    #[tokio::test]
    async fn wake_fast_path_does_not_block_on_read_locks_but_waits_for_writes() {
        let host = WslHost::discover().unwrap();
        let lock = Arc::new(RwLock::new(()));

        // While a read-only probe (snapshot / read_daemon_config / idle check)
        // holds the read lock, wake completes immediately without stalling.
        let read_guard = lock.read().await;
        let error = tokio::time::timeout(Duration::from_millis(200), wake(&host, &lock))
            .await
            .expect("wake must not block on read-only probes")
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
        drop(read_guard);

        // While a lifecycle mutation holds the write lock, wake waits until it
        // completes rather than racing the transition.
        let write_guard = lock.write().await;
        let waiting = {
            let host = host.clone();
            let lock = lock.clone();
            tokio::spawn(async move { wake(&host, &lock).await })
        };
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiting.is_finished());
        drop(write_guard);
        let error = tokio::time::timeout(Duration::from_millis(200), waiting)
            .await
            .expect("wake must proceed once write lock is released")
            .unwrap()
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotConnected);
    }

    /// Explicit opt-in only. Does not bind the shared Windows pipe, change
    /// containers, start/stop dockerd, or exercise wake/install lifecycle.
    /// It does install this build's embedded helper when missing.
    #[tokio::test]
    #[ignore = "requires RUSKER_DOCKER_INTEGRATION=1 and an already running managed engine"]
    async fn docker_api_live_ping() {
        assert_eq!(
            std::env::var("RUSKER_DOCKER_INTEGRATION").as_deref(),
            Ok("1")
        );
        let path = install_vm_proxy().await.unwrap();
        let mut child = managed_command("root")
            .arg(path)
            .arg("--docker-api")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let session = Session::start(child.stdout.take().unwrap(), child.stdin.take().unwrap())
            .await
            .unwrap();
        async fn ping(session: Session, half_close: bool) {
            let start = std::time::Instant::now();
            let mut stream = session.open().await.unwrap();
            stream
                .write_all(b"GET /_ping HTTP/1.1\r\nHost: docker\r\nConnection: close\r\n\r\n")
                .await
                .unwrap();
            if half_close {
                stream.shutdown().await.unwrap();
            }
            let mut response = Vec::new();
            tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut response))
                .await
                .unwrap()
                .unwrap();
            assert!(
                response.starts_with(b"HTTP/1.1 200"),
                "{}",
                String::from_utf8_lossy(&response)
            );
            assert!(response.ends_with(b"OK"));
            eprintln!(
                "multiplexed /_ping (half_close={half_close}): {:?}",
                start.elapsed()
            );
        }
        ping(session.clone(), false).await;
        let mut tasks = tokio::task::JoinSet::new();
        for index in 0..8 {
            tasks.spawn(ping(session.clone(), index % 2 == 0));
        }
        while let Some(result) = tasks.join_next().await {
            result.unwrap();
        }
        session.close();
        child.kill().await.unwrap();
        child.wait().await.unwrap();
    }
}

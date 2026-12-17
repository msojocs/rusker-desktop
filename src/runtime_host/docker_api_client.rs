//! Persistent multiplexed sessions to the managed dockerd Unix socket.
//! Named-pipe and DOOD socket relays share this connection to `--docker-api`
//! helper instances inside WSL.

use std::{io, process::Stdio, sync::Arc, time::Duration};

use tokio::sync::Mutex;

use super::{
    docker_api_transport::{Session, Stream},
    engine_proxy::install_vm_proxy,
    wsl::{managed_command, WslHost},
};

#[derive(Default)]
pub(super) struct Transport(Mutex<Option<Session>>);

impl Transport {
    pub(super) async fn connect(&self, host: &Arc<WslHost>) -> io::Result<Stream> {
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
        // OPEN/request on a new session: the next client connection reconnects.
        session.open().await
    }
}

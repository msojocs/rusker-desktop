//! WSL-side Docker API socket for DOOD containers. The per-session helper
//! listens on `DOCKER_SOCKET_BACKEND_PATH` (behind the long-lived forwarder at
//! `DOCKER_SOCKET_PROXY_PATH`); every client connection crosses the existing
//! Windows request rewriter, which injects the current container proxy into
//! `POST /containers/create`, before reaching the real dockerd socket.

use std::{io, process::Stdio, sync::Arc, time::Duration};

use tokio::{
    io::{AsyncWriteExt, DuplexStream},
    process::Child,
    sync::{watch, RwLock},
    time::{sleep, timeout},
};

use super::{
    container_proxy::ContainerProxyState,
    docker_api_client::Transport,
    engine_proxy::{install_vm_proxy, run_session},
    path_translation::forward_requests,
    proxy::wake,
    wsl::{managed_command, WslHost},
    DOCKER_SOCKET_BACKEND_PATH,
};

const POLL: Duration = Duration::from_millis(500);
const RETRY: Duration = Duration::from_secs(3);

pub(super) async fn serve(host: Arc<WslHost>, lock: Arc<RwLock<()>>, transport: Arc<Transport>) {
    loop {
        if host.session_running() {
            if let Some(error) = run(&host, &lock, &transport).await {
                crate::diagnostics::log_error("runtime_host.docker_socket_proxy", &error);
            }
            sleep(RETRY).await;
        } else {
            sleep(POLL).await;
        }
    }
}

async fn run(
    host: &Arc<WslHost>,
    lock: &Arc<RwLock<()>>,
    transport: &Arc<Transport>,
) -> Option<String> {
    let path = match install_vm_proxy().await {
        Ok(path) => path,
        Err(error) => return Some(error),
    };
    let mut command = managed_command("root");
    command
        .arg(path)
        .arg("--docker-listen")
        .arg(DOCKER_SOCKET_BACKEND_PATH)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(error) => {
            return Some(format!(
                "Failed to start Docker socket proxy relay: {error}"
            ))
        }
    };
    let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
        return Some("Docker socket proxy relay stdio is unavailable".into());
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

    let conn_host = host.clone();
    let conn_lock = lock.clone();
    let conn_transport = transport.clone();
    let unexpected = run_session(
        stdout,
        stdin,
        stop_rx,
        || {},
        move |client| {
            let host = conn_host.clone();
            let lock = conn_lock.clone();
            let transport = conn_transport.clone();
            async move {
                serve_connection(client, host, lock, transport).await;
            }
        },
    )
    .await;

    monitor.abort();
    let stderr = finish(child).await;
    unexpected.then(|| {
        if stderr.is_empty() {
            "Docker socket proxy relay exited unexpectedly".into()
        } else {
            format!("Docker socket proxy relay exited: {stderr}")
        }
    })
}

async fn serve_connection(
    client: DuplexStream,
    host: Arc<WslHost>,
    lock: Arc<RwLock<()>>,
    transport: Arc<Transport>,
) {
    let _connection = host.resource_saver().track_connection();
    if let Err(error) = relay_connection(client, &host, &lock, &transport).await {
        crate::diagnostics::log_error("runtime_host.docker_socket_proxy", error.to_string());
    }
}

async fn relay_connection(
    client: DuplexStream,
    host: &Arc<WslHost>,
    lock: &RwLock<()>,
    transport: &Transport,
) -> io::Result<()> {
    wake(host, lock).await?;
    let upstream = transport.connect(host).await?;
    bridge(client, upstream, host.container_proxy_state()).await
}

async fn bridge<U>(
    client: DuplexStream,
    upstream: U,
    container_proxy: Arc<ContainerProxyState>,
) -> io::Result<()>
where
    U: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (client_read, mut client_write) = tokio::io::split(client);
    let (mut upstream_read, mut upstream_write) = tokio::io::split(upstream);

    let downstream = async {
        let result = tokio::io::copy(&mut upstream_read, &mut client_write).await;
        let _ = client_write.shutdown().await;
        result.map(|_| ())
    };
    // Client EOF only half-closes the daemon connection so a response to an
    // upgraded attach/exec request can still drain in the other direction.
    let upstream_requests = async {
        forward_requests(client_read, &mut upstream_write, || container_proxy.env()).await?;
        upstream_write.shutdown().await?;
        std::future::pending::<io::Result<()>>().await
    };

    tokio::select! {
        result = downstream => result,
        result = upstream_requests => result,
    }
}

async fn finish(mut child: Child) -> String {
    let _ = child.start_kill();
    let mut stderr = String::new();
    if let Some(mut pipe) = child.stderr.take() {
        let _ = timeout(
            Duration::from_secs(2),
            tokio::io::AsyncReadExt::read_to_string(&mut pipe, &mut stderr),
        )
        .await;
    }
    let _ = child.wait().await;
    stderr.trim().chars().take(1024).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::settings::{DockerProxySettings, ProxyMode};
    use serde_json::Value;
    use tokio::io::AsyncReadExt as _;

    fn proxy_state() -> Arc<ContainerProxyState> {
        let state = ContainerProxyState::default();
        state.configure_container(&DockerProxySettings {
            mode: ProxyMode::Manual,
            http_proxy: "http://proxy.example:7890".into(),
            https_proxy: "http://proxy.example:7890".into(),
            no_proxy: "localhost,internal.example".into(),
        });
        Arc::new(state)
    }

    async fn read_request(reader: &mut DuplexStream) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 4096];
        loop {
            let read = reader.read(&mut buffer).await.unwrap();
            assert!(read > 0);
            bytes.extend_from_slice(&buffer[..read]);
            let Some(head_end) = bytes.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head_end = head_end + 4;
            let head = std::str::from_utf8(&bytes[..head_end]).unwrap();
            let length = head
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse::<usize>().unwrap())
                })
                .unwrap_or(0);
            if bytes.len() >= head_end + length {
                bytes.truncate(head_end + length);
                return bytes;
            }
        }
    }

    #[tokio::test]
    async fn bridges_create_injection_and_upgraded_streams() {
        let (mut client_peer, client) = tokio::io::duplex(64 * 1024);
        let (upstream, mut daemon_peer) = tokio::io::duplex(64 * 1024);
        let relay = tokio::spawn(bridge(client, upstream, proxy_state()));

        let body = serde_json::json!({"Image": "alpine"}).to_string();
        let create = format!(
            "POST /v1.47/containers/create HTTP/1.1\r\nHost: docker\r\nContent-Length: {}\r\n\r\n{}",
            body.len(),
            body
        );
        client_peer.write_all(create.as_bytes()).await.unwrap();
        let forwarded = read_request(&mut daemon_peer).await;
        let head_end = forwarded
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap()
            + 4;
        let document: Value = serde_json::from_slice(&forwarded[head_end..]).unwrap();
        let env = document["Env"].as_array().unwrap();
        assert!(env.contains(&Value::String(
            "HTTP_PROXY=http://proxy.example:7890".into()
        )));
        assert!(env.contains(&Value::String(
            "https_proxy=http://proxy.example:7890".into()
        )));
        assert!(env.contains(&Value::String("NO_PROXY=localhost,internal.example".into())));

        let response = b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nOK";
        daemon_peer.write_all(response).await.unwrap();
        let mut client_response = [0u8; 2];
        let mut skip = vec![0u8; response.len() - 2];
        client_peer.read_exact(&mut skip).await.unwrap();
        client_peer.read_exact(&mut client_response).await.unwrap();
        assert_eq!(&client_response, b"OK");

        let attach = "POST /v1.47/containers/example/attach?stream=1 HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\nContent-Length: 0\r\n\r\n";
        client_peer.write_all(attach.as_bytes()).await.unwrap();
        assert_eq!(read_request(&mut daemon_peer).await, attach.as_bytes());
        daemon_peer
            .write_all(b"HTTP/1.1 101 UPGRADED\r\n\r\n")
            .await
            .unwrap();
        let mut upgraded = [0u8; 25];
        client_peer.read_exact(&mut upgraded).await.unwrap();
        assert_eq!(&upgraded, b"HTTP/1.1 101 UPGRADED\r\n\r\n");

        client_peer.write_all(b"stdin\0\xff").await.unwrap();
        let mut stdin = [0u8; 7];
        daemon_peer.read_exact(&mut stdin).await.unwrap();
        assert_eq!(&stdin, b"stdin\0\xff");
        daemon_peer.write_all(b"stdout\0\xff").await.unwrap();
        let mut stdout = [0u8; 8];
        client_peer.read_exact(&mut stdout).await.unwrap();
        assert_eq!(&stdout, b"stdout\0\xff");

        client_peer.shutdown().await.unwrap();
        let mut eof = [0u8; 1];
        assert_eq!(daemon_peer.read(&mut eof).await.unwrap(), 0);
        daemon_peer.shutdown().await.unwrap();
        assert_eq!(client_peer.read(&mut eof).await.unwrap(), 0);
        relay.await.unwrap().unwrap();
    }
}

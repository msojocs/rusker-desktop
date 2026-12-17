//! Long-lived front for the DOOD Docker socket. Containers bind-mount the
//! socket file's inode, so the path they see must never be unlinked and
//! recreated while they run. The supervisor starts this forwarder before
//! dockerd (so containers restored at boot find a socket, not a missing path
//! that dockerd would turn into a directory), and it outlives the per-session
//! `--docker-listen` relay: each client is spliced to the relay's backend
//! socket, which may come and go freely.
use std::{
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::net::UnixStream,
    thread,
    time::{Duration, Instant},
};

use super::docker_listen::bind;

/// How long a client waits for the backend relay (session start-up or a
/// relay restart) before its connection is dropped.
const BACKEND_WAIT: Duration = Duration::from_secs(15);
const BACKEND_RETRY: Duration = Duration::from_millis(200);

fn connect_backend(backend: &str) -> io::Result<UnixStream> {
    let deadline = Instant::now() + BACKEND_WAIT;
    loop {
        match UnixStream::connect(backend) {
            Ok(stream) => return Ok(stream),
            Err(error) if Instant::now() >= deadline => return Err(error),
            Err(_) => thread::sleep(BACKEND_RETRY),
        }
    }
}

/// Copies until EOF, then half-closes the destination so upgraded
/// attach/exec streams can still drain in the other direction.
fn pipe(mut from: UnixStream, to: UnixStream) {
    let mut buffer = vec![0u8; 64 * 1024];
    let mut writer = &to;
    loop {
        match from.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                if writer.write_all(&buffer[..read]).is_err() {
                    let _ = from.shutdown(Shutdown::Both);
                    let _ = to.shutdown(Shutdown::Both);
                    return;
                }
            }
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => {
                let _ = to.shutdown(Shutdown::Both);
                return;
            }
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

fn serve(mut client: UnixStream, backend: &str) {
    // Docker clients always speak first. Waiting for the first bytes keeps
    // liveness probes (another forwarder checking this socket) from reaching
    // the backend as empty connections.
    let mut first = vec![0u8; 64 * 1024];
    let read = loop {
        match client.read(&mut first) {
            Ok(0) => return,
            Ok(read) => break read,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => return,
        }
    };
    let Ok(mut upstream) = connect_backend(backend) else {
        let _ = client.shutdown(Shutdown::Both);
        return;
    };
    if upstream.write_all(&first[..read]).is_err() {
        let _ = client.shutdown(Shutdown::Both);
        return;
    }
    drop(first);
    let (Ok(client_read), Ok(upstream_read)) = (client.try_clone(), upstream.try_clone()) else {
        return;
    };
    let requests = thread::spawn(move || pipe(client_read, upstream));
    pipe(upstream_read, client);
    let _ = requests.join();
}

pub(super) fn run(path: &str, backend: &str) -> io::Result<()> {
    // Another forwarder (from an earlier supervisor start) still owns the
    // socket; replacing it would orphan the inode running containers use.
    if UnixStream::connect(path).is_ok() {
        return Ok(());
    }
    let (listener, _socket) = bind(path)?;
    for stream in listener.incoming() {
        match stream {
            Ok(client) => {
                let backend = backend.to_owned();
                thread::spawn(move || serve(client, &backend));
            }
            Err(_) => thread::sleep(Duration::from_millis(100)),
        }
    }
    Ok(())
}

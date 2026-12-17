//! Forward relay for a local Docker API Unix socket. The helper owns the
//! listening socket inside the VM; every accepted client becomes an OPEN
//! stream to the backend, which applies the normal container proxy injection
//! before forwarding the connection to the real dockerd socket.
use std::{
    collections::HashMap,
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::{FileTypeExt, MetadataExt, PermissionsExt},
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    sync::{mpsc, Arc, Condvar, Mutex},
    thread,
    time::Duration,
};

use super::{send, signal, CLOSE, CREDIT, DATA, EOF, HEADER_LEN, MAX_PAYLOAD, OPEN, READY, WINDOW};

type Registry = Arc<Mutex<HashMap<u32, Arc<Connection>>>>;

enum Input {
    Data(Vec<u8>),
    Eof,
}

struct State {
    socket: Option<UnixStream>,
    closed: bool,
    read_eof: bool,
    write_eof: bool,
    credits: usize,
}

struct Connection {
    state: Mutex<State>,
    credit: Condvar,
    input: mpsc::SyncSender<Input>,
}

pub(super) struct SocketPath {
    path: PathBuf,
    dev: u64,
    ino: u64,
}

impl Drop for SocketPath {
    fn drop(&mut self) {
        let Ok(metadata) = fs::symlink_metadata(&self.path) else {
            return;
        };
        if metadata.dev() == self.dev && metadata.ino() == self.ino {
            let _ = fs::remove_file(&self.path);
        }
    }
}

fn close(registry: &Registry, id: u32) {
    let connection = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id);
    if let Some(connection) = connection {
        let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        if let Some(socket) = &state.socket {
            let _ = socket.shutdown(Shutdown::Both);
        }
        connection.credit.notify_all();
        signal(CLOSE, id);
    }
}

fn half_closed(registry: &Registry, id: u32, connection: &Connection, read: bool) {
    let both = {
        let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
        if read {
            state.read_eof = true;
        } else {
            state.write_eof = true;
        }
        state.read_eof && state.write_eof
    };
    if both {
        close(registry, id);
    }
}

fn pump_read(registry: Registry, id: u32, mut reader: UnixStream, connection: Arc<Connection>) {
    let mut frame = vec![0u8; HEADER_LEN + MAX_PAYLOAD];
    loop {
        {
            let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
            while state.credits == 0 && !state.closed {
                state = connection
                    .credit
                    .wait(state)
                    .unwrap_or_else(|p| p.into_inner());
            }
            if state.closed {
                return;
            }
            state.credits -= 1;
        }
        match reader.read(&mut frame[HEADER_LEN..]) {
            Ok(0) => {
                signal(EOF, id);
                half_closed(&registry, id, &connection, true);
                return;
            }
            Ok(read) => send(&mut frame[..HEADER_LEN + read], DATA, id),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
                state.credits += 1;
            }
            Err(_) => {
                close(&registry, id);
                return;
            }
        }
    }
}

fn pump_write(
    registry: Registry,
    id: u32,
    mut writer: UnixStream,
    connection: Arc<Connection>,
    rx: mpsc::Receiver<Input>,
) {
    loop {
        if connection
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .closed
        {
            return;
        }
        let message = match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(message) => message,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return,
        };
        match message {
            Input::Data(data) => {
                if writer.write_all(&data).is_err() {
                    close(&registry, id);
                    return;
                }
                signal(CREDIT, id);
            }
            Input::Eof => {
                if writer.shutdown(Shutdown::Write).is_err() {
                    close(&registry, id);
                    return;
                }
                half_closed(&registry, id, &connection, false);
                return;
            }
        }
    }
}

fn accept(listener: UnixListener, registry: Registry) {
    let mut next_id: u32 = 1;
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let (Ok(reader), Ok(writer), Ok(socket)) =
            (stream.try_clone(), stream.try_clone(), stream.try_clone())
        else {
            let _ = stream.shutdown(Shutdown::Both);
            continue;
        };
        let (tx, rx) = mpsc::sync_channel(WINDOW + 1);
        let connection = Arc::new(Connection {
            state: Mutex::new(State {
                socket: Some(socket),
                closed: false,
                read_eof: false,
                write_eof: false,
                credits: WINDOW,
            }),
            credit: Condvar::new(),
            input: tx,
        });
        let id = {
            let mut entries = registry.lock().unwrap_or_else(|p| p.into_inner());
            let mut id = next_id;
            while id == 0 || entries.contains_key(&id) {
                id = id.wrapping_add(1);
            }
            next_id = id.wrapping_add(1);
            if next_id == 0 {
                next_id = 1;
            }
            entries.insert(id, connection.clone());
            id
        };
        signal(OPEN, id);
        let reader_registry = registry.clone();
        let reader_connection = connection.clone();
        thread::spawn(move || pump_read(reader_registry, id, reader, reader_connection));
        let writer_registry = registry.clone();
        thread::spawn(move || pump_write(writer_registry, id, writer, connection, rx));
    }
}

/// Binds a world-accessible Unix socket at `path`, replacing a stale socket
/// or an empty directory. dockerd creates a directory at a missing `-v` bind
/// source, so a container started before the socket existed must not block
/// the listener forever.
pub(super) fn bind(path: &str) -> io::Result<(UnixListener, SocketPath)> {
    let path_ref = Path::new(path);
    if let Some(parent) = path_ref
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        if !parent.exists() {
            fs::create_dir_all(parent)?;
            fs::set_permissions(parent, fs::Permissions::from_mode(0o755))?;
        }
    }
    match fs::symlink_metadata(path_ref) {
        Ok(metadata) if metadata.file_type().is_socket() => fs::remove_file(path_ref)?,
        Ok(metadata) if metadata.is_dir() && fs::read_dir(path_ref)?.next().is_none() => {
            fs::remove_dir(path_ref)?
        }
        Ok(_) => {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("refusing to replace non-socket path {path}"),
            ))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    let listener = UnixListener::bind(path_ref)?;
    fs::set_permissions(path_ref, fs::Permissions::from_mode(0o666))?;
    let metadata = fs::symlink_metadata(path_ref)?;
    Ok((
        listener,
        SocketPath {
            path: path_ref.to_owned(),
            dev: metadata.dev(),
            ino: metadata.ino(),
        },
    ))
}

fn forward(input: &mut impl Read, registry: &Registry) -> io::Result<()> {
    loop {
        let mut header = [0u8; HEADER_LEN];
        input.read_exact(&mut header)?;
        let kind = header[0];
        let id = u32::from_be_bytes(header[1..5].try_into().unwrap());
        let len = u32::from_be_bytes(header[5..9].try_into().unwrap()) as usize;
        if len > MAX_PAYLOAD
            || id == 0
            || !matches!(kind, DATA | EOF | CLOSE | CREDIT)
            || (kind != DATA && len != 0)
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid Docker socket proxy frame",
            ));
        }
        let mut payload = vec![0u8; len];
        input.read_exact(&mut payload)?;
        if kind == CLOSE {
            close(registry, id);
            continue;
        }
        let connection = registry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(&id)
            .cloned();
        let Some(connection) = connection else {
            continue;
        };
        if kind == CREDIT {
            let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.credits >= WINDOW {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "excess Docker socket proxy credits",
                ));
            }
            state.credits += 1;
            connection.credit.notify_one();
        } else {
            let message = if kind == DATA {
                Input::Data(payload)
            } else {
                Input::Eof
            };
            if connection.input.try_send(message).is_err() {
                close(registry, id);
            }
        }
    }
}

pub(super) fn run(mut input: impl Read, path: &str) -> io::Result<()> {
    let registry = Registry::default();
    let (listener, socket) = bind(path)?;
    let accept_registry = registry.clone();
    thread::spawn(move || accept(listener, accept_registry));
    signal(READY, 0);
    let result = forward(&mut input, &registry);
    let ids: Vec<_> = registry
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .keys()
        .copied()
        .collect();
    for id in ids {
        close(&registry, id);
    }
    drop(socket);
    result
}

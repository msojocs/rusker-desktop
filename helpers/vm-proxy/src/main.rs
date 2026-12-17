//! VM side of the Rusker Desktop Engine proxy relay (the counterpart of the
//! endpoint behind Docker Desktop's `http.docker.internal:3128`).
//!
//! Usage: `rusker-vm-proxy <port>`. Listens on `127.0.0.1:<port>` inside the
//! WSL2 VM and multiplexes every accepted connection over stdin/stdout, which
//! the Windows backend holds through a `wsl.exe` session. Frames are
//! `kind: u8, id: u32 BE, len: u32 BE, payload` (see
//! `src/runtime_host/mux_frame.rs` in the main crate):
//!
//! - VM -> Windows: `READY` once listening, `OPEN` per accepted connection,
//!   `DATA`, `EOF` (the client half-closed), `CLOSE` (the socket failed or both
//!   directions ended), `CREDIT` (one per consumed inbound `DATA` frame).
//! - Windows -> VM: `DATA`, `EOF` (half-close towards the client), `CLOSE`,
//!   `CREDIT` (one per consumed outbound `DATA` frame).
//!
//! HTTP proxy mode, `--docker-api` mode, and `--docker-listen <socket>` mode
//! use a bounded `WINDOW`-frame credit window in each direction and dedicated
//! per-connection reader/writer threads, so a slow socket never blocks the
//! shared frame dispatcher. Exits when stdin closes, i.e. when the backend goes
//! away.

mod docker_api;
mod docker_forward;
mod docker_listen;

use std::{
    collections::HashMap,
    fs::{self, File},
    io::{self, BufReader, Read, Write},
    mem::ManuallyDrop,
    net::{Shutdown, TcpListener, TcpStream},
    os::fd::FromRawFd,
    process,
    sync::{mpsc, Arc, Condvar, Mutex, OnceLock},
    thread,
    time::Duration,
};

const OPEN: u8 = 1;
const DATA: u8 = 2;
const EOF: u8 = 3;
const CLOSE: u8 = 4;
const READY: u8 = 5;
// One credit per consumed DATA frame, WINDOW initially in each direction.
const CREDIT: u8 = 6;
const HEADER_LEN: usize = 9;
const MAX_PAYLOAD: usize = 256 * 1024;
const WINDOW: usize = 8;
const PIDFILE: &str = "/run/rusker-vm-proxy.pid";
/// In every command line of this program; identifies a stale instance.
const NAME: &str = "rusker-vm-proxy";

enum Inbound {
    Data(Vec<u8>),
    Eof,
}

struct ProxyState {
    stream: TcpStream,
    closed: bool,
    read_eof: bool,
    write_eof: bool,
    credits: usize,
}

struct ProxyConnection {
    state: Mutex<ProxyState>,
    credit: Condvar,
    input: mpsc::SyncSender<Inbound>,
}

type Connections = Mutex<HashMap<u32, Arc<ProxyConnection>>>;

fn connections() -> &'static Connections {
    static CONNECTIONS: OnceLock<Connections> = OnceLock::new();
    CONNECTIONS.get_or_init(Connections::default)
}

/// Raw stdout: frames are written whole under the lock, unbuffered.
fn output() -> &'static Mutex<ManuallyDrop<File>> {
    static OUTPUT: OnceLock<Mutex<ManuallyDrop<File>>> = OnceLock::new();
    // SAFETY: fd 1 stays open for the life of the process and is only
    // written through this handle; ManuallyDrop never closes it.
    OUTPUT.get_or_init(|| Mutex::new(ManuallyDrop::new(unsafe { File::from_raw_fd(1) })))
}

/// Writes one frame whose payload is already in `frame[HEADER_LEN..]`.
/// A broken stdout means the backend is gone: exit.
fn send(frame: &mut [u8], kind: u8, id: u32) {
    let len = (frame.len() - HEADER_LEN) as u32;
    frame[0] = kind;
    frame[1..5].copy_from_slice(&id.to_be_bytes());
    frame[5..9].copy_from_slice(&len.to_be_bytes());
    let mut out = output().lock().unwrap_or_else(|p| p.into_inner());
    if out.write_all(frame).is_err() {
        process::exit(0);
    }
}

fn signal(kind: u8, id: u32) {
    send(&mut [0u8; HEADER_LEN], kind, id);
}

/// Forgets a connection, closes its socket, wakes any blocked credit waiter,
/// and notifies Windows exactly once.
fn drop_connection(id: u32) {
    let removed = connections()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .remove(&id);
    if let Some(connection) = removed {
        let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
        state.closed = true;
        let _ = state.stream.shutdown(Shutdown::Both);
        connection.credit.notify_all();
        signal(CLOSE, id);
    }
}

fn half_closed(id: u32, connection: &ProxyConnection, read: bool) {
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
        drop_connection(id);
    }
}

/// Client -> Windows for one connection, bounded by the peer's credit window.
fn pump_read(id: u32, mut reader: TcpStream, connection: Arc<ProxyConnection>) {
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
                half_closed(id, &connection, true);
                return;
            }
            Ok(read) => send(&mut frame[..HEADER_LEN + read], DATA, id),
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {
                let mut state = connection.state.lock().unwrap_or_else(|p| p.into_inner());
                state.credits += 1;
            }
            Err(_) => {
                drop_connection(id);
                return;
            }
        }
    }
}

/// Windows -> Client for one connection; runs on its own thread so a stalled
/// client socket never blocks the stdin frame dispatcher.
fn pump_write(
    id: u32,
    mut writer: TcpStream,
    connection: Arc<ProxyConnection>,
    rx: mpsc::Receiver<Inbound>,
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
            Inbound::Data(data) => {
                if writer.write_all(&data).is_err() {
                    drop_connection(id);
                    return;
                }
                signal(CREDIT, id);
            }
            Inbound::Eof => {
                if writer.shutdown(Shutdown::Write).is_err() {
                    drop_connection(id);
                    return;
                }
                half_closed(id, &connection, false);
                return;
            }
        }
    }
}

fn accept(listener: TcpListener) {
    let mut next_id: u32 = 1;
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => stream,
            Err(_) => {
                thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        let _ = stream.set_nodelay(true);
        let (Ok(reader), Ok(writer)) = (stream.try_clone(), stream.try_clone()) else {
            let _ = stream.shutdown(Shutdown::Both);
            continue;
        };
        let (tx, rx) = mpsc::sync_channel(WINDOW + 1); // DATA window plus EOF
        let connection = Arc::new(ProxyConnection {
            state: Mutex::new(ProxyState {
                stream,
                closed: false,
                read_eof: false,
                write_eof: false,
                credits: WINDOW,
            }),
            credit: Condvar::new(),
            input: tx,
        });
        let id = {
            let mut entries = connections().lock().unwrap_or_else(|p| p.into_inner());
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
        // OPEN goes out before either worker can emit DATA/CREDIT/CLOSE.
        signal(OPEN, id);
        let reader_conn = connection.clone();
        thread::spawn(move || pump_read(id, reader, reader_conn));
        thread::spawn(move || pump_write(id, writer, connection, rx));
    }
}

/// Stops an instance left over from an earlier backend session, which
/// would still hold the port.
fn stop_stale() {
    let Ok(text) = fs::read_to_string(PIDFILE) else {
        return;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return;
    };
    if pid == process::id() {
        return;
    }
    let ours = fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmdline| {
            cmdline
                .windows(NAME.len())
                .any(|window| window == NAME.as_bytes())
        })
        .unwrap_or(false);
    if ours {
        let _ = process::Command::new("kill").arg(pid.to_string()).status();
        thread::sleep(Duration::from_millis(300));
    }
}

fn listen(port: u16) -> TcpListener {
    // std sets SO_REUSEADDR on Unix listeners.
    let mut attempt = 0;
    loop {
        match TcpListener::bind(("127.0.0.1", port)) {
            Ok(listener) => return listener,
            Err(error) if attempt >= 9 => {
                eprintln!("无法监听 127.0.0.1:{port}：{error}");
                process::exit(1);
            }
            Err(_) => {
                attempt += 1;
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

fn main() {
    // No listener/PID file in Docker API mode: HTTP proxy instances must not
    // terminate this independent reverse relay (or vice versa).
    if std::env::args().nth(1).as_deref() == Some("--docker-api") {
        let socket = std::env::args()
            .nth(2)
            .unwrap_or_else(|| "/var/run/docker.sock".into());
        if let Err(error) = docker_api::run(io::stdin().lock(), &socket) {
            if error.kind() != io::ErrorKind::UnexpectedEof {
                eprintln!("Docker API relay: {error}");
                process::exit(1);
            }
        }
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--docker-listen") {
        let socket = std::env::args()
            .nth(2)
            .unwrap_or_else(|| "/run/rusker/docker-proxy-backend.sock".into());
        if let Err(error) = docker_listen::run(io::stdin().lock(), &socket) {
            if error.kind() != io::ErrorKind::UnexpectedEof {
                eprintln!("Docker socket proxy: {error}");
                process::exit(1);
            }
        }
        return;
    }
    if std::env::args().nth(1).as_deref() == Some("--docker-forward") {
        let mut args = std::env::args().skip(2);
        let socket = args
            .next()
            .unwrap_or_else(|| "/run/rusker/docker-proxy.sock".into());
        let backend = args
            .next()
            .unwrap_or_else(|| "/run/rusker/docker-proxy-backend.sock".into());
        if let Err(error) = docker_forward::run(&socket, &backend) {
            eprintln!("Docker socket forwarder: {error}");
            process::exit(1);
        }
        return;
    }
    let Some(port) = std::env::args()
        .nth(1)
        .and_then(|arg| arg.parse::<u16>().ok())
    else {
        eprintln!("用法：{NAME} <端口>");
        process::exit(2);
    };
    stop_stale();
    let listener = listen(port);
    let _ = fs::write(PIDFILE, format!("{}\n", process::id()));
    thread::spawn(move || accept(listener));
    signal(READY, 0);

    // SAFETY: fd 0 is only read here and never closed.
    let stdin = ManuallyDrop::new(unsafe { File::from_raw_fd(0) });
    let mut input = BufReader::with_capacity(HEADER_LEN + MAX_PAYLOAD, &*stdin);
    let mut header = [0u8; HEADER_LEN];
    loop {
        if input.read_exact(&mut header).is_err() {
            process::exit(0);
        }
        let kind = header[0];
        let id = u32::from_be_bytes([header[1], header[2], header[3], header[4]]);
        let len = u32::from_be_bytes([header[5], header[6], header[7], header[8]]) as usize;
        if len > MAX_PAYLOAD
            || id == 0
            || !matches!(kind, DATA | EOF | CLOSE | CREDIT)
            || (kind != DATA && len != 0)
        {
            eprintln!("非法代理帧：kind={kind} id={id} len={len}");
            process::exit(1);
        }
        let mut payload = vec![0u8; len];
        if input.read_exact(&mut payload).is_err() {
            process::exit(0);
        }
        if kind == CLOSE {
            drop_connection(id);
            continue;
        }
        let connection = connections()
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
                eprintln!("代理流 {id} 超出流控窗口");
                process::exit(1);
            }
            state.credits += 1;
            connection.credit.notify_one();
        } else {
            let message = if kind == DATA {
                Inbound::Data(payload)
            } else {
                Inbound::Eof
            };
            if connection.input.try_send(message).is_err() {
                drop_connection(id);
            }
        }
    }
}

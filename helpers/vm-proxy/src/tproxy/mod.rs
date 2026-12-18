//! `rusker-vm-proxy --tproxy <engine relay port>`: transparent proxy for
//! containers, routed by domain rules.
//!
//! ```text
//! container: getaddrinfo("example.com")
//!   → eBPF (connect4/sendmsg4) sends the DNS query to this helper
//!   → a PROXY rule matches: answer 198.18.x.y (fake IP), remember the name
//! container: connect(198.18.x.y:443)
//!   → eBPF rewrites it to the relay, sock_ops records the original target
//!   → relay: fake IP → example.com → CONNECT example.com:443 on the Engine
//!     relay (127.0.0.1:23128) with the containers profile → Windows applies
//!     the container proxy setting (or connects directly)
//! ```
//!
//! DIRECT names get real answers from the VM's resolvers and their traffic
//! never leaves the kernel fast path. Connections to literal addresses are
//! redirected only when an IP rule (or the default action) proxies them;
//! the relay then sniffs TLS SNI / HTTP Host to apply domain rules and to
//! hand the name to the proxy.
//!
//! The desktop app drives the helper over stdin with blocks of lines
//! (`default <action>`, `rule <fields>` repeated, `commit`; see `rules`);
//! the helper reports `ready` and `error <message>` lines on stdout, plus
//! one line per connection event of the relay (tab-separated):
//!
//! ```text
//! open   id  source-ip  container  host  port  rule-index|-  action
//! up     id                                 (upstream connected)
//! stat   id  sent  received                 (at most once a second)
//! close  id  sent  received  [error]
//! ```
//!
//! Connections kept direct in the kernel never reach the relay and are not
//! reported. The helper exits when stdin closes; the eBPF programs are
//! attached through `bpf_link`s and detach with it, so containers fall back
//! to normal networking.

pub mod bpf;
pub mod containers;
pub mod dns;
pub mod rules;
pub mod sniff;

use std::{
    collections::HashMap,
    io::{self, BufRead, Read, Write},
    net::{Ipv4Addr, Shutdown, SocketAddr, SocketAddrV4, TcpListener, TcpStream, UdpSocket},
    process::{self, Command},
    sync::{
        atomic::{AtomicU64, AtomicUsize, Ordering},
        Arc, Mutex, OnceLock, RwLock,
    },
    thread,
    time::{Duration, Instant},
};

use bpf::{Config, Datapath};
use containers::Containers;
use dns::{Answer, FakePool};
use rules::{Action, Conn, RuleSet};
use sniff::Sniff;

/// Address of the relay and DNS server: on the VM's `lo`, reached by
/// containers through their default gateway. Outside the fake-IP range.
pub const RELAY_IP: Ipv4Addr = Ipv4Addr::new(198, 19, 0, 1);
pub const RELAY_PORT: u16 = 23129;
pub const DNS_PORT: u16 = 23053;
/// Fake-IP range, like mihomo's default `198.18.0.1/16`.
pub const FAKE_NET: Ipv4Addr = Ipv4Addr::new(198, 18, 0, 0);
pub const FAKE_PREFIX: u8 = 16;

const PIDFILE: &str = "/run/rusker-vm-proxy-tproxy.pid";
const CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const SNIFF_TIMEOUT: Duration = Duration::from_millis(300);
const MAX_DNS_IN_FLIGHT: usize = 256;
const THREAD_STACK: usize = 256 * 1024;

struct Shared {
    rules: RwLock<Arc<RuleSet>>,
    fake: Mutex<FakePool>,
    datapath: OnceLock<Datapath>,
    engine_port: u16,
    dns_in_flight: AtomicUsize,
    containers: Containers,
    connections: Mutex<HashMap<u64, Arc<Traffic>>>,
    next_connection: AtomicU64,
}

/// Bytes relayed for one connection, and what was last reported.
#[derive(Default)]
struct Traffic {
    sent: AtomicU64,
    received: AtomicU64,
    reported: Mutex<(u64, u64)>,
}

impl Traffic {
    fn totals(&self) -> (u64, u64) {
        (
            self.sent.load(Ordering::Relaxed),
            self.received.load(Ordering::Relaxed),
        )
    }
}

impl Shared {
    fn rules(&self) -> Arc<RuleSet> {
        self.rules.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

fn report(line: &str) {
    let mut out = io::stdout().lock();
    let _ = writeln!(out, "{}", line.replace(['\n', '\r'], " "));
    let _ = out.flush();
}

/// Tab-separated event line; fields never contain tabs or newlines.
fn event(fields: &[&str]) {
    let fields: Vec<String> = fields
        .iter()
        .map(|field| field.replace(['\t', '\n', '\r'], " "))
        .collect();
    report(&fields.join("\t"));
}

fn fail(message: &str) -> ! {
    report(&format!("error {message}"));
    process::exit(1);
}

fn spawn(name: &str, body: impl FnOnce() + Send + 'static) {
    let _ = thread::Builder::new()
        .name(name.into())
        .stack_size(THREAD_STACK)
        .spawn(body);
}

/// Reads one configuration block; None at EOF.
fn read_block(input: &mut impl BufRead) -> Option<Result<RuleSet, String>> {
    let mut set = RuleSet::default();
    let mut error = None;
    let mut line = String::new();
    loop {
        line.clear();
        if input.read_line(&mut line).ok()? == 0 {
            return None;
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line == "commit" {
            break;
        }
        if let Some(value) = line.strip_prefix("default ") {
            match Action::parse(value) {
                Some(action) => set.default = action,
                None => error = Some(format!("unknown default action {value}")),
            }
        } else if let Some(rule) = line.strip_prefix("rule ") {
            match rules::parse_rule_line(rule) {
                Ok(rule) => set.rules.push(rule),
                Err(kind) => error = error.or(Some(format!("rule {rule}: {kind}"))),
            }
        }
    }
    Some(match error {
        Some(error) => Err(error),
        None => Ok(set),
    })
}

fn kernel_config(rules: &RuleSet, host_netns: u64) -> Config {
    let mut flags = bpf::FLAG_ENABLED | bpf::FLAG_DNS;
    if rules.kernel_default_relay() {
        flags |= bpf::FLAG_DEFAULT_PROXY;
    }
    Config {
        flags,
        relay_ip: RELAY_IP,
        relay_port: RELAY_PORT,
        dns_port: DNS_PORT,
        host_netns,
        fake_net: FAKE_NET,
        fake_prefix: FAKE_PREFIX,
    }
}

/// Brings the kernel IP rule table in line with `rules`.
fn sync_ip_rules(
    datapath: &Datapath,
    rules: &RuleSet,
    installed: &mut HashMap<(Ipv4Addr, u8), u8>,
) -> io::Result<()> {
    let entries = rules.kernel_entries().map_err(|count| {
        io::Error::other(format!(
            "地址规则展开为 {count} 个网段，超过上限 {}",
            rules::MAX_KERNEL_ENTRIES
        ))
    })?;
    let desired: HashMap<(Ipv4Addr, u8), u8> = entries
        .into_iter()
        .map(|(network, prefix, code)| ((network, prefix), code))
        .collect();
    for key in installed.keys() {
        if !desired.contains_key(key) {
            datapath.remove_rule(key.0, key.1);
        }
    }
    for (&(network, prefix), &code) in &desired {
        if installed.get(&(network, prefix)) != Some(&code) {
            datapath.set_rule(network, prefix, code)?;
        }
    }
    *installed = desired;
    Ok(())
}

/// Stops an instance left over from an earlier session (it holds the ports).
fn stop_stale() {
    let Ok(text) = std::fs::read_to_string(PIDFILE) else {
        return;
    };
    let Ok(pid) = text.trim().parse::<u32>() else {
        return;
    };
    if pid == process::id() {
        return;
    }
    let ours = std::fs::read(format!("/proc/{pid}/cmdline"))
        .map(|cmdline| {
            cmdline
                .windows(b"--tproxy".len())
                .any(|window| window == b"--tproxy")
        })
        .unwrap_or(false);
    if ours {
        let _ = Command::new("kill").arg(pid.to_string()).status();
        thread::sleep(Duration::from_millis(300));
    }
}

fn bind_with_retry<T>(what: &str, bind: impl Fn() -> io::Result<T>) -> T {
    let mut attempt = 0;
    loop {
        match bind() {
            Ok(value) => return value,
            Err(error) if attempt >= 9 => fail(&format!("无法监听 {what}：{error}")),
            Err(_) => {
                attempt += 1;
                thread::sleep(Duration::from_millis(500));
            }
        }
    }
}

pub fn run(engine_port: u16) -> ! {
    let stdin = io::stdin();
    let mut input = stdin.lock();
    let first = match read_block(&mut input) {
        None => process::exit(0),
        Some(Ok(rules)) => rules,
        Some(Err(error)) => fail(&error),
    };

    stop_stale();
    let address = format!("{RELAY_IP}/32");
    match Command::new("ip")
        .args(["addr", "replace", &address, "dev", "lo"])
        .status()
    {
        Ok(status) if status.success() => {}
        Ok(status) => fail(&format!("无法为 lo 添加 {address}：ip 退出码 {status}")),
        Err(error) => fail(&format!("无法运行 ip：{error}")),
    }
    let dns_udp = bind_with_retry("DNS (UDP)", || UdpSocket::bind((RELAY_IP, DNS_PORT)));
    let dns_tcp = bind_with_retry("DNS (TCP)", || TcpListener::bind((RELAY_IP, DNS_PORT)));
    let relay = bind_with_retry("relay", || TcpListener::bind((RELAY_IP, RELAY_PORT)));
    let _ = std::fs::write(PIDFILE, format!("{}\n", process::id()));

    let host_netns = bpf::netns_cookie().unwrap_or_else(|error| {
        fail(&format!(
            "无法读取网络命名空间 cookie（需要 Linux 5.14+）：{error}"
        ))
    });
    let shared = Arc::new(Shared {
        rules: RwLock::new(Arc::new(first.clone())),
        fake: Mutex::new(FakePool::new(FAKE_NET, FAKE_PREFIX)),
        datapath: OnceLock::new(),
        engine_port,
        dns_in_flight: AtomicUsize::new(0),
        containers: Containers::default(),
        connections: Mutex::default(),
        next_connection: AtomicU64::new(1),
    });

    // Listeners first: the moment the programs attach, traffic arrives.
    {
        let shared = shared.clone();
        spawn("dns-udp", move || serve_dns_udp(dns_udp, shared));
    }
    {
        let shared = shared.clone();
        spawn("dns-tcp", move || serve_dns_tcp(dns_tcp, shared));
    }
    let datapath = Datapath::load(&kernel_config(&first, host_netns))
        .unwrap_or_else(|error| fail(&error.to_string()));
    let mut installed = HashMap::new();
    if let Err(error) = sync_ip_rules(&datapath, &first, &mut installed) {
        fail(&format!("写入 IP 规则失败：{error}"));
    }
    let _ = shared.datapath.set(datapath);
    {
        let shared = shared.clone();
        spawn("relay", move || serve_relay(relay, shared));
    }
    {
        let shared = shared.clone();
        spawn("traffic", move || report_traffic(&shared));
    }
    report("ready");

    loop {
        match read_block(&mut input) {
            None => process::exit(0),
            Some(Err(error)) => report(&format!("error {error}")),
            Some(Ok(rules)) => {
                let datapath = shared.datapath.get().expect("datapath loaded");
                let applied = datapath
                    .set_config(&kernel_config(&rules, host_netns))
                    .and_then(|()| sync_ip_rules(datapath, &rules, &mut installed));
                *shared.rules.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(rules);
                match applied {
                    Ok(()) => report("ready"),
                    Err(error) => report(&format!("error 更新 eBPF 规则失败：{error}")),
                }
            }
        }
    }
}

fn local_answer(query: &[u8], shared: &Shared) -> Answer {
    let rules = shared.rules();
    let mut fake = shared.fake.lock().unwrap_or_else(|p| p.into_inner());
    dns::answer(query, &rules, &mut fake)
}

fn serve_dns_udp(socket: UdpSocket, shared: Arc<Shared>) {
    let socket = Arc::new(socket);
    let mut buffer = vec![0u8; 4096];
    loop {
        let Ok((length, client)) = socket.recv_from(&mut buffer) else {
            continue;
        };
        let query = buffer[..length].to_vec();
        match local_answer(&query, &shared) {
            Answer::Local(reply) => {
                let _ = socket.send_to(&reply, client);
            }
            Answer::Forward => {
                if shared.dns_in_flight.fetch_add(1, Ordering::AcqRel) >= MAX_DNS_IN_FLIGHT {
                    shared.dns_in_flight.fetch_sub(1, Ordering::AcqRel);
                    continue;
                }
                let socket = socket.clone();
                let shared = shared.clone();
                spawn("dns-forward", move || {
                    if let Some(reply) = dns::forward_udp(&query) {
                        let _ = socket.send_to(&reply, client);
                    }
                    shared.dns_in_flight.fetch_sub(1, Ordering::AcqRel);
                });
            }
        }
    }
}

fn serve_dns_tcp(listener: TcpListener, shared: Arc<Shared>) {
    for stream in listener.incoming() {
        let Ok(mut stream) = stream else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let shared = shared.clone();
        spawn("dns-tcp-conn", move || {
            let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
            while let Ok(query) = dns::read_tcp_message(&mut stream) {
                let reply = match local_answer(&query, &shared) {
                    Answer::Local(reply) => Some(reply),
                    Answer::Forward => dns::forward_tcp(&query),
                };
                let Some(reply) = reply else {
                    break;
                };
                let mut framed = (reply.len() as u16).to_be_bytes().to_vec();
                framed.extend_from_slice(&reply);
                if stream.write_all(&framed).is_err() {
                    break;
                }
            }
        });
    }
}

fn serve_relay(listener: TcpListener, shared: Arc<Shared>) {
    for stream in listener.incoming() {
        let Ok(stream) = stream else {
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let shared = shared.clone();
        spawn("relay-conn", move || relay(stream, &shared));
    }
}

/// Host name the client is about to talk to, if it says so quickly.
fn sniff_name(stream: &TcpStream) -> Option<String> {
    let deadline = Instant::now() + SNIFF_TIMEOUT;
    let mut buffer = [0u8; 4096];
    let name = loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() || stream.set_read_timeout(Some(remaining)).is_err() {
            break None;
        }
        match stream.peek(&mut buffer) {
            Ok(0) | Err(_) => break None,
            Ok(length) => match sniff::sniff(&buffer[..length]) {
                Sniff::Found(name) => break Some(name),
                Sniff::NotFound => break None,
                Sniff::NeedMore if length == buffer.len() => break None,
                Sniff::NeedMore => thread::sleep(Duration::from_millis(10)),
            },
        }
    };
    let _ = stream.set_read_timeout(None);
    name
}

/// Reports changed byte counts of open connections once a second.
fn report_traffic(shared: &Shared) {
    loop {
        thread::sleep(Duration::from_secs(1));
        let open: Vec<(u64, Arc<Traffic>)> = shared
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|(id, traffic)| (*id, traffic.clone()))
            .collect();
        for (id, traffic) in open {
            let totals = traffic.totals();
            let mut reported = traffic.reported.lock().unwrap_or_else(|p| p.into_inner());
            if *reported != totals {
                *reported = totals;
                event(&[
                    "stat",
                    &id.to_string(),
                    &totals.0.to_string(),
                    &totals.1.to_string(),
                ]);
            }
        }
    }
}

/// One relayed connection in the event stream; reports `close` when
/// dropped.
struct Tracked<'a> {
    shared: &'a Shared,
    id: u64,
    traffic: Arc<Traffic>,
    error: Option<String>,
}

impl<'a> Tracked<'a> {
    fn open(shared: &'a Shared, fields: [&str; 6]) -> Self {
        let id = shared.next_connection.fetch_add(1, Ordering::Relaxed);
        let traffic = Arc::new(Traffic::default());
        shared
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(id, traffic.clone());
        let id_text = id.to_string();
        let [source, container, host, port, rule, action] = fields;
        event(&[
            "open", &id_text, source, container, host, port, rule, action,
        ]);
        Self {
            shared,
            id,
            traffic,
            error: None,
        }
    }
}

impl Drop for Tracked<'_> {
    fn drop(&mut self) {
        self.shared
            .connections
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.id);
        let (sent, received) = self.traffic.totals();
        let (id, sent, received) = (self.id.to_string(), sent.to_string(), received.to_string());
        let mut fields = vec!["close", &id, &sent, &received];
        if let Some(error) = &self.error {
            fields.push(error);
        }
        event(&fields);
    }
}

fn relay(client: TcpStream, shared: &Shared) {
    let Ok(SocketAddr::V4(peer)) = client.peer_addr() else {
        return;
    };
    let Some(datapath) = shared.datapath.get() else {
        return;
    };
    let Some(original) = datapath.take_original(peer) else {
        return;
    };
    let rules = shared.rules();
    let fake_name = {
        let fake = shared.fake.lock().unwrap_or_else(|p| p.into_inner());
        if fake.contains(*original.ip()) {
            // Unknown fake address (helper restarted since the lookup): the
            // client resolves again on its next attempt (TTL 1s).
            match fake.name_of(*original.ip()) {
                Some(name) => Some(name),
                None => return,
            }
        } else {
            None
        }
    };
    let container = shared.containers.name_of(*peer.ip());
    let is_fake = fake_name.is_some();
    let name = match fake_name {
        Some(name) => Some(name),
        None => sniff_name(&client),
    };
    let decision = rules.decide(&Conn {
        container: container.as_deref(),
        name: name.as_deref(),
        ip: (!is_fake).then_some(*original.ip()),
        port: original.port(),
    });
    let host = name.clone().unwrap_or_else(|| original.ip().to_string());
    let rule = decision
        .rule
        .map_or("-".to_string(), |index| index.to_string());
    let mut tracked = Tracked::open(
        shared,
        [
            &peer.ip().to_string(),
            container.as_deref().unwrap_or(""),
            &host,
            &original.port().to_string(),
            &rule,
            &decision.action.to_text(),
        ],
    );
    let upstream = match decision.action {
        Action::Block => Err("blocked".to_string()),
        Action::Direct => direct(name.as_deref(), original, is_fake),
        Action::Proxy(server) => {
            via_engine_relay(shared.engine_port, server, &host, original.port())
        }
    };
    match upstream {
        Ok(upstream) => {
            event(&["up", &tracked.id.to_string()]);
            splice(client, upstream, &tracked.traffic);
        }
        Err(error) => {
            tracked.error = Some(error);
            let _ = client.shutdown(Shutdown::Both);
        }
    }
}

/// Connects from the VM itself; fake addresses are resolved for real first.
fn direct(name: Option<&str>, original: SocketAddrV4, is_fake: bool) -> Result<TcpStream, String> {
    let address = if is_fake {
        let name = name.unwrap_or_default();
        let ip = dns::resolve(name).ok_or_else(|| format!("无法解析 {name}"))?;
        SocketAddr::V4(SocketAddrV4::new(ip, original.port()))
    } else {
        SocketAddr::V4(original)
    };
    let stream =
        TcpStream::connect_timeout(&address, CONNECT_TIMEOUT).map_err(|error| error.to_string())?;
    let _ = stream.set_nodelay(true);
    Ok(stream)
}

/// `CONNECT host:port` through the Engine relay naming the proxy server,
/// so Windows connects through that server.
fn via_engine_relay(
    port: u16,
    server: u32,
    host: &str,
    target_port: u16,
) -> Result<TcpStream, String> {
    let relay = SocketAddr::from((Ipv4Addr::LOCALHOST, port));
    let mut stream =
        TcpStream::connect_timeout(&relay, CONNECT_TIMEOUT).map_err(|error| error.to_string())?;
    let _ = stream.set_nodelay(true);
    let authority = format!("{host}:{target_port}");
    let request = format!(
        "CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\n{PROFILE_HEADER}: server {server}\r\n\r\n"
    );
    stream
        .write_all(request.as_bytes())
        .map_err(|error| error.to_string())?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(30)));
    let head = read_head(&mut stream).ok_or_else(|| "代理通道无响应".to_string())?;
    let _ = stream.set_read_timeout(None);
    let status_line =
        String::from_utf8_lossy(head.split(|&byte| byte == b'\r').next().unwrap_or(&[]))
            .into_owned();
    if status_line.split(' ').nth(1) == Some("200") {
        Ok(stream)
    } else {
        // The Windows side explains failures in the reply body.
        let mut detail = String::new();
        let _ = stream.set_read_timeout(Some(Duration::from_millis(500)));
        let _ = (&mut stream).take(1024).read_to_string(&mut detail);
        let detail = detail.trim();
        Err(if detail.is_empty() {
            status_line
        } else {
            detail.to_string()
        })
    }
}

/// Header selecting the Windows-side proxy profile on the Engine relay.
pub const PROFILE_HEADER: &str = "Proxy-Rusker-Profile";

/// Reads an HTTP response head byte by byte, so nothing past it is consumed.
fn read_head(stream: &mut TcpStream) -> Option<Vec<u8>> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() > 16 * 1024 || stream.read(&mut byte).ok()? == 0 {
            return None;
        }
        head.push(byte[0]);
    }
    Some(head)
}

/// `io::copy` that counts the bytes.
fn copy_counted(from: &mut TcpStream, to: &mut TcpStream, counter: &AtomicU64) {
    let mut buffer = vec![0u8; 32 * 1024];
    loop {
        let read = match from.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        if to.write_all(&buffer[..read]).is_err() {
            return;
        }
        counter.fetch_add(read as u64, Ordering::Relaxed);
    }
}

fn splice(client: TcpStream, upstream: TcpStream, traffic: &Arc<Traffic>) {
    let (Ok(mut client_read), Ok(mut upstream_write)) = (client.try_clone(), upstream.try_clone())
    else {
        return;
    };
    let counters = traffic.clone();
    let upload = thread::Builder::new()
        .stack_size(THREAD_STACK)
        .spawn(move || {
            copy_counted(&mut client_read, &mut upstream_write, &counters.sent);
            let _ = upstream_write.shutdown(Shutdown::Write);
        });
    let (mut upstream_read, mut client_write) = (upstream, client);
    copy_counted(&mut upstream_read, &mut client_write, &traffic.received);
    let _ = client_write.shutdown(Shutdown::Write);
    if let Ok(upload) = upload {
        let _ = upload.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_configuration_blocks() {
        let mut input = io::Cursor::new(
            "default PROXY 2\nrule 0\tweb\t*.example.com\t443\tDIRECT\ncommit\n\
             default DIRECT\nrule BAD\ncommit\n",
        );
        let first = read_block(&mut input).unwrap().unwrap();
        assert_eq!(first.default, Action::Proxy(2));
        assert_eq!(first.rules.len(), 1);
        assert_eq!(first.rules[0].ports, vec![(443, 443)]);
        assert!(read_block(&mut input).unwrap().is_err());
        assert!(read_block(&mut input).is_none());
    }

    #[test]
    fn fake_range_and_relay_do_not_overlap() {
        let fake = FakePool::new(FAKE_NET, FAKE_PREFIX);
        assert!(!fake.contains(RELAY_IP));
        let config = kernel_config(&RuleSet::default(), 1);
        assert_eq!(config.flags & bpf::FLAG_DEFAULT_PROXY, 0);
        let proxy_all = RuleSet {
            default: Action::Proxy(1),
            ..RuleSet::default()
        };
        assert_ne!(
            kernel_config(&proxy_all, 1).flags & bpf::FLAG_DEFAULT_PROXY,
            0
        );
    }
}

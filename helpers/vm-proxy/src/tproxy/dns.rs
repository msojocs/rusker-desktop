//! DNS for containers: answers names that the rules proxy with addresses
//! from the fake-IP range (so the relay can map a connection back to its
//! name and hand the name, not an IP, to the proxy), and forwards
//! everything else to the VM's resolvers from `/etc/resolv.conf`.

use std::{
    collections::HashMap,
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    time::Duration,
};

use super::rules::{DnsDecision, RuleSet};

pub const TYPE_A: u16 = 1;
const TYPE_AAAA: u16 = 28;
const TYPE_SVCB: u16 = 64;
const TYPE_HTTPS: u16 = 65;
const CLASS_IN: u16 = 1;
/// Like mihomo: clients ask again almost every time, so a restarted helper
/// (whose fake-IP table starts empty) is not stuck with stale answers.
const FAKE_TTL: u32 = 1;
const RCODE_SERVFAIL: u8 = 2;
const RCODE_NXDOMAIN: u8 = 3;
const UPSTREAM_TIMEOUT: Duration = Duration::from_secs(3);

#[derive(Debug, PartialEq, Eq)]
pub struct Question {
    pub name: String,
    pub qtype: u16,
    pub qclass: u16,
    /// End of the question section.
    pub end: usize,
}

/// The single question of a standard query.
pub fn parse_question(message: &[u8]) -> Option<Question> {
    if message.len() < 12 {
        return None;
    }
    let flags = u16::from_be_bytes([message[2], message[3]]);
    let opcode = (flags >> 11) & 0x0f;
    let qdcount = u16::from_be_bytes([message[4], message[5]]);
    if flags & 0x8000 != 0 || opcode != 0 || qdcount != 1 {
        return None;
    }
    let mut at = 12;
    let mut labels = Vec::new();
    loop {
        let length = *message.get(at)? as usize;
        at += 1;
        if length == 0 {
            break;
        }
        // Compression pointers never appear in a question we accept.
        if length > 63 {
            return None;
        }
        let label = message.get(at..at + length)?;
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        at += length;
    }
    let qtype = u16::from_be_bytes([*message.get(at)?, *message.get(at + 1)?]);
    let qclass = u16::from_be_bytes([*message.get(at + 2)?, *message.get(at + 3)?]);
    Some(Question {
        name: labels.join("."),
        qtype,
        qclass,
        end: at + 4,
    })
}

/// A response echoing the query's ID, flags and question.
fn response(query: &[u8], question: &Question, rcode: u8, answers: &[Ipv4Addr]) -> Vec<u8> {
    let mut out = Vec::with_capacity(question.end + answers.len() * 16);
    out.extend_from_slice(&query[..2]);
    // QR, opcode 0, RD copied, RA.
    out.push(0x80 | (query[2] & 0x01));
    out.push(0x80 | (rcode & 0x0f));
    out.extend_from_slice(&1u16.to_be_bytes());
    out.extend_from_slice(&(answers.len() as u16).to_be_bytes());
    out.extend_from_slice(&[0, 0, 0, 0]);
    out.extend_from_slice(&query[12..question.end]);
    for address in answers {
        out.extend_from_slice(&[0xc0, 0x0c]);
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&FAKE_TTL.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&address.octets());
    }
    out
}

fn servfail(query: &[u8]) -> Option<Vec<u8>> {
    let question = parse_question(query)?;
    Some(response(query, &question, RCODE_SERVFAIL, &[]))
}

/// Names that never get fake addresses: single labels (container names,
/// search-list candidates), mDNS and reverse lookups.
fn is_local_name(name: &str) -> bool {
    !name.contains('.')
        || ["local", "localhost", "arpa", "home.arpa"]
            .iter()
            .any(|suffix| name == *suffix || name.ends_with(&format!(".{suffix}")))
}

/// Fake addresses handed out for proxied names, reused round-robin.
pub struct FakePool {
    base: u32,
    size: u32,
    next: u32,
    by_name: HashMap<String, u32>,
    by_index: Vec<Option<String>>,
}

impl FakePool {
    /// `network/prefix`, skipping the network and broadcast addresses.
    pub fn new(network: Ipv4Addr, prefix: u8) -> Self {
        let size = (1u32 << (32 - u32::from(prefix))) - 2;
        Self {
            base: u32::from(network) + 1,
            size,
            next: 0,
            by_name: HashMap::new(),
            by_index: vec![None; size as usize],
        }
    }

    pub fn address_for(&mut self, name: &str) -> Ipv4Addr {
        if let Some(&index) = self.by_name.get(name) {
            return Ipv4Addr::from(self.base + index);
        }
        let index = self.next;
        self.next = (self.next + 1) % self.size;
        if let Some(old) = self.by_index[index as usize].take() {
            self.by_name.remove(&old);
        }
        self.by_index[index as usize] = Some(name.to_string());
        self.by_name.insert(name.to_string(), index);
        Ipv4Addr::from(self.base + index)
    }

    pub fn contains(&self, address: Ipv4Addr) -> bool {
        let ip = u32::from(address);
        ip >= self.base && ip < self.base + self.size
    }

    pub fn name_of(&self, address: Ipv4Addr) -> Option<String> {
        if !self.contains(address) {
            return None;
        }
        self.by_index[(u32::from(address) - self.base) as usize].clone()
    }
}

/// What to do with one query.
pub enum Answer {
    /// Reply right away.
    Local(Vec<u8>),
    /// Ask the upstream resolvers.
    Forward,
}

pub fn answer(query: &[u8], rules: &RuleSet, fake: &mut FakePool) -> Answer {
    let Some(question) = parse_question(query) else {
        return Answer::Forward;
    };
    if question.qclass != CLASS_IN || is_local_name(&question.name) {
        return Answer::Forward;
    }
    match rules.dns_decision(&question.name) {
        DnsDecision::Real => Answer::Forward,
        DnsDecision::Block => Answer::Local(response(query, &question, RCODE_NXDOMAIN, &[])),
        DnsDecision::Fake => match question.qtype {
            TYPE_A => {
                let address = fake.address_for(&question.name);
                Answer::Local(response(query, &question, 0, &[address]))
            }
            // No IPv6 or service hints with real addresses: clients must
            // use the fake IPv4 address.
            TYPE_AAAA | TYPE_HTTPS | TYPE_SVCB => Answer::Local(response(query, &question, 0, &[])),
            _ => Answer::Forward,
        },
    }
}

/// Nameservers of the VM (WSL generates this file).
pub fn upstreams() -> Vec<SocketAddr> {
    let text = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
    parse_resolv_conf(&text)
}

fn parse_resolv_conf(text: &str) -> Vec<SocketAddr> {
    text.lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            (fields.next()? == "nameserver").then_some(())?;
            let address: std::net::IpAddr = fields.next()?.parse().ok()?;
            Some(SocketAddr::new(address, 53))
        })
        .collect()
}

pub fn forward_udp(query: &[u8]) -> Option<Vec<u8>> {
    if query.len() < 12 {
        return None;
    }
    for server in upstreams() {
        let bind: SocketAddr = if server.is_ipv4() {
            "0.0.0.0:0".parse().ok()?
        } else {
            "[::]:0".parse().ok()?
        };
        let Ok(socket) = UdpSocket::bind(bind) else {
            continue;
        };
        let _ = socket.set_read_timeout(Some(UPSTREAM_TIMEOUT));
        if socket
            .connect(server)
            .and_then(|()| socket.send(query))
            .is_err()
        {
            continue;
        }
        let mut buffer = vec![0u8; 4096];
        loop {
            match socket.recv(&mut buffer) {
                Ok(length) if length >= 12 && buffer[..2] == query[..2] => {
                    buffer.truncate(length);
                    return Some(buffer);
                }
                Ok(_) => continue,
                Err(_) => break,
            }
        }
    }
    servfail(query)
}

pub fn forward_tcp(query: &[u8]) -> Option<Vec<u8>> {
    for server in upstreams() {
        let Ok(mut stream) = TcpStream::connect_timeout(&server, UPSTREAM_TIMEOUT) else {
            continue;
        };
        let _ = stream.set_read_timeout(Some(UPSTREAM_TIMEOUT));
        let _ = stream.set_write_timeout(Some(UPSTREAM_TIMEOUT));
        let mut request = (query.len() as u16).to_be_bytes().to_vec();
        request.extend_from_slice(query);
        if stream.write_all(&request).is_err() {
            continue;
        }
        if let Ok(reply) = read_tcp_message(&mut stream) {
            return Some(reply);
        }
    }
    servfail(query)
}

pub fn read_tcp_message(stream: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut length = [0u8; 2];
    stream.read_exact(&mut length)?;
    let mut message = vec![0u8; u16::from_be_bytes(length) as usize];
    stream.read_exact(&mut message)?;
    Ok(message)
}

/// Skips a possibly compressed name starting at `at`.
fn skip_name(message: &[u8], mut at: usize) -> Option<usize> {
    loop {
        let length = *message.get(at)?;
        if length == 0 {
            return Some(at + 1);
        }
        if length & 0xc0 == 0xc0 {
            return Some(at + 2);
        }
        at += 1 + length as usize;
    }
}

/// IPv4 addresses in a response's answer section.
pub fn answer_addresses(message: &[u8]) -> Vec<Ipv4Addr> {
    let mut found = Vec::new();
    let Some(count) = message.get(6..8).map(|b| u16::from_be_bytes([b[0], b[1]])) else {
        return found;
    };
    let Some(mut at) = skip_name(message, 12).map(|at| at + 4) else {
        return found;
    };
    for _ in 0..count {
        let Some(next) = skip_name(message, at) else {
            break;
        };
        let Some(header) = message.get(next..next + 10) else {
            break;
        };
        let kind = u16::from_be_bytes([header[0], header[1]]);
        let length = u16::from_be_bytes([header[8], header[9]]) as usize;
        let data = next + 10;
        let Some(rdata) = message.get(data..data + length) else {
            break;
        };
        if kind == TYPE_A && length == 4 {
            found.push(Ipv4Addr::new(rdata[0], rdata[1], rdata[2], rdata[3]));
        }
        at = data + length;
    }
    found
}

/// An `A` query for `name`.
pub fn query_a(name: &str, id: u16) -> Vec<u8> {
    let mut query = id.to_be_bytes().to_vec();
    query.extend_from_slice(&[0x01, 0x00, 0, 1, 0, 0, 0, 0, 0, 0]);
    for label in name.split('.').filter(|label| !label.is_empty()) {
        query.push(label.len().min(63) as u8);
        query.extend_from_slice(&label.as_bytes()[..label.len().min(63)]);
    }
    query.push(0);
    query.extend_from_slice(&TYPE_A.to_be_bytes());
    query.extend_from_slice(&CLASS_IN.to_be_bytes());
    query
}

/// Real IPv4 address of `name` from the upstream resolvers.
pub fn resolve(name: &str) -> Option<Ipv4Addr> {
    let id = (std::process::id() as u16) ^ (name.len() as u16).rotate_left(7);
    let reply = forward_udp(&query_a(name, id))?;
    answer_addresses(&reply).into_iter().next()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tproxy::rules::{parse_rule_line, Action};

    /// One rule per line, `targets\t\taction` (any container and port).
    fn rules(text: &str, default: Action) -> RuleSet {
        RuleSet {
            rules: text
                .lines()
                .enumerate()
                .map(|(index, line)| parse_rule_line(&format!("{index}\t\t{line}")).unwrap())
                .collect(),
            default,
        }
    }

    #[test]
    fn parses_queries() {
        let query = query_a("WWW.Example.com", 0x1234);
        let question = parse_question(&query).unwrap();
        assert_eq!(question.name, "www.example.com");
        assert_eq!(question.qtype, TYPE_A);
        assert_eq!(question.end, query.len());
    }

    #[test]
    fn answers_proxied_names_with_fake_addresses() {
        let rules = rules("*.example.com; example.com\t\tPROXY 1", Action::Direct);
        let mut pool = FakePool::new(Ipv4Addr::new(198, 18, 0, 0), 16);
        let query = query_a("www.example.com", 7);
        let Answer::Local(reply) = answer(&query, &rules, &mut pool) else {
            panic!("expected a local answer");
        };
        assert_eq!(&reply[..2], &[0, 7]);
        assert_eq!(answer_addresses(&reply), vec![Ipv4Addr::new(198, 18, 0, 1)]);
        assert_eq!(
            pool.name_of(Ipv4Addr::new(198, 18, 0, 1)).as_deref(),
            Some("www.example.com")
        );
        // Same name, same address.
        let Answer::Local(again) = answer(&query, &rules, &mut pool) else {
            panic!("expected a local answer");
        };
        assert_eq!(answer_addresses(&again), vec![Ipv4Addr::new(198, 18, 0, 1)]);
        // Direct and local names go upstream.
        assert!(matches!(
            answer(&query_a("other.org", 8), &rules, &mut pool),
            Answer::Forward
        ));
        let everything = self::rules("", Action::Proxy(1));
        assert!(matches!(
            answer(&query_a("db", 9), &everything, &mut pool),
            Answer::Forward
        ));
        assert!(matches!(
            answer(&query_a("printer.local", 9), &everything, &mut pool),
            Answer::Forward
        ));
    }

    #[test]
    fn rejects_with_nxdomain() {
        let rules = rules("ads.example.com\t\tBLOCK", Action::Direct);
        let mut pool = FakePool::new(Ipv4Addr::new(198, 18, 0, 0), 16);
        let Answer::Local(reply) = answer(&query_a("ads.example.com", 1), &rules, &mut pool) else {
            panic!("expected a local answer");
        };
        assert_eq!(reply[3] & 0x0f, RCODE_NXDOMAIN);
    }

    #[test]
    fn pool_wraps_and_forgets_old_names() {
        let mut pool = FakePool::new(Ipv4Addr::new(10, 0, 0, 0), 30);
        let a = pool.address_for("a.test");
        let b = pool.address_for("b.test");
        assert_eq!(
            (a, b),
            (Ipv4Addr::new(10, 0, 0, 1), Ipv4Addr::new(10, 0, 0, 2))
        );
        assert_eq!(pool.address_for("c.test"), a);
        assert_eq!(pool.name_of(a).as_deref(), Some("c.test"));
        assert!(!pool.contains(Ipv4Addr::new(10, 0, 0, 3)));
    }

    #[test]
    fn reads_nameservers() {
        let servers =
            parse_resolv_conf("# x\nnameserver 10.255.255.254\nsearch lan\nnameserver ::1\n");
        assert_eq!(
            servers,
            vec![
                "10.255.255.254:53".parse().unwrap(),
                "[::1]:53".parse().unwrap()
            ]
        );
    }
}

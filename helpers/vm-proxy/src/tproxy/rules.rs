//! Proxification rules of the container transparent proxy, modeled on
//! Proxifier: an ordered list of rules, each with optional conditions on
//! the container, the target and the target port, and an action (direct,
//! block, or a proxy server). The first enabled rule that matches decides;
//! otherwise the default rule's action applies.
//!
//! Shared verbatim by the VM helper (which applies the rules) and the
//! desktop app (which validates the fields before saving, via `#[path]`),
//! so both always agree on the syntax. Pure `std`, no I/O.
//!
//! Field syntax, list items separated by `;` (`,` and spaces also work),
//! an empty field means "any":
//!
//! ```text
//! containers  web; api-*            container names, `*` and `?` wildcards
//! targets     example.com; *.example.com; *google*
//!             203.0.113.7; 10.0.0.0/8; 10.0.0.1-10.0.0.99; 192.168.*.*
//! ports       80; 443; 8000-9000
//! action      DIRECT | BLOCK | PROXY <server id>
//! ```
//!
//! Host patterns match the connection's domain name (from the proxy's DNS,
//! or sniffed from TLS SNI / HTTP Host); address patterns match connections
//! made to a literal IPv4 address. "Any" target never matches the private
//! ranges in [`ALWAYS_DIRECT`], which stay direct unless a rule lists them.
//!
//! The helper receives one rule per line (`rule` + tab-separated fields:
//! index, containers, targets, ports, action) and `default <action>`.

use std::net::Ipv4Addr;

/// Kept direct whatever the default action: private, local, multicast and
/// reserved networks (container-to-container, the Windows host, LAN) and
/// the relay itself. Rules that list these addresses explicitly still apply.
pub const ALWAYS_DIRECT: [(Ipv4Addr, u8); 11] = [
    (Ipv4Addr::new(0, 0, 0, 0), 8),
    (Ipv4Addr::new(10, 0, 0, 0), 8),
    (Ipv4Addr::new(100, 64, 0, 0), 10),
    (Ipv4Addr::new(127, 0, 0, 0), 8),
    (Ipv4Addr::new(169, 254, 0, 0), 16),
    (Ipv4Addr::new(172, 16, 0, 0), 12),
    (Ipv4Addr::new(192, 168, 0, 0), 16),
    (Ipv4Addr::new(198, 19, 0, 0), 16),
    (Ipv4Addr::new(224, 0, 0, 0), 4),
    (Ipv4Addr::new(240, 0, 0, 0), 4),
    (Ipv4Addr::new(255, 255, 255, 255), 32),
];

/// Most kernel IP table entries the rules may produce (the table holds
/// 4096; the always-direct ranges take a few).
pub const MAX_KERNEL_ENTRIES: usize = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Action {
    Direct,
    Block,
    /// Through the proxy server with this ID (see the desktop settings).
    Proxy(u32),
}

impl Action {
    /// `DIRECT`, `BLOCK` (or `REJECT`), `PROXY <id>`.
    pub fn parse(text: &str) -> Option<Self> {
        let text = text.trim();
        let (word, rest) = match text.split_once(char::is_whitespace) {
            Some((word, rest)) => (word, rest.trim()),
            None => (text, ""),
        };
        match (word.to_ascii_uppercase().as_str(), rest) {
            ("DIRECT", "") => Some(Self::Direct),
            ("BLOCK" | "REJECT", "") => Some(Self::Block),
            ("PROXY", id) => id.parse().ok().map(Self::Proxy),
            _ => None,
        }
    }

    /// Spelling used in the helper's configuration and event lines.
    pub fn to_text(self) -> String {
        match self {
            Self::Direct => "DIRECT".into(),
            Self::Block => "BLOCK".into(),
            Self::Proxy(id) => format!("PROXY {id}"),
        }
    }

    /// Value stored in the kernel IP table: direct in the kernel, send to
    /// the relay, or refuse.
    pub fn kernel_code(self) -> u8 {
        match self {
            Self::Direct => CODE_DIRECT,
            Self::Proxy(_) => CODE_RELAY,
            Self::Block => CODE_REJECT,
        }
    }
}

pub const CODE_DIRECT: u8 = 1;
pub const CODE_RELAY: u8 = 2;
pub const CODE_REJECT: u8 = 3;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// Lowercase host pattern, `*` and `?` wildcards.
    Host(String),
    /// Inclusive IPv4 range.
    Range(u32, u32),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Position in the desktop app's rule list, reported with connections.
    pub index: usize,
    /// Lowercase name patterns; empty: any container.
    pub containers: Vec<String>,
    /// Empty: any target.
    pub targets: Vec<Target>,
    /// Inclusive ranges; empty: any port.
    pub ports: Vec<(u16, u16)>,
    pub action: Action,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ErrorKind {
    /// Not five tab-separated fields.
    Syntax,
    InvalidContainer(String),
    InvalidTarget(String),
    InvalidPort(String),
    UnknownAction(String),
}

impl std::fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Syntax => write!(f, "malformed rule"),
            Self::InvalidContainer(value) => write!(f, "invalid container {value}"),
            Self::InvalidTarget(value) => write!(f, "invalid target {value}"),
            Self::InvalidPort(value) => write!(f, "invalid port {value}"),
            Self::UnknownAction(value) => write!(f, "unknown action {value}"),
        }
    }
}

fn items(text: &str) -> impl Iterator<Item = &str> {
    text.split([';', ',', ' ', '\t', '\n', '\r'])
        .map(str::trim)
        .filter(|item| !item.is_empty())
}

fn name_byte(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'*' | b'?')
}

/// Container name patterns (`/name` as Docker prints it is accepted).
pub fn parse_containers(text: &str) -> Result<Vec<String>, ErrorKind> {
    items(text)
        .map(|item| {
            let name = item.trim_start_matches('/').to_ascii_lowercase();
            if name.is_empty() || name.len() > 255 || !name.bytes().all(name_byte) {
                Err(ErrorKind::InvalidContainer(item.to_string()))
            } else {
                Ok(name)
            }
        })
        .collect()
}

/// Host patterns, addresses, CIDRs, ranges and `a.b.*.*` wildcards.
pub fn parse_targets(text: &str) -> Result<Vec<Target>, ErrorKind> {
    items(text)
        .map(|item| parse_target(item).ok_or_else(|| ErrorKind::InvalidTarget(item.to_string())))
        .collect()
}

fn parse_target(item: &str) -> Option<Target> {
    if let Some((start, end)) = item.split_once('-') {
        if let (Ok(start), Ok(end)) = (
            start.trim().parse::<Ipv4Addr>(),
            end.trim().parse::<Ipv4Addr>(),
        ) {
            let (start, end) = (u32::from(start), u32::from(end));
            return (start <= end).then_some(Target::Range(start, end));
        }
    }
    if item.contains('/') {
        let (network, prefix) = cidr(item)?;
        let start = u32::from(network);
        return Some(Target::Range(start, start | !mask(prefix)));
    }
    if let Ok(ip) = item.parse::<Ipv4Addr>() {
        return Some(Target::Range(u32::from(ip), u32::from(ip)));
    }
    if let Some(range) = ip_wildcard(item) {
        return Some(range);
    }
    let host = item.trim_end_matches('.').to_ascii_lowercase();
    let valid = !host.is_empty()
        && host.len() <= 253
        && host.bytes().all(name_byte)
        && !host.starts_with('.')
        && !host.contains("..");
    valid.then_some(Target::Host(host))
}

/// `192.168.*.*`: leading numbers, trailing `*` octets.
fn ip_wildcard(item: &str) -> Option<Target> {
    let parts: Vec<&str> = item.split('.').collect();
    if parts.len() != 4 || !parts.contains(&"*") {
        return None;
    }
    let fixed = parts.iter().take_while(|part| **part != "*").count();
    if parts[fixed..].iter().any(|part| *part != "*") {
        return None;
    }
    let mut start = 0u32;
    for part in &parts[..fixed] {
        start = (start << 8) | u32::from(part.parse::<u8>().ok()?);
    }
    let free = 8 * (4 - fixed as u32);
    let start = start.checked_shl(free).unwrap_or(0);
    let end = start | ((1u64 << free) - 1) as u32;
    Some(Target::Range(start, end))
}

/// `80`, `8000-9000`.
pub fn parse_ports(text: &str) -> Result<Vec<(u16, u16)>, ErrorKind> {
    items(text)
        .map(|item| {
            let range: (Result<u16, _>, Result<u16, _>) = match item.split_once('-') {
                Some((start, end)) => (start.trim().parse(), end.trim().parse()),
                None => (item.parse(), item.parse()),
            };
            match range {
                (Ok(start), Ok(end)) if start >= 1 && start <= end => Ok((start, end)),
                _ => Err(ErrorKind::InvalidPort(item.to_string())),
            }
        })
        .collect()
}

/// `a.b.c.d/n`, or a bare address as `/32`. Host bits are cleared.
pub fn cidr(value: &str) -> Option<(Ipv4Addr, u8)> {
    let (address, prefix) = match value.split_once('/') {
        Some((address, prefix)) => (address, prefix.trim().parse::<u8>().ok()?),
        None => (value, 32),
    };
    let address: Ipv4Addr = address.trim().parse().ok()?;
    if prefix > 32 {
        return None;
    }
    Some((Ipv4Addr::from(u32::from(address) & mask(prefix)), prefix))
}

fn mask(prefix: u8) -> u32 {
    if prefix == 0 {
        0
    } else {
        u32::MAX << (32 - u32::from(prefix))
    }
}

/// The CIDR blocks exactly covering `start..=end`.
pub fn range_to_cidrs(start: u32, end: u32) -> Vec<(Ipv4Addr, u8)> {
    let mut blocks = Vec::new();
    let (mut start, end) = (u64::from(start), u64::from(end));
    while start <= end {
        let mut size = if start == 0 {
            1u64 << 32
        } else {
            1u64 << start.trailing_zeros().min(32)
        };
        while start + size - 1 > end {
            size >>= 1;
        }
        let prefix = 32 - size.trailing_zeros() as u8;
        blocks.push((Ipv4Addr::from(start as u32), prefix));
        start += size;
    }
    blocks
}

/// Glob match with `*` (any run) and `?` (one character).
pub fn glob(pattern: &str, text: &str) -> bool {
    let (pattern, text) = (pattern.as_bytes(), text.as_bytes());
    let (mut p, mut t) = (0, 0);
    let mut star: Option<(usize, usize)> = None;
    while t < text.len() {
        if p < pattern.len() && (pattern[p] == b'?' || pattern[p] == text[t]) {
            p += 1;
            t += 1;
        } else if p < pattern.len() && pattern[p] == b'*' {
            star = Some((p, t));
            p += 1;
        } else if let Some((star_p, star_t)) = star {
            p = star_p + 1;
            t = star_t + 1;
            star = Some((star_p, star_t + 1));
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|&byte| byte == b'*')
}

fn always_direct(ip: u32) -> bool {
    ALWAYS_DIRECT
        .iter()
        .any(|&(network, prefix)| ip & mask(prefix) == u32::from(network))
}

/// One configuration line: `index\tcontainers\ttargets\tports\taction`.
pub fn parse_rule_line(line: &str) -> Result<Rule, ErrorKind> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [index, containers, targets, ports, action] = fields.as_slice() else {
        return Err(ErrorKind::Syntax);
    };
    Ok(Rule {
        index: index.trim().parse().map_err(|_| ErrorKind::Syntax)?,
        containers: parse_containers(containers)?,
        targets: parse_targets(targets)?,
        ports: parse_ports(ports)?,
        action: Action::parse(action)
            .ok_or_else(|| ErrorKind::UnknownAction(action.to_string()))?,
    })
}

/// What is known about one connection when deciding.
#[derive(Clone, Copy, Debug, Default)]
pub struct Conn<'a> {
    /// Container name (lowercase), if the source is a known container.
    pub container: Option<&'a str>,
    /// Domain name, from the proxy's DNS or sniffed.
    pub name: Option<&'a str>,
    /// Literal destination address (None for fake-IP connections).
    pub ip: Option<Ipv4Addr>,
    pub port: u16,
}

/// The rule that decided (None: default rule) and its action.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Decision {
    pub rule: Option<usize>,
    pub action: Action,
}

/// What the DNS server answers for a name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DnsDecision {
    /// Real addresses: the connection is direct (in the kernel).
    Real,
    /// A fake address: the relay decides per connection.
    Fake,
    /// NXDOMAIN.
    Block,
}

/// Rules plus the default action, ready for matching.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RuleSet {
    pub rules: Vec<Rule>,
    pub default: Action,
}

impl Default for RuleSet {
    fn default() -> Self {
        Self {
            rules: Vec::new(),
            default: Action::Direct,
        }
    }
}

impl Rule {
    fn conditional(&self) -> bool {
        !self.containers.is_empty() || !self.ports.is_empty()
    }

    fn matches(&self, conn: &Conn) -> bool {
        let container = self.containers.is_empty()
            || conn
                .container
                .is_some_and(|name| self.containers.iter().any(|pattern| glob(pattern, name)));
        let port = self.ports.is_empty()
            || self
                .ports
                .iter()
                .any(|&(start, end)| (start..=end).contains(&conn.port));
        container && port && self.matches_target(conn)
    }

    fn matches_target(&self, conn: &Conn) -> bool {
        let ip = conn.ip.map(u32::from);
        if self.targets.is_empty() {
            return !ip.is_some_and(always_direct);
        }
        let name = conn
            .name
            .map(|name| name.trim_end_matches('.').to_ascii_lowercase());
        self.targets.iter().any(|target| match target {
            Target::Host(pattern) => name.as_deref().is_some_and(|name| glob(pattern, name)),
            Target::Range(start, end) => ip.is_some_and(|ip| (*start..=*end).contains(&ip)),
        })
    }

    fn ranges(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.targets.iter().filter_map(|target| match target {
            Target::Range(start, end) => Some((*start, *end)),
            Target::Host(_) => None,
        })
    }
}

impl RuleSet {
    /// The exact decision for one connection (in the relay).
    pub fn decide(&self, conn: &Conn) -> Decision {
        self.rules
            .iter()
            .find(|rule| rule.matches(conn))
            .map(|rule| Decision {
                rule: Some(rule.index),
                action: rule.action,
            })
            .unwrap_or(Decision {
                rule: None,
                action: self.default,
            })
    }

    /// What to answer for `name`, before the container and port are known:
    /// a fake address whenever any outcome but "direct" is possible.
    pub fn dns_decision(&self, name: &str) -> DnsDecision {
        let name = name.trim_end_matches('.').to_ascii_lowercase();
        let action = self
            .rules
            .iter()
            .find(|rule| {
                rule.targets.is_empty()
                    || rule.targets.iter().any(|target| match target {
                        Target::Host(pattern) => glob(pattern, &name),
                        Target::Range(..) => false,
                    })
            })
            .map_or(Some(self.default), |rule| {
                (!rule.conditional()).then_some(rule.action)
            });
        match action {
            Some(Action::Direct) => DnsDecision::Real,
            Some(Action::Block) => DnsDecision::Block,
            Some(Action::Proxy(_)) | None => DnsDecision::Fake,
        }
    }

    /// Kernel code for addresses inside `start..=end`, which is one entry
    /// of the kernel table (no narrower entry applies to it). Host patterns
    /// cannot match in the kernel; conditional rules send to the relay.
    fn kernel_code_for(&self, start: u32, end: u32) -> u8 {
        let private = always_direct(start) && always_direct(end);
        for rule in &self.rules {
            let hit = if rule.targets.is_empty() {
                !private
            } else {
                rule.ranges().any(|(low, high)| low <= start && end <= high)
            };
            if hit {
                return if rule.conditional() {
                    CODE_RELAY
                } else {
                    rule.action.kernel_code()
                };
            }
        }
        if private {
            CODE_DIRECT
        } else {
            self.default.kernel_code()
        }
    }

    /// `(network, prefix, code)` entries of the kernel IP table: the
    /// always-direct ranges and every address target, each with the code
    /// of the first rule that surely applies to all of it.
    pub fn kernel_entries(&self) -> Result<Vec<(Ipv4Addr, u8, u8)>, usize> {
        let mut blocks: Vec<(Ipv4Addr, u8)> = ALWAYS_DIRECT.to_vec();
        for rule in &self.rules {
            for (start, end) in rule.ranges() {
                blocks.extend(range_to_cidrs(start, end));
            }
        }
        blocks.sort();
        blocks.dedup();
        if blocks.len() > MAX_KERNEL_ENTRIES {
            return Err(blocks.len());
        }
        Ok(blocks
            .into_iter()
            .map(|(network, prefix)| {
                let start = u32::from(network);
                let end = start | !mask(prefix);
                (network, prefix, self.kernel_code_for(start, end))
            })
            .collect())
    }

    /// Whether addresses outside every kernel table entry go to the relay
    /// (otherwise they stay direct in the kernel).
    pub fn kernel_default_relay(&self) -> bool {
        let first = self.rules.iter().find(|rule| rule.targets.is_empty());
        match first {
            Some(rule) if rule.conditional() => true,
            Some(rule) => rule.action != Action::Direct,
            None => self.default != Action::Direct,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(index: usize, line: &str) -> Rule {
        parse_rule_line(&format!("{index}\t{line}")).unwrap()
    }

    fn set(rules: &[&str], default: Action) -> RuleSet {
        RuleSet {
            rules: rules
                .iter()
                .enumerate()
                .map(|(index, line)| rule(index, line))
                .collect(),
            default,
        }
    }

    fn ip(text: &str) -> Ipv4Addr {
        text.parse().unwrap()
    }

    #[test]
    fn parses_fields() {
        assert_eq!(
            parse_containers("/Web; api-*").unwrap(),
            vec!["web".to_string(), "api-*".into()]
        );
        assert!(parse_containers("a b; c$").is_err());
        assert_eq!(
            parse_targets("*.Example.com; 10.0.0.0/8 ;1.2.3.4-1.2.3.9, 192.168.*.*, 8.8.8.8")
                .unwrap(),
            vec![
                Target::Host("*.example.com".into()),
                Target::Range(0x0a00_0000, 0x0aff_ffff),
                Target::Range(0x0102_0304, 0x0102_0309),
                Target::Range(0xc0a8_0000, 0xc0a8_ffff),
                Target::Range(0x0808_0808, 0x0808_0808),
            ]
        );
        assert_eq!(
            parse_targets("1.2.3.9-1.2.3.4"),
            Err(ErrorKind::InvalidTarget("1.2.3.9-1.2.3.4".into()))
        );
        assert!(parse_targets("a..b").is_err());
        assert_eq!(
            parse_ports("80; 8000-9000").unwrap(),
            vec![(80, 80), (8000, 9000)]
        );
        assert!(parse_ports("0").is_err());
        assert!(parse_ports("90-80").is_err());
        assert_eq!(Action::parse("proxy 3"), Some(Action::Proxy(3)));
        assert_eq!(Action::parse("REJECT"), Some(Action::Block));
        assert_eq!(Action::parse("PROXY"), None);
        assert_eq!(Action::Proxy(7).to_text(), "PROXY 7");
        assert_eq!(parse_rule_line("1\t\t\t"), Err(ErrorKind::Syntax));
    }

    #[test]
    fn globs() {
        assert!(glob("*.example.com", "a.b.example.com"));
        assert!(!glob("*.example.com", "example.com"));
        assert!(glob("*google*", "www.google.com"));
        assert!(glob("api-?", "api-1"));
        assert!(!glob("api-?", "api-12"));
        assert!(glob("*", ""));
    }

    #[test]
    fn ranges_become_cidrs() {
        assert_eq!(
            range_to_cidrs(u32::from(ip("10.0.0.1")), u32::from(ip("10.0.0.6"))),
            vec![
                (ip("10.0.0.1"), 32),
                (ip("10.0.0.2"), 31),
                (ip("10.0.0.4"), 31),
                (ip("10.0.0.6"), 32)
            ]
        );
        assert_eq!(range_to_cidrs(0, u32::MAX), vec![(ip("0.0.0.0"), 0)]);
    }

    #[test]
    fn first_matching_rule_wins() {
        let rules = set(
            &[
                "db-*\t\t\tBLOCK",
                "\t*.example.com; example.com\t443\tPROXY 1",
                "\t203.0.113.0/24\t\tPROXY 2",
                "\t\t22\tDIRECT",
            ],
            Action::Proxy(9),
        );
        let decide = |container, name, address: Option<&str>, port| {
            rules.decide(&Conn {
                container,
                name,
                ip: address.map(ip),
                port,
            })
        };
        assert_eq!(
            decide(Some("db-1"), Some("example.com"), None, 443),
            Decision {
                rule: Some(0),
                action: Action::Block
            }
        );
        assert_eq!(
            decide(Some("web"), Some("www.example.com"), None, 443).action,
            Action::Proxy(1)
        );
        assert_eq!(
            decide(Some("web"), Some("www.example.com"), None, 80),
            Decision {
                rule: None,
                action: Action::Proxy(9)
            }
        );
        assert_eq!(
            decide(None, None, Some("203.0.113.5"), 80).action,
            Action::Proxy(2)
        );
        assert_eq!(
            decide(None, None, Some("1.1.1.1"), 22).action,
            Action::Direct
        );
        // "Any" target never takes private addresses.
        assert_eq!(decide(None, None, Some("10.1.1.1"), 22).rule, None);
    }

    #[test]
    fn dns_answers_fake_only_when_needed() {
        let rules = set(
            &[
                "\tdirect.example.com\t\tDIRECT",
                "\t*.example.com\t\tPROXY 1",
                "\tads.*\t\tBLOCK",
                "\t*.ports.test\t443\tDIRECT",
            ],
            Action::Direct,
        );
        assert_eq!(rules.dns_decision("direct.example.com"), DnsDecision::Real);
        assert_eq!(rules.dns_decision("www.example.com."), DnsDecision::Fake);
        assert_eq!(rules.dns_decision("ads.net"), DnsDecision::Block);
        assert_eq!(rules.dns_decision("a.ports.test"), DnsDecision::Fake);
        assert_eq!(rules.dns_decision("other.org"), DnsDecision::Real);
        let all = set(&["web\t\t\tPROXY 1"], Action::Direct);
        assert_eq!(all.dns_decision("other.org"), DnsDecision::Fake);
    }

    #[test]
    fn kernel_table_is_conservative() {
        let rules = set(
            &[
                "\t\t22\tBLOCK",
                "\t10.1.0.0/16\t\tPROXY 1",
                "\t203.0.113.0/24\t\tBLOCK",
            ],
            Action::Direct,
        );
        let entries = rules.kernel_entries().unwrap();
        let code = |network: &str, prefix| {
            entries
                .iter()
                .find(|entry| entry.0 == ip(network) && entry.1 == prefix)
                .unwrap()
                .2
        };
        // The port condition is checked by the relay.
        assert_eq!(code("203.0.113.0", 24), CODE_RELAY);
        // Private ranges ignore the "any" rule.
        assert_eq!(code("10.1.0.0", 16), CODE_RELAY);
        assert_eq!(code("10.0.0.0", 8), CODE_DIRECT);
        assert!(rules.kernel_default_relay());

        let plain = set(
            &["\t203.0.113.0/24\t\tBLOCK", "\t1.1.1.1\t\tDIRECT"],
            Action::Proxy(1),
        );
        let entries = plain.kernel_entries().unwrap();
        assert!(entries.contains(&(ip("203.0.113.0"), 24, CODE_REJECT)));
        assert!(entries.contains(&(ip("1.1.1.1"), 32, CODE_DIRECT)));
        assert!(plain.kernel_default_relay());
        assert!(!RuleSet::default().kernel_default_relay());
    }
}

//! Container names by IPv4 address, for rules that name containers and for
//! the connection list in the desktop app. Read from the Docker socket in
//! the VM (`GET /containers/json`), refreshed when an unknown address shows
//! up (at most once a second) and every few seconds otherwise.

use std::{
    collections::HashMap,
    io::{Read, Write},
    net::Ipv4Addr,
    os::unix::net::UnixStream,
    sync::Mutex,
    time::{Duration, Instant},
};

const SOCKET: &str = "/var/run/docker.sock";
const MAX_AGE: Duration = Duration::from_secs(10);
const MIN_REFRESH: Duration = Duration::from_secs(1);
const TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE: usize = 16 * 1024 * 1024;

#[derive(Default)]
pub struct Containers {
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    by_ip: HashMap<Ipv4Addr, String>,
    refreshed: Option<Instant>,
}

impl Containers {
    /// Name (lowercase, no leading `/`) of the container using `ip`.
    pub fn name_of(&self, ip: Ipv4Addr) -> Option<String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let age = state.refreshed.map(|at| at.elapsed());
        let stale = age.is_none_or(|age| age > MAX_AGE);
        let missing = !state.by_ip.contains_key(&ip) && age.is_none_or(|age| age > MIN_REFRESH);
        if stale || missing {
            state.refreshed = Some(Instant::now());
            if let Some(table) = fetch() {
                state.by_ip = table;
            }
        }
        state.by_ip.get(&ip).cloned()
    }
}

fn fetch() -> Option<HashMap<Ipv4Addr, String>> {
    let mut stream = UnixStream::connect(SOCKET).ok()?;
    stream.set_read_timeout(Some(TIMEOUT)).ok()?;
    stream.set_write_timeout(Some(TIMEOUT)).ok()?;
    stream
        .write_all(b"GET /containers/json HTTP/1.0\r\nHost: docker\r\n\r\n")
        .ok()?;
    let mut response = Vec::new();
    stream
        .take(MAX_RESPONSE as u64)
        .read_to_end(&mut response)
        .ok()?;
    let start = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")?
        + 4;
    let head = String::from_utf8_lossy(&response[..start]);
    if !head.starts_with("HTTP/1.0 200") && !head.starts_with("HTTP/1.1 200") {
        return None;
    }
    let body = std::str::from_utf8(&response[start..]).ok()?;
    Some(parse_containers(&Json::parse(body)?))
}

fn parse_containers(list: &Json) -> HashMap<Ipv4Addr, String> {
    let mut table = HashMap::new();
    let Json::Array(containers) = list else {
        return table;
    };
    for container in containers {
        let Some(Json::Array(names)) = container.get("Names") else {
            continue;
        };
        let Some(Json::String(name)) = names.first() else {
            continue;
        };
        let name = name.trim_start_matches('/').to_ascii_lowercase();
        let networks = container
            .get("NetworkSettings")
            .and_then(|settings| settings.get("Networks"));
        if let Some(Json::Object(networks)) = networks {
            for (_, network) in networks {
                if let Some(Json::String(address)) = network.get("IPAddress") {
                    if let Ok(ip) = address.parse() {
                        table.insert(ip, name.clone());
                    }
                }
            }
        }
    }
    table
}

/// Just enough JSON for the Docker API's container list.
#[derive(Debug, PartialEq)]
enum Json {
    Null,
    Bool(bool),
    Number,
    String(String),
    Array(Vec<Json>),
    Object(Vec<(String, Json)>),
}

impl Json {
    fn parse(text: &str) -> Option<Self> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            at: 0,
            depth: 0,
        };
        let value = parser.value()?;
        parser.skip_space();
        (parser.at == parser.bytes.len()).then_some(value)
    }

    fn get(&self, key: &str) -> Option<&Json> {
        match self {
            Self::Object(fields) => fields
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    at: usize,
    depth: usize,
}

impl Parser<'_> {
    fn skip_space(&mut self) {
        while self
            .bytes
            .get(self.at)
            .is_some_and(|byte| byte.is_ascii_whitespace())
        {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        self.skip_space();
        if self.bytes.get(self.at) == Some(&byte) {
            self.at += 1;
            true
        } else {
            false
        }
    }

    fn literal(&mut self, word: &str, value: Json) -> Option<Json> {
        let end = self.at + word.len();
        (self.bytes.get(self.at..end)? == word.as_bytes()).then(|| {
            self.at = end;
            value
        })
    }

    fn value(&mut self) -> Option<Json> {
        self.skip_space();
        self.depth += 1;
        if self.depth > 64 {
            return None;
        }
        let value = match *self.bytes.get(self.at)? {
            b'n' => self.literal("null", Json::Null),
            b't' => self.literal("true", Json::Bool(true)),
            b'f' => self.literal("false", Json::Bool(false)),
            b'"' => self.string().map(Json::String),
            b'[' => {
                self.at += 1;
                let mut items = Vec::new();
                if !self.eat(b']') {
                    loop {
                        items.push(self.value()?);
                        if self.eat(b']') {
                            break;
                        }
                        if !self.eat(b',') {
                            return None;
                        }
                    }
                }
                Some(Json::Array(items))
            }
            b'{' => {
                self.at += 1;
                let mut fields = Vec::new();
                if !self.eat(b'}') {
                    loop {
                        self.skip_space();
                        let key = self.string()?;
                        if !self.eat(b':') {
                            return None;
                        }
                        fields.push((key, self.value()?));
                        if self.eat(b'}') {
                            break;
                        }
                        if !self.eat(b',') {
                            return None;
                        }
                    }
                }
                Some(Json::Object(fields))
            }
            b'-' | b'0'..=b'9' => {
                while self.bytes.get(self.at).is_some_and(|byte| {
                    matches!(byte, b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
                }) {
                    self.at += 1;
                }
                Some(Json::Number)
            }
            _ => None,
        };
        self.depth -= 1;
        value
    }

    fn string(&mut self) -> Option<String> {
        if self.bytes.get(self.at) != Some(&b'"') {
            return None;
        }
        self.at += 1;
        let mut out = Vec::new();
        loop {
            let byte = *self.bytes.get(self.at)?;
            self.at += 1;
            match byte {
                b'"' => return String::from_utf8(out).ok(),
                b'\\' => {
                    let escaped = *self.bytes.get(self.at)?;
                    self.at += 1;
                    match escaped {
                        b'n' => out.push(b'\n'),
                        b't' => out.push(b'\t'),
                        b'r' => out.push(b'\r'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'u' => {
                            let hex =
                                std::str::from_utf8(self.bytes.get(self.at..self.at + 4)?).ok()?;
                            self.at += 4;
                            let code = u32::from_str_radix(hex, 16).ok()?;
                            // Surrogate pairs never occur in what we read.
                            let ch = char::from_u32(code).unwrap_or('\u{fffd}');
                            out.extend_from_slice(ch.to_string().as_bytes());
                        }
                        other => out.push(other),
                    }
                }
                other => out.push(other),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_addresses_to_names() {
        let body = r#"[
            {"Id":"a1","Names":["/Web"],"Ports":[{"PrivatePort":80}],"Labels":{"x":"yé\"z"},
             "NetworkSettings":{"Networks":{"bridge":{"IPAddress":"172.17.0.2","Gateway":"172.17.0.1"},
                                            "app_default":{"IPAddress":"172.20.0.3"}}},
             "Created":1700000000,"HostConfig":{"NetworkMode":"bridge"},"Mounts":[]},
            {"Id":"b2","Names":["/hosted"],"NetworkSettings":{"Networks":{"host":{"IPAddress":""}}}},
            {"Id":"c3","Names":["/db"],"NetworkSettings":{"Networks":{"bridge":{"IPAddress":"172.17.0.3","Weight":-1.5e3,"Flag":true,"Nothing":null}}}}
        ]"#;
        let table = parse_containers(&Json::parse(body).unwrap());
        assert_eq!(table.len(), 3);
        assert_eq!(table[&"172.17.0.2".parse().unwrap()], "web");
        assert_eq!(table[&"172.20.0.3".parse().unwrap()], "web");
        assert_eq!(table[&"172.17.0.3".parse().unwrap()], "db");
    }

    #[test]
    fn rejects_malformed_json() {
        assert!(Json::parse("[1,").is_none());
        assert!(Json::parse("{\"a\" 1}").is_none());
        assert!(Json::parse("[] x").is_none());
        assert_eq!(Json::parse(" [ ] "), Some(Json::Array(Vec::new())));
    }
}

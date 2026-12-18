//! Host name from the first bytes of a connection: the TLS ClientHello SNI
//! or the HTTP/1 `Host` header (adapted from proxifier-linux's sniffer).

#[derive(Debug, PartialEq, Eq)]
pub enum Sniff {
    Found(String),
    /// Looks like TLS/HTTP but the interesting part has not arrived yet.
    NeedMore,
    NotFound,
}

pub fn sniff(data: &[u8]) -> Sniff {
    if data.len() >= 3 && data[0] == 0x16 && data[1] == 0x03 {
        if data.len() < 5 {
            return Sniff::NeedMore;
        }
        let record_len = u16::from_be_bytes([data[3], data[4]]) as usize;
        if data.len() < 5 + record_len {
            return match tls_sni(data) {
                Some(name) => Sniff::Found(name),
                None => Sniff::NeedMore,
            };
        }
        return tls_sni(data).map_or(Sniff::NotFound, Sniff::Found);
    }
    const METHODS: &[&[u8]] = &[
        b"GET ",
        b"POST ",
        b"PUT ",
        b"DELETE ",
        b"HEAD ",
        b"OPTIONS ",
        b"PATCH ",
    ];
    if METHODS.iter().any(|method| data.starts_with(method)) {
        if let Some(name) = http_host(data) {
            return Sniff::Found(name);
        }
        let complete = data.windows(4).any(|window| window == b"\r\n\r\n");
        return if complete {
            Sniff::NotFound
        } else {
            Sniff::NeedMore
        };
    }
    if data.is_empty()
        || METHODS
            .iter()
            .any(|method| method.starts_with(data) && data.len() < method.len())
    {
        return Sniff::NeedMore;
    }
    Sniff::NotFound
}

fn valid_name(name: &str) -> Option<String> {
    let name = name.trim().trim_end_matches('.').to_ascii_lowercase();
    let valid = !name.is_empty()
        && name.len() <= 253
        && name
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.'));
    valid.then_some(name)
}

/// SNI `host_name` of a TLS ClientHello record.
fn tls_sni(data: &[u8]) -> Option<String> {
    let record_len = u16::from_be_bytes([data[3], data[4]]) as usize;
    let payload = &data[5..(5 + record_len).min(data.len())];
    if payload.len() < 4 || payload[0] != 0x01 {
        return None;
    }
    // Handshake header, client version and random.
    let mut pos = 4 + 34;
    let session_len = *payload.get(pos)? as usize;
    pos += 1 + session_len;
    let suites_len = u16::from_be_bytes([*payload.get(pos)?, *payload.get(pos + 1)?]) as usize;
    pos += 2 + suites_len;
    let compression_len = *payload.get(pos)? as usize;
    pos += 1 + compression_len;
    let extensions_len = u16::from_be_bytes([*payload.get(pos)?, *payload.get(pos + 1)?]) as usize;
    pos += 2;
    let end = (pos + extensions_len).min(payload.len());
    while pos + 4 <= end {
        let kind = u16::from_be_bytes([payload[pos], payload[pos + 1]]);
        let len = u16::from_be_bytes([payload[pos + 2], payload[pos + 3]]) as usize;
        pos += 4;
        if pos + len > end {
            return None;
        }
        if kind == 0 {
            let ext = &payload[pos..pos + len];
            let list_end =
                (2 + u16::from_be_bytes([*ext.first()?, *ext.get(1)?]) as usize).min(ext.len());
            let mut at = 2;
            while at + 3 <= list_end {
                let name_type = ext[at];
                let name_len = u16::from_be_bytes([ext[at + 1], ext[at + 2]]) as usize;
                at += 3;
                if at + name_len > list_end {
                    return None;
                }
                if name_type == 0 {
                    return valid_name(std::str::from_utf8(&ext[at..at + name_len]).ok()?);
                }
                at += name_len;
            }
            return None;
        }
        pos += len;
    }
    None
}

fn http_host(data: &[u8]) -> Option<String> {
    let text = String::from_utf8_lossy(data);
    for line in text.split("\r\n").skip(1) {
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            continue;
        };
        if name.trim().eq_ignore_ascii_case("host") {
            let value = value.trim();
            let host = match value.strip_prefix('[') {
                Some(rest) => rest.split(']').next().unwrap_or(""),
                None => value.split(':').next().unwrap_or(""),
            };
            return valid_name(host);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn client_hello(sni: &str) -> Vec<u8> {
        let name = sni.as_bytes();
        let mut ext = ((1 + 2 + name.len()) as u16).to_be_bytes().to_vec();
        ext.push(0);
        ext.extend_from_slice(&(name.len() as u16).to_be_bytes());
        ext.extend_from_slice(name);
        let mut extensions = vec![0x00, 0x2b, 0x00, 0x02, 0x03, 0x04];
        extensions.extend_from_slice(&[0, 0]);
        extensions.extend_from_slice(&(ext.len() as u16).to_be_bytes());
        extensions.extend_from_slice(&ext);
        let mut body = vec![0x03, 0x03];
        body.extend_from_slice(&[0xaa; 32]);
        body.extend_from_slice(&[0, 0, 2, 0x13, 0x01, 1, 0]);
        body.extend_from_slice(&(extensions.len() as u16).to_be_bytes());
        body.extend_from_slice(&extensions);
        let mut handshake = vec![1, 0, (body.len() >> 8) as u8, body.len() as u8];
        handshake.extend_from_slice(&body);
        let mut record = vec![0x16, 0x03, 0x01];
        record.extend_from_slice(&(handshake.len() as u16).to_be_bytes());
        record.extend_from_slice(&handshake);
        record
    }

    #[test]
    fn finds_tls_sni() {
        let hello = client_hello("API.GitHub.com");
        assert_eq!(sniff(&hello), Sniff::Found("api.github.com".into()));
        assert_eq!(sniff(&hello[..20]), Sniff::NeedMore);
    }

    #[test]
    fn finds_http_host() {
        let request = b"GET / HTTP/1.1\r\nUser-Agent: x\r\nHost: Docs.Example.com:8080\r\n\r\n";
        assert_eq!(sniff(request), Sniff::Found("docs.example.com".into()));
        assert_eq!(sniff(b"GET / HTTP/1.1\r\nUser"), Sniff::NeedMore);
        assert_eq!(sniff(b"GE"), Sniff::NeedMore);
    }

    #[test]
    fn ignores_other_protocols() {
        assert_eq!(sniff(b"SSH-2.0-OpenSSH_9.6\r\n"), Sniff::NotFound);
    }
}

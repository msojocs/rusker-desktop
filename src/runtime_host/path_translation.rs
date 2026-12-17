//! Compatibility rewrites for `containers/create` requests reaching the
//! managed Engine through the Windows named pipe or the DOOD socket relay.
//! Windows bind mount sources are converted to WSL automount paths
//! (`C:\src` -> `/mnt/c/src`), Docker socket mounts are redirected through
//! the intercepting socket, and the container proxy is added to every new
//! container regardless of which client created the request.

use std::io;

use serde_json::Value;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt as _, AsyncRead, AsyncReadExt as _, AsyncWrite,
    AsyncWriteExt as _, BufReader,
};

use super::DOCKER_SOCKET_PROXY_PATH;

/// Converts a drive-letter path (`C:\a\b`, `c:/a/b`) to its WSL automount
/// path (`/mnt/c/a/b`). Other sources (named volumes, Linux paths, UNC
/// paths) return `None` and are left to the engine.
pub(crate) fn to_wsl_path(source: &str) -> Option<String> {
    let mut chars = source.chars();
    let drive = chars.next().filter(char::is_ascii_alphabetic)?;
    if chars.next() != Some(':') {
        return None;
    }
    let rest = chars.as_str();
    if !rest.is_empty() && !rest.starts_with(['\\', '/']) {
        return None;
    }
    let mut path = format!("/mnt/{}", drive.to_ascii_lowercase());
    for component in rest.split(['\\', '/']).filter(|part| !part.is_empty()) {
        path.push('/');
        path.push_str(component);
    }
    Some(path)
}

/// Splits `C:\src:/dst:ro` into the source and the remainder (`:/dst:ro`).
fn split_bind(bind: &str) -> (&str, &str) {
    let bytes = bind.as_bytes();
    let start = if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        2
    } else {
        0
    };
    match bind[start..].find(':') {
        Some(index) => bind.split_at(start + index),
        None => (bind, ""),
    }
}

fn rewrite_bind_sources(document: &mut Value) -> bool {
    let Some(host_config) = document
        .get_mut("HostConfig")
        .and_then(Value::as_object_mut)
    else {
        return false;
    };
    let mut changed = false;
    if let Some(binds) = host_config.get_mut("Binds").and_then(Value::as_array_mut) {
        for bind in binds {
            let Some(text) = bind.as_str() else { continue };
            let (source, rest) = split_bind(text);
            if let Some(proxy) = docker_socket_proxy_source(source) {
                *bind = Value::String(format!("{proxy}{rest}"));
                changed = true;
            } else if let Some(translated) = to_wsl_path(source) {
                *bind = Value::String(format!("{translated}{rest}"));
                changed = true;
            }
        }
    }
    if let Some(mounts) = host_config.get_mut("Mounts").and_then(Value::as_array_mut) {
        for mount in mounts.iter_mut().filter_map(Value::as_object_mut) {
            if mount.get("Type").and_then(Value::as_str) != Some("bind") {
                continue;
            }
            let Some(source) = mount.get("Source").and_then(Value::as_str) else {
                continue;
            };
            let translated = docker_socket_proxy_source(source)
                .map(str::to_owned)
                .or_else(|| to_wsl_path(source));
            if let Some(translated) = translated {
                mount.insert("Source".into(), Value::String(translated));
                changed = true;
            }
        }
    }
    changed
}

fn docker_socket_proxy_source(source: &str) -> Option<&'static str> {
    matches!(
        source,
        "/var/run/docker.sock" | "/run/docker.sock" | "//var/run/docker.sock" | "//run/docker.sock"
    )
    .then_some(DOCKER_SOCKET_PROXY_PATH)
}

/// Adds the container proxy without replacing variables explicitly set by
/// the client. Invalid `Env` fields are left untouched for the Engine to
/// report; non-empty proxy variables are only added when there is a valid
/// destination for them.
fn inject_container_proxy(document: &mut Value, proxy_env: &[String]) -> bool {
    if proxy_env.is_empty() {
        return false;
    }
    let Some(container) = document.as_object_mut() else {
        return false;
    };
    let mut env = match container.get("Env") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(values)) => {
            let Some(values) = values
                .iter()
                .map(|value| value.as_str().map(str::to_owned))
                .collect::<Option<Vec<_>>>()
            else {
                return false;
            };
            values
        }
        Some(_) => return false,
    };
    let before = env.clone();
    crate::container::merge_env(&mut env, proxy_env.to_vec());
    if env == before {
        return false;
    }
    container.insert(
        "Env".into(),
        Value::Array(env.into_iter().map(Value::String).collect()),
    );
    true
}

/// Rewrites Windows mount sources and adds container proxy variables to a
/// `containers/create` body. `None` when nothing changed (including bodies
/// that are not JSON — the Engine reports those).
fn rewrite_create_body(body: &[u8], proxy_env: &[String]) -> Option<Vec<u8>> {
    let mut document = serde_json::from_slice::<Value>(body).ok()?;
    let mount_changed = rewrite_bind_sources(&mut document);
    let proxy_changed = inject_container_proxy(&mut document, proxy_env);
    let changed = mount_changed || proxy_changed;
    if !changed {
        return None;
    }
    serde_json::to_vec(&document).ok()
}

const MAX_HEAD: usize = 64 * 1024;
const MAX_CREATE_BODY: u64 = 16 * 1024 * 1024;

enum Body {
    None,
    Length(u64),
    Chunked,
}

struct RequestHead {
    container_create: bool,
    body: Body,
    upgrade: bool,
}

impl RequestHead {
    fn parse(head: &[u8]) -> Option<Self> {
        let text = std::str::from_utf8(head).ok()?;
        if !text.ends_with("\r\n\r\n") && !text.ends_with("\n\n") {
            return None;
        }
        let mut lines = text.lines();
        let mut request_line = lines.next()?.split(' ');
        let method = request_line.next()?;
        let target = request_line.next()?;
        request_line.next()?.strip_prefix("HTTP/")?;
        let path = target.split('?').next().unwrap_or(target);
        let container_create = method == "POST"
            && path
                .strip_suffix("/containers/create")
                .is_some_and(|prefix| {
                    prefix.is_empty()
                        || prefix.strip_prefix("/v").is_some_and(|version| {
                            !version.is_empty()
                                && version.chars().all(|c| c.is_ascii_digit() || c == '.')
                        })
                });
        let mut length = None;
        let mut chunked = false;
        let mut upgrade = false;
        for line in lines {
            let Some((name, value)) = line.split_once(':') else {
                continue;
            };
            let value = value.trim();
            match name.trim().to_ascii_lowercase().as_str() {
                "content-length" => length = Some(value.parse::<u64>().ok()?),
                "transfer-encoding" => chunked = value.to_ascii_lowercase().contains("chunked"),
                "upgrade" => upgrade = true,
                "connection" => upgrade |= value.to_ascii_lowercase().contains("upgrade"),
                _ => {}
            }
        }
        let body = match (chunked, length) {
            (true, _) => Body::Chunked,
            (false, Some(length)) => Body::Length(length),
            (false, None) => Body::None,
        };
        Some(Self {
            container_create,
            body,
            upgrade,
        })
    }
}

/// Reads one request head (through the blank line). `None` at a clean EOF;
/// an incomplete or oversized head is returned as-is and then fails to parse.
async fn read_head<R: AsyncBufRead + Unpin>(reader: &mut R) -> io::Result<Option<Vec<u8>>> {
    let mut head = Vec::new();
    loop {
        let start = head.len();
        if reader.read_until(b'\n', &mut head).await? == 0 {
            return Ok((!head.is_empty()).then_some(head));
        }
        let line = &head[start..];
        if line == b"\r\n" || line == b"\n" || head.len() > MAX_HEAD {
            return Ok(Some(head));
        }
    }
}

fn with_content_length(head: &[u8], length: usize) -> Vec<u8> {
    let text = String::from_utf8_lossy(head);
    let mut rebuilt = String::with_capacity(text.len());
    for line in text.split_inclusive('\n') {
        match line.split_once(':') {
            Some((name, _)) if name.trim().eq_ignore_ascii_case("content-length") => {
                rebuilt.push_str(&format!("{}: {length}\r\n", name.trim()));
            }
            _ => rebuilt.push_str(line),
        }
    }
    rebuilt.into_bytes()
}

async fn copy_chunked<R, W>(reader: &mut R, writer: &mut W) -> io::Result<()>
where
    R: AsyncBufRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut line = Vec::new();
    loop {
        line.clear();
        if reader.read_until(b'\n', &mut line).await? == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        writer.write_all(&line).await?;
        let size = std::str::from_utf8(&line)
            .ok()
            .and_then(|text| text.split(';').next())
            .and_then(|size| u64::from_str_radix(size.trim(), 16).ok())
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    t!("runtime_host.error.invalid_chunk_length").into_owned(),
                )
            })?;
        if size == 0 {
            // Trailers end with a blank line.
            loop {
                line.clear();
                if reader.read_until(b'\n', &mut line).await? == 0 {
                    return Ok(());
                }
                writer.write_all(&line).await?;
                if line == b"\r\n" || line == b"\n" {
                    return Ok(());
                }
            }
        }
        // Chunk data plus its trailing CRLF.
        let copied = tokio::io::copy(&mut (&mut *reader).take(size + 2), writer).await?;
        if copied < size + 2 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
    }
}

/// Forwards client requests to the engine until the client stops sending,
/// rewriting Windows bind mount sources and adding container proxy variables
/// to `containers/create`. After an upgrade (attach, exec, BuildKit session)
/// or anything it cannot parse, the rest of the stream is copied verbatim.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) async fn forward_requests<R, W, P>(
    reader: R,
    writer: &mut W,
    container_proxy_env: P,
) -> io::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
    P: Fn() -> Vec<String>,
{
    let mut reader = BufReader::new(reader);
    loop {
        let Some(head) = read_head(&mut reader).await? else {
            return Ok(());
        };
        let Some(request) = RequestHead::parse(&head) else {
            writer.write_all(&head).await?;
            tokio::io::copy(&mut reader, writer).await?;
            return Ok(());
        };
        match request.body {
            Body::Length(length) if request.container_create && length <= MAX_CREATE_BODY => {
                let mut body = vec![0; length as usize];
                reader.read_exact(&mut body).await?;
                let proxy_env = container_proxy_env();
                match rewrite_create_body(&body, &proxy_env) {
                    Some(rewritten) => {
                        writer
                            .write_all(&with_content_length(&head, rewritten.len()))
                            .await?;
                        writer.write_all(&rewritten).await?;
                    }
                    None => {
                        writer.write_all(&head).await?;
                        writer.write_all(&body).await?;
                    }
                }
            }
            Body::Length(length) => {
                writer.write_all(&head).await?;
                let copied = tokio::io::copy(&mut (&mut reader).take(length), writer).await?;
                if copied < length {
                    return Ok(());
                }
            }
            Body::Chunked => {
                writer.write_all(&head).await?;
                copy_chunked(&mut reader, writer).await?;
            }
            Body::None => writer.write_all(&head).await?,
        }
        writer.flush().await?;
        if request.upgrade {
            tokio::io::copy(&mut reader, writer).await?;
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn converts_drive_paths_only() {
        assert_eq!(
            to_wsl_path(r"C:\Users\Me\src").as_deref(),
            Some("/mnt/c/Users/Me/src")
        );
        assert_eq!(to_wsl_path("d:/data/").as_deref(), Some("/mnt/d/data"));
        assert_eq!(to_wsl_path("E:").as_deref(), Some("/mnt/e"));
        for unchanged in [
            "my-volume",
            "/mnt/c/src",
            "/var/run/docker.sock",
            r"\\server\share",
            "C:rel",
        ] {
            assert_eq!(to_wsl_path(unchanged), None, "{unchanged}");
        }
    }

    #[test]
    fn rewrites_binds_and_bind_mounts() {
        let body = serde_json::json!({
            "Image": "alpine",
            "HostConfig": {
                "Binds": [r"C:\Users\Me\src:/src:ro", "cache:/cache", "/mnt/d/x:/x"],
                "Mounts": [
                    {"Type": "bind", "Source": "D:/data", "Target": "/data"},
                    {"Type": "volume", "Source": "named", "Target": "/v"}
                ]
            }
        });
        let rewritten = rewrite_create_body(body.to_string().as_bytes(), &[]).expect("应改写");
        let value: Value = serde_json::from_slice(&rewritten).unwrap();
        assert_eq!(
            value["HostConfig"]["Binds"][0],
            "/mnt/c/Users/Me/src:/src:ro"
        );
        assert_eq!(value["HostConfig"]["Binds"][1], "cache:/cache");
        assert_eq!(value["HostConfig"]["Binds"][2], "/mnt/d/x:/x");
        assert_eq!(value["HostConfig"]["Mounts"][0]["Source"], "/mnt/d/data");
        assert_eq!(value["HostConfig"]["Mounts"][1]["Source"], "named");

        let untouched = serde_json::json!({"HostConfig": {"Binds": ["cache:/cache"]}});
        assert_eq!(
            rewrite_create_body(untouched.to_string().as_bytes(), &[]),
            None
        );
        assert_eq!(rewrite_create_body(b"{broken", &[]), None);
    }

    #[test]
    fn redirects_docker_socket_mounts_through_proxy_socket() {
        let body = serde_json::json!({
            "Image": "docker:27-cli",
            "HostConfig": {
                "Binds": [
                    "/var/run/docker.sock:/var/run/docker.sock",
                    "//var/run/docker.sock:/var/run/docker.sock:ro",
                    "/run/docker.sock:/run/docker.sock"
                ],
                "Mounts": [
                    {"Type": "bind", "Source": "/var/run/docker.sock", "Target": "/sock"}
                ]
            }
        });
        let rewritten = rewrite_create_body(body.to_string().as_bytes(), &[]).expect("应改写");
        let value: Value = serde_json::from_slice(&rewritten).unwrap();
        let binds = &value["HostConfig"]["Binds"];
        assert_eq!(
            binds[0],
            format!("{DOCKER_SOCKET_PROXY_PATH}:/var/run/docker.sock")
        );
        assert_eq!(
            binds[1],
            format!("{DOCKER_SOCKET_PROXY_PATH}:/var/run/docker.sock:ro")
        );
        assert_eq!(
            binds[2],
            format!("{DOCKER_SOCKET_PROXY_PATH}:/run/docker.sock")
        );
        assert_eq!(
            value["HostConfig"]["Mounts"][0]["Source"],
            DOCKER_SOCKET_PROXY_PATH
        );
    }

    #[test]
    fn injects_proxy_without_overriding_explicit_variables() {
        let body = serde_json::json!({
            "Image": "docker:27-cli",
            "Env": [
                "HTTP_PROXY=http://custom:8080",
                "NO_PROXY=internal.example",
                "CI=true"
            ]
        });
        let proxy_env = vec![
            "HTTP_PROXY=http://proxy:7890".into(),
            "http_proxy=http://proxy:7890".into(),
            "HTTPS_PROXY=http://proxy:7890".into(),
            "https_proxy=http://proxy:7890".into(),
            "NO_PROXY=localhost".into(),
            "no_proxy=localhost".into(),
        ];
        let rewritten =
            rewrite_create_body(body.to_string().as_bytes(), &proxy_env).expect("应注入代理");
        let value: Value = serde_json::from_slice(&rewritten).unwrap();
        let env = value["Env"].as_array().unwrap();
        assert!(env.contains(&Value::String("HTTP_PROXY=http://custom:8080".into())));
        assert!(env.contains(&Value::String("NO_PROXY=internal.example".into())));
        assert!(env.contains(&Value::String("http_proxy=http://proxy:7890".into())));
        assert!(env.contains(&Value::String("HTTPS_PROXY=http://proxy:7890".into())));
        assert!(env.contains(&Value::String("https_proxy=http://proxy:7890".into())));
        assert!(env.contains(&Value::String("no_proxy=localhost".into())));
        assert!(env.contains(&Value::String("CI=true".into())));
        assert!(!env.contains(&Value::String("HTTP_PROXY=http://proxy:7890".into())));
        assert!(!env.contains(&Value::String("NO_PROXY=localhost".into())));
    }

    #[test]
    fn injects_proxy_when_env_or_host_config_is_absent() {
        let proxy_env = vec!["HTTP_PROXY=http://proxy:7890".into()];
        for body in [
            serde_json::json!({"Image": "docker:27-cli"}),
            serde_json::json!({"Image": "docker:27-cli", "Env": null}),
        ] {
            let rewritten =
                rewrite_create_body(body.to_string().as_bytes(), &proxy_env).expect("应创建 Env");
            let value: Value = serde_json::from_slice(&rewritten).unwrap();
            assert_eq!(
                value["Env"],
                serde_json::json!(["HTTP_PROXY=http://proxy:7890"])
            );
        }

        let invalid = serde_json::json!({"Image": "docker:27-cli", "Env": [1]});
        assert_eq!(
            rewrite_create_body(invalid.to_string().as_bytes(), &proxy_env),
            None
        );
    }

    #[test]
    fn rewrites_create_requests_and_passes_others_through() {
        let body = serde_json::json!({"HostConfig": {"Binds": [r"C:\a:/a"]}}).to_string();
        let mut input = Vec::new();
        input.extend_from_slice(b"GET /_ping HTTP/1.1\r\nHost: api.moby.localhost\r\n\r\n");
        input.extend_from_slice(
            format!(
                "POST /v1.47/containers/create?name=x HTTP/1.1\r\nHost: docker\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
        input.extend_from_slice(
            b"POST /v1.47/build HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3\r\nabc\r\n0\r\n\r\n",
        );
        input.extend_from_slice(
            b"POST /v1.47/containers/x/attach HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\nraw C:\\stdin",
        );
        let mut output = Vec::new();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(forward_requests(&input[..], &mut output, Vec::new))
            .unwrap();
        let output = String::from_utf8(output).unwrap();
        let expected_body = r#"{"HostConfig":{"Binds":["/mnt/c/a:/a"]}}"#;
        assert!(output.starts_with("GET /_ping HTTP/1.1\r\n"));
        assert!(output.contains(&format!(
            "Content-Length: {}\r\n\r\n{expected_body}POST /v1.47/build",
            expected_body.len()
        )));
        assert!(output.contains("3\r\nabc\r\n0\r\n\r\nPOST /v1.47/containers/x/attach"));
        assert!(output.ends_with("Upgrade: tcp\r\n\r\nraw C:\\stdin"));
    }

    #[test]
    fn injects_proxy_into_each_create_request_with_fresh_settings() {
        let first = serde_json::json!({"Image": "docker:27-cli"}).to_string();
        let second = serde_json::json!({
            "Image": "alpine",
            "Env": ["HTTP_PROXY=http://custom:8080"]
        })
        .to_string();
        let mut input = Vec::new();
        for body in [&first, &second] {
            input.extend_from_slice(
                format!(
                    "POST /v1.47/containers/create HTTP/1.1\r\nHost: docker\r\nContent-Length: {}\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            );
        }

        let resolutions = Cell::new(0);
        let proxy_env = vec![
            "HTTP_PROXY=http://proxy:7890".to_string(),
            "http_proxy=http://proxy:7890".to_string(),
            "HTTPS_PROXY=http://proxy:7890".to_string(),
        ];
        let mut output = Vec::new();
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(forward_requests(&input[..], &mut output, || {
                resolutions.set(resolutions.get() + 1);
                proxy_env.clone()
            }))
            .unwrap();

        assert_eq!(resolutions.get(), 2);
        let output = String::from_utf8(output).unwrap();
        let first_rewritten = rewrite_create_body(first.as_bytes(), &proxy_env).unwrap();
        let second_rewritten = rewrite_create_body(second.as_bytes(), &proxy_env).unwrap();
        for body in [first_rewritten, second_rewritten] {
            let body = String::from_utf8(body).unwrap();
            assert!(output.contains(&format!("Content-Length: {}\r\n\r\n{body}", body.len())));
        }
        assert!(output.contains("\"HTTP_PROXY=http://custom:8080\""));
    }
}

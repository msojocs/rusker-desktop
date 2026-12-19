use crate::model::{ContainerSummary, ImageSummary, PortMapping};
use time::{format_description::FormatItem, macros::format_description, OffsetDateTime};

const DATE_TIME_FORMAT: &[FormatItem<'static>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second] UTC");
const MAX_LOG_BYTES: usize = 256 * 1024;

pub fn short_id(id: &str) -> String {
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    id.chars().take(12).collect()
}

pub fn format_bytes(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KiB", "MiB", "GiB", "TiB"];
    if bytes < 1024 {
        return format!("{bytes} B");
    }

    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    format!("{value:.1} {}", UNITS[unit])
}

pub fn format_timestamp(timestamp: i64) -> String {
    if timestamp <= 0 {
        return "—".into();
    }

    OffsetDateTime::from_unix_timestamp(timestamp)
        .ok()
        .and_then(|date| date.format(DATE_TIME_FORMAT).ok())
        .unwrap_or_else(|| timestamp.to_string())
}

/// "3 天前" style age of `timestamp` relative to `now` (both Unix seconds).
pub fn format_relative(timestamp: i64, now: i64) -> String {
    if timestamp <= 0 {
        return "—".into();
    }
    let seconds = now.saturating_sub(timestamp).max(0);
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    match seconds {
        s if s < MINUTE => t!("format.just_now").into_owned(),
        s if s < HOUR => t!("format.minutes_ago", count = s / MINUTE).into_owned(),
        s if s < DAY => t!("format.hours_ago", count = s / HOUR).into_owned(),
        s if s < 30 * DAY => t!("format.days_ago", count = s / DAY).into_owned(),
        s if s < 365 * DAY => t!("format.months_ago", count = s / (30 * DAY)).into_owned(),
        s => t!("format.years_ago", count = s / (365 * DAY)).into_owned(),
    }
}

pub fn format_ports(ports: &[PortMapping]) -> String {
    let mut mappings: Vec<String> = ports
        .iter()
        .map(|port| {
            let protocol = if port.protocol.is_empty() {
                "tcp"
            } else {
                port.protocol.as_str()
            };
            match port.public_port {
                Some(public) => {
                    let host = port.host_ip.as_deref().unwrap_or("0.0.0.0");
                    format!("{host}:{public}→{}/{protocol}", port.private_port)
                }
                None => format!("{}/{protocol}", port.private_port),
            }
        })
        .collect();
    mappings.sort();
    mappings.dedup();
    if mappings.is_empty() {
        "—".into()
    } else {
        mappings.join(", ")
    }
}

/// Compact `host:container` port bindings for list columns, matching what
/// Docker Desktop shows (`8080:80`, `53/udp`). Host addresses are omitted.
pub fn format_port_bindings(ports: &[PortMapping]) -> String {
    let mut mappings: Vec<String> = ports
        .iter()
        .map(|port| {
            let protocol = if port.protocol.is_empty() || port.protocol == "tcp" {
                String::new()
            } else {
                format!("/{}", port.protocol)
            };
            match port.public_port {
                Some(public) => format!("{public}:{}{protocol}", port.private_port),
                None => format!("{}{protocol}", port.private_port),
            }
        })
        .collect();
    mappings.sort();
    mappings.dedup();
    if mappings.is_empty() {
        "—".into()
    } else {
        mappings.join(", ")
    }
}

/// One port of a container as listed in the container table, with the
/// address to open for a published TCP port.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PortLink {
    /// `8080:80`, `5353:53/udp`, or `80` when not published.
    pub label: String,
    pub url: Option<String>,
}

/// Published ports first (by host port), then unpublished ones; IPv4 and
/// IPv6 bindings of the same mapping appear once. Only TCP ports get a URL:
/// wildcard and loopback bindings open on `localhost`, a specific address
/// opens on that address.
pub fn port_links(ports: &[PortMapping]) -> Vec<PortLink> {
    let mut sorted: Vec<&PortMapping> = ports.iter().collect();
    sorted.sort_by_key(|port| {
        (
            port.public_port.is_none(),
            port.public_port,
            port.private_port,
            port.protocol.clone(),
        )
    });
    let mut links: Vec<PortLink> = Vec::new();
    for port in sorted {
        let tcp = port.protocol.is_empty() || port.protocol == "tcp";
        let protocol = if tcp {
            String::new()
        } else {
            format!("/{}", port.protocol)
        };
        let label = match port.public_port {
            Some(public) => format!("{public}:{}{protocol}", port.private_port),
            None => format!("{}{protocol}", port.private_port),
        };
        if links.iter().any(|link| link.label == label) {
            continue;
        }
        let url = port
            .public_port
            .filter(|_| tcp)
            .map(|public| format!("http://{}:{public}", url_host(port.host_ip.as_deref())));
        links.push(PortLink { label, url });
    }
    links
}

fn url_host(host_ip: Option<&str>) -> String {
    match host_ip.unwrap_or_default() {
        "" | "0.0.0.0" | "::" | "127.0.0.1" | "::1" => "localhost".into(),
        ip if ip.contains(':') => format!("[{ip}]"),
        ip => ip.into(),
    }
}

pub fn image_tags(image: &ImageSummary) -> String {
    let tags: Vec<&str> = image
        .tags
        .iter()
        .map(String::as_str)
        .filter(|tag| !tag.is_empty() && *tag != "<none>:<none>")
        .collect();
    if tags.is_empty() {
        "<none>".into()
    } else {
        tags.join(", ")
    }
}

pub fn container_matches(container: &ContainerSummary, query: &str) -> bool {
    let haystack = format!(
        "{} {} {} {} {} {}",
        container.name,
        container.id,
        container.image,
        container.state,
        container.status,
        container.compose_project.as_deref().unwrap_or_default()
    )
    .to_lowercase();
    query_matches(&haystack, query)
}

pub fn image_matches(image: &ImageSummary, query: &str) -> bool {
    let haystack = format!("{} {}", image.id, image.tags.join(" ")).to_lowercase();
    query_matches(&haystack, query)
}

fn query_matches(haystack: &str, query: &str) -> bool {
    query
        .split_whitespace()
        .all(|term| haystack.contains(&term.to_lowercase()))
}

pub fn bound_logs(logs: &str) -> String {
    let logs = logs.replace('\0', "�");
    if logs.len() <= MAX_LOG_BYTES {
        return logs;
    }

    let mut start = logs.len() - MAX_LOG_BYTES;
    while !logs.is_char_boundary(start) {
        start += 1;
    }
    format!("{}\n{}", t!("format.logs_truncated"), &logs[start..])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn container() -> ContainerSummary {
        ContainerSummary {
            id: "abcdef1234567890".into(),
            name: "web-1".into(),
            image: "docker.io/library/nginx:latest".into(),
            state: "running".into(),
            status: "Up 2 hours".into(),
            ..ContainerSummary::default()
        }
    }

    #[test]
    fn port_links_open_published_tcp_ports() {
        let port = |host_ip: &str, public: Option<u16>, private: u16, protocol: &str| PortMapping {
            host_ip: (!host_ip.is_empty()).then(|| host_ip.into()),
            private_port: private,
            public_port: public,
            protocol: protocol.into(),
        };
        let links = port_links(&[
            port("", None, 443, "tcp"),
            port("::", Some(8081), 80, "tcp"),
            port("0.0.0.0", Some(8081), 80, "tcp"),
            port("0.0.0.0", Some(5353), 53, "udp"),
            port("192.168.1.5", Some(8080), 80, "tcp"),
        ]);
        let pairs: Vec<(&str, Option<&str>)> = links
            .iter()
            .map(|link| (link.label.as_str(), link.url.as_deref()))
            .collect();
        assert_eq!(
            pairs,
            [
                ("5353:53/udp", None),
                ("8080:80", Some("http://192.168.1.5:8080")),
                ("8081:80", Some("http://localhost:8081")),
                ("443", None),
            ]
        );
        assert_eq!(
            port_links(&[port("fd00::5", Some(80), 80, "")])[0]
                .url
                .as_deref(),
            Some("http://[fd00::5]:80")
        );
        assert!(port_links(&[]).is_empty());
    }

    #[test]
    fn short_id_removes_digest_prefix_and_limits_length() {
        assert_eq!(short_id("sha256:abcdef1234567890"), "abcdef123456");
        assert_eq!(short_id("abc"), "abc");
        assert_eq!(short_id(""), "");
    }

    #[test]
    fn formats_binary_sizes() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1024), "1.0 KiB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MiB");
    }

    #[test]
    fn formats_ports_without_duplicates() {
        let ports = vec![
            PortMapping {
                host_ip: Some("127.0.0.1".into()),
                private_port: 80,
                public_port: Some(8080),
                protocol: "tcp".into(),
            },
            PortMapping {
                host_ip: Some("127.0.0.1".into()),
                private_port: 80,
                public_port: Some(8080),
                protocol: "tcp".into(),
            },
            PortMapping {
                private_port: 53,
                protocol: "udp".into(),
                ..PortMapping::default()
            },
        ];
        assert_eq!(format_ports(&ports), "127.0.0.1:8080→80/tcp, 53/udp");
    }

    #[test]
    fn formats_compact_port_bindings() {
        let ports = vec![
            PortMapping {
                host_ip: Some("127.0.0.1".into()),
                private_port: 80,
                public_port: Some(8080),
                protocol: "tcp".into(),
            },
            PortMapping {
                host_ip: Some("0.0.0.0".into()),
                private_port: 53,
                public_port: Some(5353),
                protocol: "udp".into(),
            },
            PortMapping {
                private_port: 443,
                public_port: None,
                protocol: "tcp".into(),
                ..PortMapping::default()
            },
            PortMapping {
                host_ip: Some("127.0.0.1".into()),
                private_port: 80,
                public_port: Some(8080),
                protocol: "tcp".into(),
            },
        ];
        assert_eq!(format_port_bindings(&ports), "443, 5353:53/udp, 8080:80");
        assert_eq!(format_port_bindings(&[]), "—");
    }

    #[test]
    fn container_filter_matches_all_terms_case_insensitively() {
        assert!(container_matches(&container(), "WEB nginx"));
        assert!(container_matches(&container(), "abcdef"));
        assert!(!container_matches(&container(), "postgres"));
    }

    #[test]
    fn container_filter_matches_compose_project() {
        let mut compose = container();
        compose.compose_project = Some("Shop".into());
        assert!(container_matches(&compose, "shop"));
        assert!(!container_matches(&container(), "shop"));
    }

    #[test]
    fn empty_filter_matches_everything() {
        assert!(container_matches(&container(), "  "));
    }

    #[test]
    fn logs_are_bounded_without_splitting_utf8() {
        let logs = "测".repeat(MAX_LOG_BYTES);
        let bounded = bound_logs(&logs);
        assert!(bounded.starts_with("... Earlier logs truncated ...\n"));
        assert!(bounded.len() <= MAX_LOG_BYTES + 64);
        assert_eq!(bound_logs("a\0b"), "a�b");
    }

    #[test]
    fn formats_relative_ages() {
        let now = 1_000_000_000;
        assert_eq!(format_relative(0, now), "—");
        assert_eq!(format_relative(now - 5, now), "Just now");
        assert_eq!(format_relative(now + 100, now), "Just now");
        assert_eq!(format_relative(now - 3 * 60, now), "3 minutes ago");
        assert_eq!(format_relative(now - 3 * 3600, now), "3 hours ago");
        assert_eq!(format_relative(now - 3 * 86400, now), "3 days ago");
        assert_eq!(format_relative(now - 65 * 86400, now), "2 months ago");
        assert_eq!(format_relative(now - 800 * 86400, now), "2 years ago");
    }

    #[test]
    fn invalid_timestamps_fall_back_cleanly() {
        assert_eq!(format_timestamp(0), "—");
        assert_eq!(format_timestamp(-1), "—");
        assert_eq!(format_timestamp(i64::MAX), i64::MAX.to_string());
    }
}

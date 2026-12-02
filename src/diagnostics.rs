//! Opt-in, bounded performance tracing and structured background event logging.
//!
//! - Set `RUSKER_PERF_LOG` to a JSONL path to record fixed-stage timing spans
//!   (no container names, paths, payloads or credentials).
//! - Set `RUSKER_LOG` to a JSONL path to persist structured runtime/proxy error
//!   events off-thread, even when Windows Release runs without a console
//!   (`windows_subsystem = "windows"`). Recent events are also retained in a
//!   bounded in-memory ring buffer so overwriting a single status field never
//!   loses earlier diagnostics.

use std::{
    collections::VecDeque,
    fs::OpenOptions,
    io::{BufWriter, Write},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{sync_channel, SyncSender},
        Mutex, OnceLock,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};

const MAX_RECENT_EVENTS: usize = 128;
const MAX_EVENT_MESSAGE_BYTES: usize = 2048;

#[derive(serde::Serialize)]
struct Measurement {
    id: u64,
    stage: &'static str,
    started_unix_ms: u128,
    elapsed_us: u128,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub struct DiagnosticEvent {
    pub id: u64,
    pub level: &'static str,
    pub target: &'static str,
    pub unix_ms: u128,
    pub message: String,
}

fn unix_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
}

fn spawn_jsonl_writer<T: serde::Serialize + Send + 'static>(
    env_var: &'static str,
    thread_name: &'static str,
) -> Option<SyncSender<T>> {
    let path = std::env::var_os(env_var).filter(|path| !path.is_empty())?;
    let file = match OpenOptions::new().create(true).append(true).open(path) {
        Ok(file) => file,
        Err(error) => {
            eprintln!("无法打开日志文件（{env_var}）：{error}");
            return None;
        }
    };
    let (sender, receiver) = sync_channel::<T>(1024);
    std::thread::Builder::new()
        .name(thread_name.into())
        .spawn(move || {
            let mut writer = BufWriter::new(file);
            for record in receiver {
                if serde_json::to_writer(&mut writer, &record).is_err()
                    || writer.write_all(b"\n").is_err()
                    || writer.flush().is_err()
                {
                    break;
                }
            }
        })
        .ok()?;
    Some(sender)
}

fn writer() -> Option<&'static SyncSender<Measurement>> {
    static WRITER: OnceLock<Option<SyncSender<Measurement>>> = OnceLock::new();
    WRITER
        .get_or_init(|| spawn_jsonl_writer("RUSKER_PERF_LOG", "rusker-perf-log"))
        .as_ref()
}

fn event_writer() -> Option<&'static SyncSender<DiagnosticEvent>> {
    static WRITER: OnceLock<Option<SyncSender<DiagnosticEvent>>> = OnceLock::new();
    WRITER
        .get_or_init(|| spawn_jsonl_writer("RUSKER_LOG", "rusker-event-log"))
        .as_ref()
}

fn event_ring() -> &'static Mutex<VecDeque<DiagnosticEvent>> {
    static RING: OnceLock<Mutex<VecDeque<DiagnosticEvent>>> = OnceLock::new();
    RING.get_or_init(|| Mutex::new(VecDeque::with_capacity(MAX_RECENT_EVENTS)))
}

fn truncate_utf8(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_owned();
    }
    let mut end = max_bytes;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Records a structured background error event in the bounded in-memory ring
/// buffer and, if `RUSKER_LOG` is configured, asynchronously appends it as
/// JSONL on a dedicated writer thread. Never blocks callers.
pub fn log_error(target: &'static str, message: impl AsRef<str>) {
    static NEXT_EVENT_ID: AtomicU64 = AtomicU64::new(1);
    let event = DiagnosticEvent {
        id: NEXT_EVENT_ID.fetch_add(1, Ordering::Relaxed),
        level: "error",
        target,
        unix_ms: unix_ms(),
        message: truncate_utf8(message.as_ref().trim(), MAX_EVENT_MESSAGE_BYTES),
    };
    {
        let mut ring = event_ring().lock().unwrap_or_else(|p| p.into_inner());
        if ring.len() >= MAX_RECENT_EVENTS {
            ring.pop_front();
        }
        ring.push_back(event.clone());
    }
    if let Some(writer) = event_writer() {
        let _ = writer.try_send(event);
    }
}

/// Snapshot of recent structured diagnostic events, oldest first.
pub fn recent_events() -> Vec<DiagnosticEvent> {
    event_ring()
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .cloned()
        .collect()
}

/// RAII timing for a fixed, non-sensitive operation name. Disabled by default.
/// A full log queue drops measurements rather than delaying application work.
pub struct PerfSpan {
    measurement: Option<(&'static SyncSender<Measurement>, Measurement, Instant)>,
}

impl PerfSpan {
    pub fn new(stage: &'static str) -> Self {
        static NEXT_ID: AtomicU64 = AtomicU64::new(1);
        Self {
            measurement: writer().map(|writer| {
                (
                    writer,
                    Measurement {
                        id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
                        stage,
                        started_unix_ms: unix_ms(),
                        elapsed_us: 0,
                    },
                    Instant::now(),
                )
            }),
        }
    }
}

impl Drop for PerfSpan {
    fn drop(&mut self) {
        if let Some((writer, mut measurement, start)) = self.measurement.take() {
            measurement.elapsed_us = start.elapsed().as_micros();
            let _ = writer.try_send(measurement);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn measurements_have_only_timing_and_fixed_stage_fields() {
        let value = serde_json::to_value(Measurement {
            id: 1,
            stage: "directory.exec.create",
            started_unix_ms: 1234,
            elapsed_us: 500,
        })
        .unwrap();
        assert_eq!(value.as_object().unwrap().len(), 4);
        assert_eq!(value["stage"], "directory.exec.create");
        assert_eq!(value["elapsed_us"], 500);
    }

    #[test]
    fn event_ring_records_and_bounds_background_errors() {
        for index in 0..(MAX_RECENT_EVENTS + 10) {
            log_error("test.diagnostics", format!("err-{index}"));
        }
        let events = recent_events();
        assert!(events.len() <= MAX_RECENT_EVENTS);
        assert_eq!(
            events.last().map(|event| event.message.as_str()),
            Some("err-137")
        );
    }

    #[test]
    fn utf8_truncation_never_splits_multibyte_characters() {
        let text = "中文错误消息".repeat(500);
        let truncated = truncate_utf8(&text, MAX_EVENT_MESSAGE_BYTES);
        assert!(truncated.len() <= MAX_EVENT_MESSAGE_BYTES);
        assert!(text.starts_with(&truncated));
    }
}

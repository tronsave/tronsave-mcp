//! Structured logs: one JSON object per line (`level`, `time`, `pid`, `hostname`, fields, `msg`).
//!
//! Lines go to a writer thread through a bounded queue, so a slow log consumer never blocks a
//! request. When the queue is full, lines are dropped and the loss is reported once there is room.
use crate::config::{Config, LogLevel, Transport};
use crate::js;
use serde_json::{Map, Value, json};
use std::io::Write;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError, sync_channel};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

const QUEUE: usize = 16_384;

enum Item {
    Line(String),
    Flush(SyncSender<()>),
}

struct Logger {
    level: LogLevel,
    pretty: bool,
    queue: Mutex<SyncSender<Item>>,
    dropped: AtomicU64,
    /// `,"pid":1,"hostname":"x"`
    origin: String,
}

static LOGGER: OnceLock<Logger> = OnceLock::new();

fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .or_else(|| std::fs::read_to_string("/etc/hostname").ok())
        .map(|h| h.trim().to_owned())
        .filter(|h| !h.is_empty())
        .unwrap_or_else(|| "localhost".into())
}

fn write_loop(queue: Receiver<Item>, mut out: impl Write) {
    let mut buffer = Vec::with_capacity(8192);
    while let Ok(first) = queue.recv() {
        let mut next = Some(first);
        let mut waiting = vec![];
        while let Some(item) = next {
            match item {
                Item::Line(line) => buffer.extend_from_slice(line.as_bytes()),
                Item::Flush(done) => waiting.push(done),
            }
            next = if buffer.len() < 65_536 { queue.try_recv().ok() } else { None };
        }
        // Nothing useful can be done when the log destination is gone.
        let _ = out.write_all(&buffer).and_then(|()| out.flush());
        buffer.clear();
        for done in waiting {
            let _ = done.send(());
        }
    }
}

/// Starts the logger. Without it (unit tests) every log call is a no-op.
pub fn init(config: &Config) {
    let (tx, rx) = sync_channel(QUEUE);
    // Over stdio, stdout is the MCP channel, so logs go to stderr.
    let to_stderr = config.transport == Transport::Stdio;
    std::thread::Builder::new()
        .name("log".into())
        .spawn(move || if to_stderr { write_loop(rx, std::io::stderr()) } else { write_loop(rx, std::io::stdout()) })
        .expect("the log thread starts");
    let _ = LOGGER.set(Logger {
        level: config.log_level,
        pretty: config.pretty_logs,
        queue: Mutex::new(tx),
        dropped: AtomicU64::new(0),
        origin: format!(",\"pid\":{},\"hostname\":{}", std::process::id(), js::stringify(&hostname())),
    });
}

/// Waits (briefly) until everything logged so far is written.
pub fn flush() {
    let Some(logger) = LOGGER.get() else { return };
    let (tx, rx) = sync_channel(1);
    let queue = logger.queue.lock().unwrap_or_else(|e| e.into_inner()).clone();
    if queue.try_send(Item::Flush(tx)).is_ok() {
        let _ = rx.recv_timeout(Duration::from_secs(1));
    }
}

pub fn enabled(level: LogLevel) -> bool {
    LOGGER.get().is_some_and(|l| level >= l.level)
}

impl Logger {
    fn line(&self, level: LogLevel, message: &str, fields: &Value) -> String {
        let empty = Map::new();
        let fields = fields.as_object().unwrap_or(&empty);
        if self.pretty {
            let time = js::iso_from_ms(js::now_ms() as f64).unwrap_or_default();
            let mut out = format!("[{time}] {}: {message}\n", format!("{level:?}").to_uppercase());
            for (key, value) in fields {
                out.push_str(&format!("    {key}: {}\n", js::stringify(value)));
            }
            return out;
        }
        let mut out = format!("{{\"level\":{},\"time\":{}{}", level as u8, js::now_ms(), self.origin);
        for (key, value) in fields {
            out.push(',');
            out.push_str(&js::stringify(key));
            out.push(':');
            out.push_str(&js::stringify(value));
        }
        out.push_str(",\"msg\":");
        out.push_str(&js::stringify(message));
        out.push_str("}\n");
        out
    }

    fn send(&self, line: String) {
        let queue = self.queue.lock().unwrap_or_else(|e| e.into_inner());
        if let Err(TrySendError::Full(_)) = queue.try_send(Item::Line(line)) {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// `fields` is only evaluated when the level is enabled.
pub fn log(level: LogLevel, message: &str, fields: impl FnOnce() -> Value) {
    let Some(logger) = LOGGER.get().filter(|l| level >= l.level) else { return };
    let dropped = logger.dropped.swap(0, Ordering::Relaxed);
    if dropped > 0 {
        logger.send(logger.line(LogLevel::Warn, "Log lines dropped", &json!({ "count": dropped })));
    }
    logger.send(logger.line(level, message, &fields()));
}

pub fn debug(message: &str, fields: impl FnOnce() -> Value) {
    log(LogLevel::Debug, message, fields);
}
pub fn info(message: &str, fields: impl FnOnce() -> Value) {
    log(LogLevel::Info, message, fields);
}
pub fn warn(message: &str, fields: impl FnOnce() -> Value) {
    log(LogLevel::Warn, message, fields);
}
pub fn error(message: &str, fields: impl FnOnce() -> Value) {
    log(LogLevel::Error, message, fields);
}

const SENSITIVE: [&str; 8] =
    ["sessionid", "apikey", "signature", "signedtx", "paymentsignedtx", "authorization", "x-api-key", "mcp-session-id"];

/// Copy of `value` with secret fields replaced, at any depth.
pub fn redact(value: &Value) -> Value {
    match value {
        Value::Array(items) => items.iter().map(redact).collect(),
        Value::Object(map) => Value::Object(
            map.iter()
                .map(|(key, v)| {
                    let secret = SENSITIVE.iter().any(|s| key.eq_ignore_ascii_case(s));
                    (key.clone(), if secret { json!("[REDACTED]") } else { redact(v) })
                })
                .collect(),
        ),
        other => other.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn logger(pretty: bool) -> Logger {
        Logger {
            level: LogLevel::Info,
            pretty,
            queue: Mutex::new(sync_channel(1).0),
            dropped: AtomicU64::new(0),
            origin: ",\"pid\":7,\"hostname\":\"h\"".into(),
        }
    }

    #[test]
    fn lines_are_json_objects() {
        let line = logger(false).line(LogLevel::Warn, "a \"b\"", &json!({"n": 1}));
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!((&v["level"], &v["n"], &v["msg"]), (&json!(40), &json!(1), &json!("a \"b\"")));
        assert!(line.ends_with("}\n"));
        assert!(logger(true).line(LogLevel::Info, "hi", &json!({"n": 1})).contains("INFO: hi\n    n: 1\n"));
    }

    #[test]
    fn redaction_is_deep_and_case_insensitive() {
        let v = redact(&json!({"a": [{"ApiKey": "k", "ok": 1}], "Authorization": {"x": 1}}));
        assert_eq!(v, json!({"a": [{"ApiKey": "[REDACTED]", "ok": 1}], "Authorization": "[REDACTED]"}));
    }
}

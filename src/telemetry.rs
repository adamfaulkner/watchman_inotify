use std::sync::atomic::AtomicU64;
use std::sync::atomic::Ordering;

#[derive(Debug, Default)]
pub struct Telemetry {
    pub commands_total: AtomicU64,
    pub command_errors_total: AtomicU64,
    pub watcher_sessions_started: AtomicU64,
    pub watcher_sessions_failed: AtomicU64,
    pub watcher_restarts_total: AtomicU64,
    pub events_ingested_total: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TelemetrySnapshot {
    pub commands_total: u64,
    pub command_errors_total: u64,
    pub watcher_sessions_started: u64,
    pub watcher_sessions_failed: u64,
    pub watcher_restarts_total: u64,
    pub events_ingested_total: u64,
}

impl Telemetry {
    pub fn snapshot(&self) -> TelemetrySnapshot {
        TelemetrySnapshot {
            commands_total: self.commands_total.load(Ordering::Relaxed),
            command_errors_total: self.command_errors_total.load(Ordering::Relaxed),
            watcher_sessions_started: self.watcher_sessions_started.load(Ordering::Relaxed),
            watcher_sessions_failed: self.watcher_sessions_failed.load(Ordering::Relaxed),
            watcher_restarts_total: self.watcher_restarts_total.load(Ordering::Relaxed),
            events_ingested_total: self.events_ingested_total.load(Ordering::Relaxed),
        }
    }
}

pub fn log_event(event: &str, fields: &[(&str, String)]) {
    let mut obj = serde_json::Map::new();
    obj.insert(
        "event".to_string(),
        serde_json::Value::String(event.to_string()),
    );
    obj.insert(
        "ts_unix_ms".to_string(),
        serde_json::Value::Number(
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0)
                .into(),
        ),
    );
    for (k, v) in fields {
        obj.insert(k.to_string(), serde_json::Value::String(v.clone()));
    }
    eprintln!("{}", serde_json::Value::Object(obj));
}

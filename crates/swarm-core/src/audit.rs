use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuditEvent {
    pub timestamp: DateTime<Utc>,
    pub task_id: String,
    pub worker_id: String,
    pub role: String,
    pub action: String,
    pub status: String,
    pub detail: String,
}

pub struct AuditLogger {
    path: PathBuf,
    guard: Mutex<()>,
}

impl AuditLogger {
    pub fn new(path: impl AsRef<Path>) -> Self {
        let p = path.as_ref().to_path_buf();
        if let Some(parent) = p.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        Self {
            path: p,
            guard: Mutex::new(()),
        }
    }

    pub fn record(&self, event: &AuditEvent) -> std::io::Result<()> {
        let _lock = self.guard.lock().ok();
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)?;
        let line = serde_json::to_string(event).unwrap_or_else(|_| "{}".into());
        writeln!(file, "{line}")?;
        Ok(())
    }
}

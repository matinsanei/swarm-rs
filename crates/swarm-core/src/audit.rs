//! Append-only JSONL audit log with secret redaction.
use crate::secrets::redact;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{BufWriter, Write};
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

impl AuditEvent {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        task_id: impl Into<String>,
        worker_id: impl Into<String>,
        role: impl Into<String>,
        action: impl Into<String>,
        status: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            timestamp: Utc::now(),
            task_id: task_id.into(),
            worker_id: worker_id.into(),
            role: role.into(),
            action: action.into(),
            status: status.into(),
            detail: detail.into(),
        }
    }
}

/// Thread-safe JSONL logger. Every detail is redacted before it touches disk,
/// so a model cannot leak a credential into the audit trail.
pub struct AuditLogger {
    path: PathBuf,
    file: Mutex<BufWriter<File>>,
}

impl AuditLogger {
    pub fn open(path: impl AsRef<Path>) -> std::io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        if let Some(parent) = path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options.open(&path)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600));
        }
        Ok(Self {
            path,
            file: Mutex::new(BufWriter::new(file)),
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn record(&self, event: &AuditEvent) -> std::io::Result<()> {
        let mut event = event.clone();
        event.detail = redact(&event.detail);
        let line = serde_json::to_string(&event)
            .map_err(|err| std::io::Error::other(format!("audit serialization failed: {err}")))?;

        let mut file = self
            .file
            .lock()
            .map_err(|_| std::io::Error::other("audit logger mutex poisoned"))?;
        file.write_all(line.as_bytes())?;
        file.write_all(b"\n")?;
        file.flush()
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::io::BufRead;

    fn read_events(path: &Path) -> Vec<AuditEvent> {
        let file = File::open(path).unwrap();
        std::io::BufReader::new(file)
            .lines()
            .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
            .collect()
    }

    #[test]
    fn creates_parent_directories_and_appends_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/logs/events.jsonl");
        let logger = AuditLogger::open(&path).unwrap();
        logger
            .record(&AuditEvent::new(
                "t1", "w1", "coder", "edit", "ok", "detail",
            ))
            .unwrap();
        logger
            .record(&AuditEvent::new("t1", "w1", "coder", "test", "ok", "again"))
            .unwrap();

        let events = read_events(&path);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].task_id, "t1");
        assert_eq!(events[1].action, "test");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "audit log must not be world-readable");
        }
    }

    #[test]
    fn redacts_secrets_from_details() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let logger = AuditLogger::open(&path).unwrap();
        let secret = concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz");
        logger
            .record(&AuditEvent::new(
                "t1",
                "w1",
                "coder",
                "edit",
                "ok",
                format!("leaked token {secret}"),
            ))
            .unwrap();

        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(secret));
        assert!(raw.contains("[REDACTED]"));
    }

    #[test]
    fn concurrent_writes_produce_intact_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let logger = std::sync::Arc::new(AuditLogger::open(&path).unwrap());

        let mut handles = Vec::new();
        for worker in 0..8 {
            let logger = logger.clone();
            handles.push(std::thread::spawn(move || {
                for index in 0..50 {
                    logger
                        .record(&AuditEvent::new(
                            format!("t-{worker}"),
                            format!("w-{worker}"),
                            "coder",
                            "edit",
                            "ok",
                            format!("line {index}"),
                        ))
                        .unwrap();
                }
            }));
        }
        for handle in handles {
            handle.join().unwrap();
        }

        let events = read_events(&path);
        assert_eq!(events.len(), 400);
    }

    #[test]
    fn exposes_path() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        let logger = AuditLogger::open(&path).unwrap();
        assert_eq!(logger.path(), path);
    }
}

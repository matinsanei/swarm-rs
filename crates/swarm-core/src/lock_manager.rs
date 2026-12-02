use chrono::{DateTime, Duration, Utc};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum LockError {
    #[error("sqlite error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error(
        "scope '{requested}' conflicts with active lock '{existing}' held by worker '{worker}'"
    )]
    ScopeConflict {
        requested: String,
        existing: String,
        worker: String,
    },
    #[error("lock manager mutex poisoned")]
    Poisoned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub lease_id: String,
    pub task_id: String,
    pub worker_id: String,
    pub scope_paths: Vec<String>,
    pub expires_at: DateTime<Utc>,
}

pub struct LockManager {
    conn: Mutex<Connection>,
}

impl LockManager {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, LockError> {
        if let Some(parent) = db_path.as_ref().parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let conn = Connection::open(db_path)?;
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS leases (
                lease_id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL UNIQUE,
                worker_id TEXT NOT NULL,
                scope_paths TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self, LockError> {
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(
            "CREATE TABLE leases (
                lease_id TEXT PRIMARY KEY,
                task_id TEXT NOT NULL UNIQUE,
                worker_id TEXT NOT NULL,
                scope_paths TEXT NOT NULL,
                expires_at TEXT NOT NULL
            );",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn acquire_lease(
        &self,
        task_id: &str,
        worker_id: &str,
        scope_paths: &[String],
        ttl_secs: i64,
    ) -> Result<Lease, LockError> {
        let now = Utc::now();
        let expires_at = now + Duration::seconds(ttl_secs);
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;

        // Reap expired leases first.
        conn.execute(
            "DELETE FROM leases WHERE expires_at <= ?1",
            params![now.to_rfc3339()],
        )?;

        let mut stmt = conn.prepare("SELECT worker_id, scope_paths FROM leases")?;
        let active_rows = stmt.query_map([], |row| {
            let w: String = row.get(0)?;
            let raw_scopes: String = row.get(1)?;
            Ok((w, raw_scopes))
        })?;

        for row in active_rows {
            let (existing_worker, raw_scopes) = row?;
            let existing_scopes: Vec<String> =
                serde_json::from_str(&raw_scopes).unwrap_or_default();
            for req in scope_paths {
                for ext in &existing_scopes {
                    if scopes_overlap(req, ext) {
                        return Err(LockError::ScopeConflict {
                            requested: req.clone(),
                            existing: ext.clone(),
                            worker: existing_worker,
                        });
                    }
                }
            }
        }
        drop(stmt);

        let lease_id = Uuid::new_v4().to_string();
        let serialized_scopes = serde_json::to_string(scope_paths).unwrap_or_else(|_| "[]".into());
        conn.execute(
            "INSERT INTO leases (lease_id, task_id, worker_id, scope_paths, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                lease_id,
                task_id,
                worker_id,
                serialized_scopes,
                expires_at.to_rfc3339()
            ],
        )?;

        Ok(Lease {
            lease_id,
            task_id: task_id.to_string(),
            worker_id: worker_id.to_string(),
            scope_paths: scope_paths.to_vec(),
            expires_at,
        })
    }

    pub fn release_lease(&self, lease_id: &str) -> Result<(), LockError> {
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        conn.execute("DELETE FROM leases WHERE lease_id = ?1", params![lease_id])?;
        Ok(())
    }

    pub fn reap_expired(&self) -> Result<usize, LockError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let count = conn.execute("DELETE FROM leases WHERE expires_at <= ?1", params![now])?;
        Ok(count)
    }

    pub fn list_active(&self) -> Result<Vec<Lease>, LockError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let mut stmt = conn.prepare(
            "SELECT lease_id, task_id, worker_id, scope_paths, expires_at
             FROM leases WHERE expires_at > ?1",
        )?;
        let rows = stmt.query_map(params![now], |row| {
            let lease_id: String = row.get(0)?;
            let task_id: String = row.get(1)?;
            let worker_id: String = row.get(2)?;
            let raw_scopes: String = row.get(3)?;
            let exp_str: String = row.get(4)?;
            let scope_paths: Vec<String> = serde_json::from_str(&raw_scopes).unwrap_or_default();
            let expires_at = DateTime::parse_from_rfc3339(&exp_str)
                .map(|dt| dt.with_timezone(&Utc))
                .unwrap_or_else(|_| Utc::now());
            Ok(Lease {
                lease_id,
                task_id,
                worker_id,
                scope_paths,
                expires_at,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

pub fn scopes_overlap(a: &str, b: &str) -> bool {
    let na = a.trim_matches('/');
    let nb = b.trim_matches('/');
    if na.is_empty() || nb.is_empty() {
        return true;
    }
    na == nb || na.starts_with(&format!("{nb}/")) || nb.starts_with(&format!("{na}/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prevents_overlapping_scope_locks() {
        let lm = LockManager::open_in_memory().unwrap();
        let l1 = lm
            .acquire_lease("t1", "w1", &["crates/swarm-core/src".into()], 60)
            .unwrap();

        let conflict = lm.acquire_lease("t2", "w2", &["crates/swarm-core/src/dag.rs".into()], 60);
        assert!(matches!(conflict, Err(LockError::ScopeConflict { .. })));

        // Disjoint scope succeeds.
        let l3 = lm
            .acquire_lease("t3", "w2", &["crates/swarm-git".into()], 60)
            .unwrap();

        lm.release_lease(&l1.lease_id).unwrap();
        lm.release_lease(&l3.lease_id).unwrap();
    }
}

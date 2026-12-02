//! SQLite-backed, time-bounded scope leases.
//!
//! Leases coordinate file ownership between workers (and between separate CLI
//! processes). Acquisition runs inside an `IMMEDIATE` transaction so the
//! check-then-insert sequence cannot race with another process.
use chrono::{DateTime, Utc};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration as StdDuration;
use thiserror::Error;
use uuid::Uuid;

use crate::paths::normalize_scope;

const SCHEMA_VERSION: i64 = 2;

const CREATE_LEASES: &str = "CREATE TABLE IF NOT EXISTS leases (
    lease_id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL UNIQUE,
    worker_id TEXT NOT NULL,
    scope_paths TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    expires_at_ms INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_leases_expiry ON leases(expires_at_ms);";

#[derive(Debug, Error)]
pub enum LockError {
    #[error("sqlite error: {0}")]
    Db(#[from] rusqlite::Error),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error(
        "scope '{requested}' conflicts with active lock '{existing}' held by worker '{worker}' for task '{task}'"
    )]
    ScopeConflict {
        requested: String,
        existing: String,
        worker: String,
        task: String,
    },
    #[error("task '{task_id}' is already leased by worker '{worker}'")]
    AlreadyLeased { task_id: String, worker: String },
    #[error("lease '{0}' was not found or has expired")]
    LeaseNotFound(String),
    #[error("lease ttl must be positive and representable, got {0} seconds")]
    InvalidTtl(i64),
    #[error("invalid {kind} identifier '{value}'")]
    InvalidIdentity { kind: &'static str, value: String },
    #[error("invalid scope '{value}': {reason}")]
    InvalidScope { value: String, reason: String },
    #[error("lease database is corrupt: {0}")]
    Corrupt(String),
    #[error("lock manager mutex poisoned")]
    Poisoned,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Lease {
    pub lease_id: String,
    pub task_id: String,
    pub worker_id: String,
    pub scope_paths: Vec<String>,
    pub created_at: DateTime<Utc>,
    pub expires_at: DateTime<Utc>,
}

pub struct LockManager {
    conn: Mutex<Connection>,
}

impl LockManager {
    pub fn open(db_path: impl AsRef<Path>) -> Result<Self, LockError> {
        let db_path = db_path.as_ref();
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let mut conn = Connection::open(db_path)?;
        maintain(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn open_in_memory() -> Result<Self, LockError> {
        let mut conn = Connection::open_in_memory()?;
        maintain(&mut conn)?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Acquire an exclusive lease over one or more path scopes.
    pub fn acquire_lease(
        &self,
        task_id: &str,
        worker_id: &str,
        scope_paths: &[String],
        ttl_secs: i64,
    ) -> Result<Lease, LockError> {
        validate_identity("task", task_id)?;
        validate_identity("worker", worker_id)?;
        let (now_ms, expires_ms) = lease_window(ttl_secs)?;
        let scopes = normalize_scopes(scope_paths)?;

        let mut guard = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // Reap expired leases inside the same transaction.
        tx.execute(
            "DELETE FROM leases WHERE expires_at_ms <= ?1",
            params![now_ms],
        )?;

        let existing_worker: Option<String> = tx
            .query_row(
                "SELECT worker_id FROM leases WHERE task_id = ?1",
                params![task_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(worker) = existing_worker {
            return Err(LockError::AlreadyLeased {
                task_id: task_id.to_string(),
                worker,
            });
        }

        {
            let mut stmt = tx.prepare("SELECT task_id, worker_id, scope_paths FROM leases")?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?;
            for row in rows {
                let (existing_task, existing_worker, raw_scopes) = row?;
                let existing_scopes: Vec<String> = serde_json::from_str(&raw_scopes)
                    .map_err(|err| LockError::Corrupt(format!("invalid scope JSON: {err}")))?;
                for requested in &scopes {
                    for existing in &existing_scopes {
                        if scopes_overlap(requested, existing) {
                            return Err(LockError::ScopeConflict {
                                requested: requested.clone(),
                                existing: existing.clone(),
                                worker: existing_worker,
                                task: existing_task,
                            });
                        }
                    }
                }
            }
        }

        let lease_id = Uuid::new_v4().to_string();
        let serialized_scopes =
            serde_json::to_string(&scopes).map_err(|err| LockError::Corrupt(err.to_string()))?;
        tx.execute(
            "INSERT INTO leases
                (lease_id, task_id, worker_id, scope_paths, created_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                lease_id,
                task_id,
                worker_id,
                serialized_scopes,
                now_ms,
                expires_ms
            ],
        )?;
        tx.commit()?;

        Ok(Lease {
            lease_id,
            task_id: task_id.to_string(),
            worker_id: worker_id.to_string(),
            scope_paths: scopes,
            created_at: timestamp(now_ms)?,
            expires_at: timestamp(expires_ms)?,
        })
    }

    /// Extend a live lease. Expired leases are deleted and reported as missing.
    pub fn renew_lease(&self, lease_id: &str, ttl_secs: i64) -> Result<Lease, LockError> {
        let (now_ms, expires_ms) = lease_window(ttl_secs)?;
        let mut guard = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let tx = guard.transaction_with_behavior(TransactionBehavior::Immediate)?;

        let row: Option<(String, String, String, String, i64, i64)> = tx
            .query_row(
                "SELECT lease_id, task_id, worker_id, scope_paths, created_at_ms, expires_at_ms
                 FROM leases WHERE lease_id = ?1",
                params![lease_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                        row.get(5)?,
                    ))
                },
            )
            .optional()?;

        let Some((lease_id, task_id, worker_id, raw_scopes, created_at_ms, current_expiry)) = row
        else {
            return Err(LockError::LeaseNotFound(lease_id.to_string()));
        };
        if current_expiry <= now_ms {
            tx.execute("DELETE FROM leases WHERE lease_id = ?1", params![lease_id])?;
            tx.commit()?;
            return Err(LockError::LeaseNotFound(lease_id));
        }

        let scope_paths: Vec<String> = serde_json::from_str(&raw_scopes)
            .map_err(|err| LockError::Corrupt(format!("invalid scope JSON: {err}")))?;
        tx.execute(
            "UPDATE leases SET expires_at_ms = ?1 WHERE lease_id = ?2",
            params![expires_ms, lease_id],
        )?;
        tx.commit()?;

        Ok(Lease {
            lease_id,
            task_id,
            worker_id,
            scope_paths,
            created_at: timestamp(created_at_ms)?,
            expires_at: timestamp(expires_ms)?,
        })
    }

    /// Release a lease. Returns true when a row was deleted.
    pub fn release_lease(&self, lease_id: &str) -> Result<bool, LockError> {
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let deleted = conn.execute("DELETE FROM leases WHERE lease_id = ?1", params![lease_id])?;
        Ok(deleted > 0)
    }

    /// Release the lease owned by a task id, regardless of worker.
    pub fn release_by_task(&self, task_id: &str) -> Result<bool, LockError> {
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let deleted = conn.execute("DELETE FROM leases WHERE task_id = ?1", params![task_id])?;
        Ok(deleted > 0)
    }

    pub fn reap_expired(&self) -> Result<usize, LockError> {
        let now_ms = Utc::now().timestamp_millis();
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let count = conn.execute(
            "DELETE FROM leases WHERE expires_at_ms <= ?1",
            params![now_ms],
        )?;
        Ok(count)
    }

    /// Administrative escape hatch used by `swarm unlock --all`.
    pub fn release_all(&self) -> Result<usize, LockError> {
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let count = conn.execute("DELETE FROM leases", [])?;
        Ok(count)
    }

    pub fn list_active(&self) -> Result<Vec<Lease>, LockError> {
        let now_ms = Utc::now().timestamp_millis();
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let mut stmt = conn.prepare(
            "SELECT lease_id, task_id, worker_id, scope_paths, created_at_ms, expires_at_ms
             FROM leases WHERE expires_at_ms > ?1 ORDER BY expires_at_ms",
        )?;
        let rows = stmt.query_map(params![now_ms], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })?;

        let mut leases = Vec::new();
        for row in rows {
            let (lease_id, task_id, worker_id, raw_scopes, created_at_ms, expires_at_ms) = row?;
            let scope_paths: Vec<String> = serde_json::from_str(&raw_scopes)
                .map_err(|err| LockError::Corrupt(format!("invalid scope JSON: {err}")))?;
            leases.push(Lease {
                lease_id,
                task_id,
                worker_id,
                scope_paths,
                created_at: timestamp(created_at_ms)?,
                expires_at: timestamp(expires_at_ms)?,
            });
        }
        Ok(leases)
    }

    pub fn active_count(&self) -> Result<usize, LockError> {
        let now_ms = Utc::now().timestamp_millis();
        let conn = self.conn.lock().map_err(|_| LockError::Poisoned)?;
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM leases WHERE expires_at_ms > ?1",
            params![now_ms],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }
}

fn maintain(conn: &mut Connection) -> Result<(), LockError> {
    conn.busy_timeout(StdDuration::from_secs(5))?;
    conn.execute_batch("PRAGMA foreign_keys = ON;")?;

    let table_exists: bool = conn.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'leases'",
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;

    if !table_exists {
        conn.execute_batch(CREATE_LEASES)?;
    } else if column_exists(conn, "expires_at")? {
        migrate_legacy_schema(conn)?;
    } else if !column_exists(conn, "expires_at_ms")? {
        // Unexpected partial schema: fail closed rather than silently limping.
        return Err(LockError::Corrupt(
            "leases table exists without expires_at_ms; delete .swarm/state.db or migrate it"
                .to_string(),
        ));
    }

    conn.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
    Ok(())
}

fn column_exists(conn: &Connection, column: &str) -> Result<bool, LockError> {
    let mut stmt = conn.prepare("PRAGMA table_info(leases)")?;
    let names = stmt.query_map([], |row| row.get::<_, String>(1))?;
    for name in names {
        if name? == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Migrate the 0.1 text-timestamp schema in place, preserving live leases.
fn migrate_legacy_schema(conn: &mut Connection) -> Result<(), LockError> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute_batch("DROP INDEX IF EXISTS idx_leases_expiry;")?;
    tx.execute_batch("ALTER TABLE leases RENAME TO leases_legacy;")?;
    tx.execute_batch(CREATE_LEASES)?;

    let mut rows = Vec::new();
    {
        let mut stmt = tx.prepare(
            "SELECT lease_id, task_id, worker_id, scope_paths, expires_at FROM leases_legacy",
        )?;
        let mapped = stmt.query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, String>(4)?,
            ))
        })?;
        for row in mapped {
            let (lease_id, task_id, worker_id, scope_paths, expires_at) = row?;
            let expires_ms = DateTime::parse_from_rfc3339(&expires_at)
                .map(|dt| dt.timestamp_millis())
                .unwrap_or(0);
            let created_ms = expires_ms.saturating_sub(60_000);
            rows.push((
                lease_id,
                task_id,
                worker_id,
                scope_paths,
                created_ms,
                expires_ms,
            ));
        }
    }

    for (lease_id, task_id, worker_id, scope_paths, created_ms, expires_ms) in rows {
        tx.execute(
            "INSERT OR IGNORE INTO leases
                (lease_id, task_id, worker_id, scope_paths, created_at_ms, expires_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                lease_id,
                task_id,
                worker_id,
                scope_paths,
                created_ms,
                expires_ms
            ],
        )?;
    }
    tx.execute_batch("DROP TABLE leases_legacy;")?;
    tx.commit()?;
    Ok(())
}

fn validate_identity(kind: &'static str, value: &str) -> Result<(), LockError> {
    if value.is_empty()
        || value.len() > 128
        || value.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        return Err(LockError::InvalidIdentity {
            kind,
            value: value.to_string(),
        });
    }
    Ok(())
}

fn lease_window(ttl_secs: i64) -> Result<(i64, i64), LockError> {
    if ttl_secs <= 0 {
        return Err(LockError::InvalidTtl(ttl_secs));
    }
    let now_ms = Utc::now().timestamp_millis();
    let ttl_ms = ttl_secs
        .checked_mul(1000)
        .ok_or(LockError::InvalidTtl(ttl_secs))?;
    let expires_ms = now_ms
        .checked_add(ttl_ms)
        .ok_or(LockError::InvalidTtl(ttl_secs))?;
    Ok((now_ms, expires_ms))
}

fn normalize_scopes(scope_paths: &[String]) -> Result<Vec<String>, LockError> {
    if scope_paths.is_empty() {
        return Err(LockError::InvalidScope {
            value: String::new(),
            reason: "at least one scope path is required".to_string(),
        });
    }
    let mut scopes = Vec::with_capacity(scope_paths.len());
    for scope in scope_paths {
        let normalized = normalize_scope(scope).map_err(|err| LockError::InvalidScope {
            value: scope.clone(),
            reason: err.to_string(),
        })?;
        if !scopes.contains(&normalized) {
            scopes.push(normalized);
        }
    }
    Ok(scopes)
}

fn timestamp(ms: i64) -> Result<DateTime<Utc>, LockError> {
    DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| LockError::Corrupt(format!("timestamp {ms} is out of range")))
}

/// Symmetric overlap check exposed for callers and tests.
pub fn scopes_overlap(a: &str, b: &str) -> bool {
    crate::paths::scopes_overlap(a, b)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};

    fn scope(path: &str) -> Vec<String> {
        vec![path.to_string()]
    }

    #[test]
    fn prevents_overlapping_scope_locks() {
        let lm = LockManager::open_in_memory().unwrap();
        let l1 = lm
            .acquire_lease("t1", "w1", &scope("crates/swarm-core/src"), 60)
            .unwrap();

        let conflict = lm.acquire_lease("t2", "w2", &scope("crates/swarm-core/src/dag.rs"), 60);
        assert!(matches!(conflict, Err(LockError::ScopeConflict { .. })));

        // Disjoint scope succeeds.
        let l3 = lm
            .acquire_lease("t3", "w2", &scope("crates/swarm-git"), 60)
            .unwrap();

        assert!(lm.release_lease(&l1.lease_id).unwrap());
        assert!(lm.release_lease(&l3.lease_id).unwrap());
        assert_eq!(lm.active_count().unwrap(), 0);
    }

    #[test]
    fn sibling_paths_do_not_conflict() {
        let lm = LockManager::open_in_memory().unwrap();
        let a = lm.acquire_lease("a", "w", &scope("src/alpha"), 60).unwrap();
        let b = lm.acquire_lease("b", "w", &scope("src/beta"), 60).unwrap();
        assert!(lm.release_lease(&a.lease_id).unwrap());
        assert!(lm.release_lease(&b.lease_id).unwrap());
    }

    #[test]
    fn rejects_invalid_inputs() {
        let lm = LockManager::open_in_memory().unwrap();
        assert!(matches!(
            lm.acquire_lease("", "w", &scope("src"), 60),
            Err(LockError::InvalidIdentity { .. })
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w w", &scope("src"), 60),
            Err(LockError::InvalidIdentity { .. })
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w", &[], 60),
            Err(LockError::InvalidScope { .. })
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w", &scope("../etc"), 60),
            Err(LockError::InvalidScope { .. })
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w", &scope("/absolute"), 60),
            Err(LockError::InvalidScope { .. })
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w", &scope("src"), 0),
            Err(LockError::InvalidTtl(0))
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w", &scope("src"), -5),
            Err(LockError::InvalidTtl(-5))
        ));
    }

    #[test]
    fn same_task_cannot_double_lease() {
        let lm = LockManager::open_in_memory().unwrap();
        lm.acquire_lease("t", "w1", &scope("src"), 60).unwrap();
        assert!(matches!(
            lm.acquire_lease("t", "w1", &scope("src"), 60),
            Err(LockError::AlreadyLeased { .. })
        ));
        assert!(matches!(
            lm.acquire_lease("t", "w2", &scope("other"), 60),
            Err(LockError::AlreadyLeased { .. })
        ));
    }

    #[test]
    fn expired_leases_are_reaped_before_acquisition() {
        let lm = LockManager::open_in_memory().unwrap();
        let lease = lm.acquire_lease("t1", "w1", &scope("src"), 1).unwrap();
        std::thread::sleep(StdDuration::from_millis(1_100));
        assert_eq!(lm.list_active().unwrap().len(), 0);
        let lease2 = lm.acquire_lease("t2", "w2", &scope("src"), 60).unwrap();
        assert_ne!(lease.lease_id, lease2.lease_id);
    }

    #[test]
    fn renews_live_leases_only() {
        let lm = LockManager::open_in_memory().unwrap();
        let lease = lm.acquire_lease("t", "w", &scope("src"), 60).unwrap();
        let renewed = lm.renew_lease(&lease.lease_id, 120).unwrap();
        assert!(renewed.expires_at > lease.expires_at);
        assert!(lm.renew_lease("missing", 60).is_err());
    }

    #[test]
    fn release_by_task_and_all() {
        let lm = LockManager::open_in_memory().unwrap();
        lm.acquire_lease("a", "w", &scope("src/a"), 60).unwrap();
        lm.acquire_lease("b", "w", &scope("src/b"), 60).unwrap();
        assert!(lm.release_by_task("a").unwrap());
        assert!(!lm.release_by_task("a").unwrap());
        assert_eq!(lm.release_all().unwrap(), 1);
        assert_eq!(lm.active_count().unwrap(), 0);
    }

    #[test]
    fn concurrent_acquires_serialize_on_the_database() {
        let lm = Arc::new(LockManager::open_in_memory().unwrap());
        let barrier = Arc::new(Barrier::new(8));
        let mut handles = Vec::new();
        for index in 0..8 {
            let lm = lm.clone();
            let barrier = barrier.clone();
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                lm.acquire_lease(
                    &format!("task-{index}"),
                    "worker",
                    &scope("shared/scope"),
                    60,
                )
                .is_ok()
            }));
        }
        let successes = handles
            .into_iter()
            .filter_map(|handle| handle.join().ok())
            .filter(|succeeded| *succeeded)
            .count();
        assert_eq!(
            successes, 1,
            "exactly one writer must win a contended scope"
        );
    }

    #[test]
    fn lists_active_leases_in_expiry_order() {
        let lm = LockManager::open_in_memory().unwrap();
        lm.acquire_lease("late", "w", &scope("src/late"), 120)
            .unwrap();
        lm.acquire_lease("soon", "w", &scope("src/soon"), 60)
            .unwrap();
        let active = lm.list_active().unwrap();
        assert_eq!(active.len(), 2);
        assert_eq!(active[0].task_id, "soon");
        assert_eq!(active[1].task_id, "late");
    }

    #[test]
    fn migrates_legacy_text_timestamp_schema() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "CREATE TABLE leases (
                    lease_id TEXT PRIMARY KEY,
                    task_id TEXT NOT NULL UNIQUE,
                    worker_id TEXT NOT NULL,
                    scope_paths TEXT NOT NULL,
                    expires_at TEXT NOT NULL
                 );",
            )
            .unwrap();
            let future = (Utc::now() + chrono::Duration::seconds(600)).to_rfc3339();
            conn.execute(
                "INSERT INTO leases (lease_id, task_id, worker_id, scope_paths, expires_at)
                 VALUES ('l1', 't1', 'w1', '[\"src\"]', ?1)",
                params![future],
            )
            .unwrap();
        }

        let lm = LockManager::open(&path).unwrap();
        let active = lm.list_active().unwrap();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].lease_id, "l1");
        assert_eq!(active[0].scope_paths, vec!["src".to_string()]);
    }

    #[test]
    fn rejects_corrupt_scope_json() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.db");
        let lm = LockManager::open(&path).unwrap();
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute(
                "INSERT INTO leases (lease_id, task_id, worker_id, scope_paths, created_at_ms, expires_at_ms)
                 VALUES ('l', 't', 'w', 'not-json', 0, ?1)",
                params![Utc::now().timestamp_millis() + 60_000],
            )
            .unwrap();
        }
        assert!(matches!(lm.list_active(), Err(LockError::Corrupt(_))));
    }
}

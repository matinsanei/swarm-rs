//! Core primitives shared by every swarm crate.
//!
//! Security-relevant helpers live here so there is exactly one implementation
//! of path policy, secret scanning, lease locking and audit logging.
pub mod audit;
pub mod config;
pub mod dag;
pub mod lock_manager;
pub mod paths;
pub mod secrets;

pub use audit::{AuditEvent, AuditLogger};
pub use config::{
    validate_branch_name, validate_gateway_url, ConfigError, GatewaySettings, RoleRouting,
    SwarmConfig, SwarmSettings,
};
pub use dag::{DagError, TaskDag, TaskNode, TaskStatus};
pub use lock_manager::{scopes_overlap, Lease, LockError, LockManager};
pub use paths::{
    check_write_path, is_test_path, normalize_relative, normalize_scope, resolve_within_root,
    scope_allows, write_file_secure, PathPolicyError, DEFAULT_FORBIDDEN_PREFIXES,
    DEFAULT_TEST_PATH_PATTERNS,
};
pub use secrets::{contains_secret, find_secrets, redact, SecretFinding};

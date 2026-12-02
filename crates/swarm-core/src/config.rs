//! Strongly typed configuration with fail-closed validation.
use crate::paths::{
    effective_forbidden_prefixes, normalize_scope, DEFAULT_FORBIDDEN_PREFIXES,
    DEFAULT_TEST_PATH_PATTERNS,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;
use url::{Host, Url};

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed to read config file {path}: {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },
    #[error("failed to parse TOML config: {0}")]
    Parse(#[from] toml::de::Error),
    #[error("invalid configuration: {0}")]
    Validation(String),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct SwarmConfig {
    pub swarm: SwarmSettings,
    pub gateway: GatewaySettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SwarmSettings {
    pub workers: usize,
    pub lease_ttl_secs: i64,
    pub max_review_rounds: usize,
    pub base_branch: String,
    pub state_db: String,
    pub audit_log: String,
    pub worktree_root: String,
    pub test_command: String,
    pub lint_command: String,
    pub auto_merge: bool,
    /// Maximum number of file edits accepted from one coder response.
    pub max_edits_per_round: usize,
    /// Maximum size of a single file produced by a model.
    pub max_file_bytes: usize,
    /// Maximum diff size (characters) sent to the reviewer.
    pub max_diff_chars: usize,
    /// Wall-clock timeout for test/lint commands.
    pub command_timeout_secs: u64,
    /// Require the change to add or modify at least one test.
    pub require_tests: bool,
    /// Scope paths used when an issue does not declare its own scope.
    pub default_scope_paths: Vec<String>,
    /// Prefixes no agent may ever write to.
    pub forbidden_paths: Vec<String>,
    /// Explicit opt-in for edits under `.github/workflows`.
    pub allow_workflow_edits: bool,
    /// Patterns used to recognise test files for Red/Green verification.
    pub test_path_patterns: Vec<String>,
    /// Upper bound on the number of issues planned in a single run.
    pub max_tasks: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct GatewaySettings {
    pub base_url: String,
    pub api_key_env: String,
    pub timeout_secs: u64,
    pub max_tokens_per_task: u64,
    pub failure_threshold: u32,
    pub cooldown_secs: u64,
    pub roles: RoleRouting,
    /// Retries per model for retryable errors (429, 5xx, transport).
    pub max_retries: u32,
    /// Base backoff; doubled per attempt.
    pub retry_backoff_ms: u64,
    /// Maximum accepted response body size.
    pub max_response_bytes: usize,
    /// Permit plain HTTP to non-loopback hosts (discouraged).
    pub allow_insecure_http: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct RoleRouting {
    pub planner: Vec<String>,
    pub coder: Vec<String>,
    pub tester: Vec<String>,
    pub reviewer: Vec<String>,
    pub conflict_resolver: Vec<String>,
}

impl RoleRouting {
    /// Look up models for a role. Unknown roles fall back to `coder`; call
    /// sites that need strict behaviour should use [`Self::try_models_for`].
    pub fn models_for(&self, role: &str) -> &[String] {
        self.try_models_for(role).unwrap_or(&self.coder)
    }

    pub fn try_models_for(&self, role: &str) -> Option<&[String]> {
        match role {
            "planner" => Some(&self.planner),
            "coder" => Some(&self.coder),
            "tester" => Some(&self.tester),
            "reviewer" => Some(&self.reviewer),
            "conflict_resolver" => Some(&self.conflict_resolver),
            _ => None,
        }
    }

    pub fn as_map(&self) -> HashMap<&'static str, &[String]> {
        HashMap::from([
            ("planner", self.planner.as_slice()),
            ("coder", self.coder.as_slice()),
            ("tester", self.tester.as_slice()),
            ("reviewer", self.reviewer.as_slice()),
            ("conflict_resolver", self.conflict_resolver.as_slice()),
        ])
    }

    fn entries(&self) -> [(&'static str, &[String]); 5] {
        [
            ("planner", &self.planner),
            ("coder", &self.coder),
            ("tester", &self.tester),
            ("reviewer", &self.reviewer),
            ("conflict_resolver", &self.conflict_resolver),
        ]
    }
}

impl Default for RoleRouting {
    fn default() -> Self {
        Self {
            planner: vec!["claude-sonnet-4".into(), "gpt-4.1".into()],
            coder: vec!["claude-sonnet-4".into(), "deepseek-chat".into()],
            tester: vec!["claude-sonnet-4".into(), "gpt-4.1-mini".into()],
            reviewer: vec!["claude-opus-4".into(), "gpt-4.1".into()],
            conflict_resolver: vec!["claude-sonnet-4".into()],
        }
    }
}

impl Default for SwarmSettings {
    fn default() -> Self {
        Self {
            workers: 4,
            lease_ttl_secs: 600,
            max_review_rounds: 3,
            base_branch: "main".into(),
            state_db: ".swarm/state.db".into(),
            audit_log: ".swarm/logs/events.jsonl".into(),
            worktree_root: ".swarm/worktrees".into(),
            test_command: "cargo test --workspace".into(),
            lint_command: "cargo clippy --workspace --all-targets -- -D warnings".into(),
            auto_merge: false,
            max_edits_per_round: 50,
            max_file_bytes: 1_048_576,
            max_diff_chars: 200_000,
            command_timeout_secs: 1800,
            require_tests: true,
            default_scope_paths: vec!["src".into(), "crates".into()],
            forbidden_paths: DEFAULT_FORBIDDEN_PREFIXES
                .iter()
                .map(|prefix| (*prefix).to_string())
                .collect(),
            allow_workflow_edits: false,
            test_path_patterns: DEFAULT_TEST_PATH_PATTERNS
                .iter()
                .map(|pattern| (*pattern).to_string())
                .collect(),
            max_tasks: 200,
        }
    }
}

impl Default for GatewaySettings {
    fn default() -> Self {
        Self {
            base_url: "http://127.0.0.1:20128/v1".into(),
            api_key_env: "LLM_GATEWAY_API_KEY".into(),
            timeout_secs: 120,
            max_tokens_per_task: 120_000,
            failure_threshold: 3,
            cooldown_secs: 60,
            roles: RoleRouting::default(),
            max_retries: 2,
            retry_backoff_ms: 400,
            max_response_bytes: 4 * 1024 * 1024,
            allow_insecure_http: false,
        }
    }
}

impl SwarmConfig {
    /// Load, apply environment overrides and validate a TOML configuration.
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let p = path.as_ref();
        let raw = std::fs::read_to_string(p).map_err(|source| ConfigError::Io {
            path: p.display().to_string(),
            source,
        })?;
        let mut cfg: Self = toml::from_str(&raw)?;
        cfg.apply_env_overrides();
        cfg.validate()?;
        Ok(cfg)
    }

    fn apply_env_overrides(&mut self) {
        if let Ok(base_url) = std::env::var("LLM_GATEWAY_BASE_URL") {
            if !base_url.trim().is_empty() {
                self.gateway.base_url = base_url.trim().to_string();
            }
        }
        if let Ok(workers) = std::env::var("SWARM_WORKERS") {
            if let Ok(workers) = workers.trim().parse::<usize>() {
                self.swarm.workers = workers;
            }
        }
    }

    /// Validate invariants that would otherwise cause hangs, unsafe defaults or
    /// silent failures at runtime.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let mut issues = Vec::new();
        let s = &self.swarm;
        let g = &self.gateway;

        if s.workers == 0 {
            issues.push("swarm.workers must be at least 1".to_string());
        }
        if s.lease_ttl_secs <= 0 {
            issues.push("swarm.lease_ttl_secs must be positive".to_string());
        }
        if s.max_review_rounds == 0 {
            issues.push("swarm.max_review_rounds must be at least 1".to_string());
        }
        if s.command_timeout_secs == 0 {
            issues.push("swarm.command_timeout_secs must be positive".to_string());
        }
        if s.max_edits_per_round == 0 {
            issues.push("swarm.max_edits_per_round must be positive".to_string());
        }
        if s.max_file_bytes == 0 {
            issues.push("swarm.max_file_bytes must be positive".to_string());
        }
        if s.max_diff_chars == 0 {
            issues.push("swarm.max_diff_chars must be positive".to_string());
        }
        if s.max_tasks == 0 {
            issues.push("swarm.max_tasks must be positive".to_string());
        }
        if s.test_command.trim().is_empty() {
            issues.push("swarm.test_command must not be empty".to_string());
        }
        if let Err(reason) = validate_branch_name(&s.base_branch) {
            issues.push(format!("swarm.base_branch is invalid: {reason}"));
        }
        for (field, value) in [
            ("state_db", &s.state_db),
            ("audit_log", &s.audit_log),
            ("worktree_root", &s.worktree_root),
        ] {
            if value.trim().is_empty() {
                issues.push(format!("swarm.{field} must not be empty"));
            }
        }
        if s.default_scope_paths.is_empty() {
            issues.push("swarm.default_scope_paths must not be empty".to_string());
        }
        for scope in &s.default_scope_paths {
            if let Err(err) = normalize_scope(scope) {
                issues.push(format!("swarm.default_scope_paths entry '{scope}': {err}"));
            }
        }
        for prefix in &s.forbidden_paths {
            if let Err(err) = normalize_scope(prefix) {
                issues.push(format!("swarm.forbidden_paths entry '{prefix}': {err}"));
            }
        }
        if s.require_tests && s.test_path_patterns.iter().all(|p| p.trim().is_empty()) {
            issues.push(
                "swarm.test_path_patterns must contain a pattern when require_tests=true"
                    .to_string(),
            );
        }

        if g.api_key_env.trim().is_empty() || g.api_key_env.contains('\0') {
            issues.push(
                "gateway.api_key_env must be a non-empty environment variable name".to_string(),
            );
        }
        if g.timeout_secs == 0 {
            issues.push("gateway.timeout_secs must be positive".to_string());
        }
        if g.failure_threshold == 0 {
            issues.push("gateway.failure_threshold must be at least 1".to_string());
        }
        if g.max_response_bytes < 1024 {
            issues.push("gateway.max_response_bytes must be at least 1024".to_string());
        }
        if g.max_retries > 10 {
            issues.push("gateway.max_retries must be at most 10".to_string());
        }
        if g.retry_backoff_ms > 60_000 {
            issues.push("gateway.retry_backoff_ms must be at most 60000".to_string());
        }
        for (role, models) in g.roles.entries() {
            if models.is_empty() {
                issues.push(format!(
                    "gateway.roles.{role} must contain at least one model"
                ));
                continue;
            }
            for model in models {
                if model.trim().is_empty()
                    || model.len() > 128
                    || model.chars().any(|c| c.is_control())
                {
                    issues.push(format!("gateway.roles.{role} contains an invalid model id"));
                }
            }
        }
        if let Err(err) = validate_gateway_url(&g.base_url, g.allow_insecure_http) {
            issues.push(format!("gateway.base_url: {err}"));
        }

        if issues.is_empty() {
            Ok(())
        } else {
            Err(ConfigError::Validation(issues.join("; ")))
        }
    }

    /// Deny-list destined for [`crate::paths::check_write_path`].
    pub fn effective_forbidden_prefixes(&self) -> Vec<String> {
        effective_forbidden_prefixes(&self.swarm.forbidden_paths, self.swarm.allow_workflow_edits)
    }
}

pub fn validate_gateway_url(raw: &str, allow_insecure_http: bool) -> Result<(), String> {
    if raw.trim().is_empty() {
        return Err("must not be empty".to_string());
    }
    if raw != raw.trim() {
        return Err("must not contain leading/trailing whitespace".to_string());
    }
    let url = Url::parse(raw).map_err(|err| format!("not a valid URL: {err}"))?;
    match url.scheme() {
        "https" => {}
        "http" => {
            let loopback = match url.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
                None => false,
            };
            if !loopback && !allow_insecure_http {
                return Err(
                    "plain HTTP is only allowed for loopback hosts unless allow_insecure_http=true"
                        .to_string(),
                );
            }
        }
        other => return Err(format!("unsupported scheme '{other}' (use http or https)")),
    }
    if url.host().is_none() {
        return Err("URL has no host".to_string());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("credentials in the URL are not allowed".to_string());
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err("query strings and fragments are not allowed".to_string());
    }
    Ok(())
}

/// Conservative `git check-ref-format` equivalent for branch names.
pub fn validate_branch_name(name: &str) -> Result<(), String> {
    if name.is_empty() {
        return Err("must not be empty".to_string());
    }
    if name.len() > 255 {
        return Err("must be at most 255 bytes".to_string());
    }
    if name.starts_with('-') || name == "HEAD" {
        return Err("must not start with '-' or equal HEAD".to_string());
    }
    if name.starts_with('/') || name.ends_with('/') || name.ends_with('.') || name.contains("..") {
        return Err("invalid '/', '.' or '..' placement".to_string());
    }
    if name.contains("@{") || name.contains("//") || name.ends_with(".lock") {
        return Err("contains a forbidden sequence".to_string());
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
    {
        return Err("contains a forbidden character".to_string());
    }
    if name.split('/').any(|component| {
        component.is_empty() || component.starts_with('.') || component.ends_with('.')
    }) {
        return Err("contains an invalid path component".to_string());
    }
    Ok(())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid() {
        let config = SwarmConfig::default();
        config.validate().unwrap();
    }

    #[test]
    fn minimal_toml_uses_defaults() {
        let config: SwarmConfig = toml::from_str("[swarm]\nworkers = 2\n").unwrap();
        assert_eq!(config.swarm.workers, 2);
        assert_eq!(config.swarm.base_branch, "main");
        assert_eq!(config.gateway.max_retries, 2);
        config.validate().unwrap();
    }

    #[test]
    fn rejects_dangerous_values() {
        let mut config = SwarmConfig::default();
        config.swarm.workers = 0;
        config.swarm.lease_ttl_secs = 0;
        config.swarm.max_review_rounds = 0;
        config.swarm.test_command = "  ".into();
        config.swarm.base_branch = "-bad".into();
        config.gateway.roles.coder.clear();
        config.gateway.base_url = "http://evil.example.com/v1".into();

        let error = config.validate().unwrap_err().to_string();
        for needle in [
            "workers",
            "lease_ttl_secs",
            "max_review_rounds",
            "test_command",
            "base_branch",
            "gateway.roles.coder",
            "plain HTTP",
        ] {
            assert!(error.contains(needle), "missing {needle} in {error}");
        }
    }

    #[test]
    fn url_validation_rules() {
        let valid = [
            "https://api.example.com/v1",
            "http://127.0.0.1:8080/v1",
            "http://localhost:20128/v1",
            "http://[::1]:20128/v1",
        ];
        for url in valid {
            let mut config = SwarmConfig::default();
            config.gateway.base_url = url.into();
            assert!(config.validate().is_ok(), "expected {url} to be valid");
        }

        let invalid = [
            "",
            "ftp://example.com",
            "https://user:pass@example.com/v1",
            "https://example.com/v1?x=1",
            "https://example.com/v1#frag",
            "http://example.com/v1",
            "not a url",
        ];
        for url in invalid {
            let mut config = SwarmConfig::default();
            config.gateway.base_url = url.into();
            assert!(config.validate().is_err(), "expected {url} to be invalid");
        }

        let mut config = SwarmConfig::default();
        config.gateway.base_url = "http://example.com/v1".into();
        config.gateway.allow_insecure_http = true;
        config.validate().unwrap();
    }

    #[test]
    fn branch_name_validation() {
        for valid in ["main", "swarm/issue-1", "release/v0.2", "feature/foo-bar"] {
            validate_branch_name(valid).unwrap();
        }
        for invalid in [
            "", "-main", "HEAD", "a..b", "a b", "a~b", "a^b", "a:b", "a?b", "a*b", "a[b", "a\\b",
            "/a", "a/", "a//b", "a/.b", "a.b.lock", "a@{b",
        ] {
            assert!(
                validate_branch_name(invalid).is_err(),
                "expected {invalid} to be invalid"
            );
        }
    }

    #[test]
    fn forbidden_prefixes_respect_workflow_opt_in() {
        let mut config = SwarmConfig::default();
        assert!(config
            .effective_forbidden_prefixes()
            .iter()
            .any(|p| p == ".github/workflows"));
        config.swarm.allow_workflow_edits = true;
        assert!(!config
            .effective_forbidden_prefixes()
            .iter()
            .any(|p| p == ".github/workflows"));
    }

    #[test]
    fn unknown_role_falls_back_but_strict_lookup_does_not() {
        let roles = RoleRouting::default();
        assert_eq!(roles.models_for("unknown"), roles.coder.as_slice());
        assert!(roles.try_models_for("unknown").is_none());
        assert!(roles.try_models_for("reviewer").is_some());
        assert_eq!(roles.as_map().len(), 5);
    }
}

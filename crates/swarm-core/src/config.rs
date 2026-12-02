use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::Path;
use thiserror::Error;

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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmConfig {
    pub swarm: SwarmSettings,
    pub gateway: GatewaySettings,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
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
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewaySettings {
    pub base_url: String,
    pub api_key_env: String,
    pub timeout_secs: u64,
    pub max_tokens_per_task: u64,
    pub failure_threshold: u32,
    pub cooldown_secs: u64,
    pub roles: RoleRouting,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleRouting {
    pub planner: Vec<String>,
    pub coder: Vec<String>,
    pub tester: Vec<String>,
    pub reviewer: Vec<String>,
    pub conflict_resolver: Vec<String>,
}

impl RoleRouting {
    pub fn models_for(&self, role: &str) -> &[String] {
        match role {
            "planner" => &self.planner,
            "coder" => &self.coder,
            "tester" => &self.tester,
            "reviewer" => &self.reviewer,
            "conflict_resolver" => &self.conflict_resolver,
            _ => &self.coder,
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
}

impl SwarmConfig {
    pub fn load_from_path(path: impl AsRef<Path>) -> Result<Self, ConfigError> {
        let p = path.as_ref();
        let raw = std::fs::read_to_string(p).map_err(|source| ConfigError::Io {
            path: p.display().to_string(),
            source,
        })?;
        let mut cfg: Self = toml::from_str(&raw)?;
        if let Ok(env_url) = std::env::var("LLM_GATEWAY_BASE_URL") {
            if !env_url.trim().is_empty() {
                cfg.gateway.base_url = env_url;
            }
        }
        Ok(cfg)
    }
}

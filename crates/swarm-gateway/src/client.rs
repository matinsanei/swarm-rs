use crate::circuit_breaker::CircuitBreaker;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use swarm_core::GatewaySettings;
use thiserror::Error;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("missing API key in env var '{0}'")]
    MissingApiKey(String),
    #[error("token budget exceeded for task '{task_id}': used {used}, limit {limit}")]
    BudgetExceeded {
        task_id: String,
        used: u64,
        limit: u64,
    },
    #[error("all fallback models exhausted for role '{0}'")]
    AllModelsExhausted(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    temperature: f32,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    choices: Vec<Choice>,
    usage: Option<Usage>,
}

#[derive(Debug, Deserialize)]
struct Choice {
    message: ChoiceMessage,
}

#[derive(Debug, Deserialize)]
struct ChoiceMessage {
    content: Option<String>,
}

#[derive(Debug, Deserialize)]
struct Usage {
    total_tokens: Option<u64>,
}

#[derive(Debug, Clone)]
pub struct GatewayResponse {
    pub model: String,
    pub content: String,
    pub total_tokens: u64,
}

pub struct BudgetTracker {
    limit_per_task: u64,
    usage: Mutex<HashMap<String, u64>>,
}

impl BudgetTracker {
    pub fn new(limit_per_task: u64) -> Self {
        Self {
            limit_per_task,
            usage: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, task_id: &str) -> Result<(), GatewayError> {
        let used = self
            .usage
            .lock()
            .ok()
            .and_then(|m| m.get(task_id).copied())
            .unwrap_or(0);
        if used >= self.limit_per_task {
            return Err(GatewayError::BudgetExceeded {
                task_id: task_id.to_string(),
                used,
                limit: self.limit_per_task,
            });
        }
        Ok(())
    }

    pub fn add_tokens(&self, task_id: &str, tokens: u64) {
        if let Ok(mut map) = self.usage.lock() {
            *map.entry(task_id.to_string()).or_insert(0) += tokens;
        }
    }
}

pub struct OmniRouteClient {
    http: Client,
    settings: GatewaySettings,
    api_key: String,
    breaker: CircuitBreaker,
    budget: BudgetTracker,
}

impl OmniRouteClient {
    pub fn from_settings(settings: GatewaySettings) -> Result<Self, GatewayError> {
        let api_key = std::env::var(&settings.api_key_env)
            .map_err(|_| GatewayError::MissingApiKey(settings.api_key_env.clone()))?;
        let http = Client::builder()
            .timeout(Duration::from_secs(settings.timeout_secs))
            .build()?;
        let breaker = CircuitBreaker::new(settings.failure_threshold, settings.cooldown_secs);
        let budget = BudgetTracker::new(settings.max_tokens_per_task);
        Ok(Self {
            http,
            settings,
            api_key,
            breaker,
            budget,
        })
    }

    pub async fn complete_for_role(
        &self,
        task_id: &str,
        role: &str,
        messages: &[ChatMessage],
        temperature: f32,
    ) -> Result<GatewayResponse, GatewayError> {
        self.budget.check(task_id)?;
        let candidates = self.settings.roles.models_for(role);
        let endpoint = format!(
            "{}/chat/completions",
            self.settings.base_url.trim_end_matches('/')
        );

        for model in candidates {
            if !self.breaker.allow_request(model) {
                warn!(%model, %role, "circuit open; skipping model");
                continue;
            }

            let mut backoff_ms = 400u64;
            for attempt in 0..2 {
                let req = ChatRequest {
                    model,
                    messages,
                    temperature,
                };
                let resp = self
                    .http
                    .post(&endpoint)
                    .bearer_auth(&self.api_key)
                    .json(&req)
                    .send()
                    .await;

                match resp {
                    Ok(r) if r.status().is_success() => {
                        let parsed: ApiResponse = r.json().await?;
                        let content = parsed
                            .choices
                            .into_iter()
                            .next()
                            .and_then(|c| c.message.content)
                            .unwrap_or_default();
                        let tokens = parsed
                            .usage
                            .and_then(|u| u.total_tokens)
                            .unwrap_or(0);
                        self.breaker.record_success(model);
                        self.budget.add_tokens(task_id, tokens);
                        info!(%task_id, %role, %model, tokens, "gateway completion succeeded");
                        return Ok(GatewayResponse {
                            model: model.clone(),
                            content,
                            total_tokens: tokens,
                        });
                    }
                    Ok(r) => {
                        let status = r.status();
                        warn!(%model, %status, attempt, "gateway returned non-2xx");
                        self.breaker.record_failure(model);
                        if status.as_u16() == 429 || status.is_server_error() {
                            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                            backoff_ms *= 2;
                            continue;
                        }
                        break;
                    }
                    Err(err) => {
                        warn!(%model, %err, attempt, "gateway request failed");
                        self.breaker.record_failure(model);
                        tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                        backoff_ms *= 2;
                    }
                }
            }
        }

        Err(GatewayError::AllModelsExhausted(role.to_string()))
    }
}

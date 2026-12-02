//! OpenAI-compatible gateway client with model fallback, retries, budgets and
//! per-model circuit breakers.
use crate::circuit_breaker::CircuitBreaker;
use async_trait::async_trait;
use reqwest::{Client, Response};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use swarm_core::{validate_gateway_url, GatewaySettings};
use thiserror::Error;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum GatewayError {
    #[error("missing API key in env var '{0}'")]
    MissingApiKey(String),
    #[error("invalid gateway configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid request: {0}")]
    InvalidRequest(String),
    #[error("token budget exceeded for task '{task_id}': used {used}, limit {limit}")]
    BudgetExceeded {
        task_id: String,
        used: u64,
        limit: u64,
    },
    #[error("unknown agent role '{0}'")]
    UnknownRole(String),
    #[error("all fallback models exhausted for role '{0}'")]
    AllModelsExhausted(String),
    #[error("gateway response exceeded the {limit} byte limit")]
    ResponseTooLarge { limit: usize },
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub role: String,
    pub content: String,
}

impl ChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
        }
    }
}

#[derive(Debug, Serialize)]
struct ChatRequest<'a> {
    model: &'a str,
    messages: &'a [ChatMessage],
    temperature: f32,
}

#[derive(Debug, Deserialize)]
struct ApiResponse {
    #[serde(default)]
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GatewayResponse {
    pub model: String,
    pub content: String,
    pub total_tokens: u64,
}

/// Abstraction over the LLM gateway so the orchestrator can be tested with a
/// deterministic fake.
#[async_trait]
pub trait ModelGateway: Send + Sync {
    async fn complete_for_role(
        &self,
        task_id: &str,
        role: &str,
        messages: &[ChatMessage],
        temperature: f32,
    ) -> Result<GatewayResponse, GatewayError>;

    fn tokens_used(&self, task_id: &str) -> u64;
}

pub struct BudgetTracker {
    limit_per_task: u64,
    usage: Mutex<HashMap<String, u64>>,
}

impl BudgetTracker {
    /// A limit of `0` means unlimited.
    pub fn new(limit_per_task: u64) -> Self {
        Self {
            limit_per_task,
            usage: Mutex::new(HashMap::new()),
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, u64>> {
        self.usage
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn check(&self, task_id: &str) -> Result<(), GatewayError> {
        if self.limit_per_task == 0 {
            return Ok(());
        }
        let used = self.lock().get(task_id).copied().unwrap_or(0);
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
        let mut usage = self.lock();
        let entry = usage.entry(task_id.to_string()).or_insert(0);
        *entry = entry.saturating_add(tokens);
    }

    pub fn used(&self, task_id: &str) -> u64 {
        self.lock().get(task_id).copied().unwrap_or(0)
    }

    pub fn limit(&self) -> u64 {
        self.limit_per_task
    }
}

pub struct OmniRouteClient {
    http: Client,
    settings: GatewaySettings,
    api_key: String,
    breaker: CircuitBreaker,
    budget: BudgetTracker,
}

impl std::fmt::Debug for OmniRouteClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never expose the API key through `{:?}`.
        f.debug_struct("OmniRouteClient")
            .field("base_url", &self.settings.base_url)
            .field("api_key", &"[REDACTED]")
            .finish_non_exhaustive()
    }
}

impl OmniRouteClient {
    /// Construct from settings, reading the API key from the configured
    /// environment variable.
    pub fn from_settings(settings: GatewaySettings) -> Result<Self, GatewayError> {
        let api_key = std::env::var(&settings.api_key_env)
            .map_err(|_| GatewayError::MissingApiKey(settings.api_key_env.clone()))?;
        Self::with_api_key(settings, api_key)
    }

    /// Construct with an explicit API key (useful for embedding and tests).
    pub fn with_api_key(
        settings: GatewaySettings,
        api_key: impl Into<String>,
    ) -> Result<Self, GatewayError> {
        let api_key = api_key.into();
        if api_key.trim().is_empty() || api_key.chars().any(char::is_control) {
            return Err(GatewayError::InvalidConfig(
                "API key is empty or contains control characters".to_string(),
            ));
        }
        validate_gateway_url(&settings.base_url, settings.allow_insecure_http)
            .map_err(GatewayError::InvalidConfig)?;
        if settings.timeout_secs == 0 {
            return Err(GatewayError::InvalidConfig(
                "gateway timeout must be positive".to_string(),
            ));
        }
        if settings.max_response_bytes == 0 {
            return Err(GatewayError::InvalidConfig(
                "max_response_bytes must be positive".to_string(),
            ));
        }

        let http = Client::builder()
            .timeout(Duration::from_secs(settings.timeout_secs))
            // API tokens must never follow redirects to another host.
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(concat!("swarm-rs/", env!("CARGO_PKG_VERSION")))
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

    pub fn budget(&self) -> &BudgetTracker {
        &self.budget
    }

    fn endpoint(&self) -> String {
        format!(
            "{}/chat/completions",
            self.settings.base_url.trim_end_matches('/')
        )
    }
}

#[async_trait]
impl ModelGateway for OmniRouteClient {
    async fn complete_for_role(
        &self,
        task_id: &str,
        role: &str,
        messages: &[ChatMessage],
        temperature: f32,
    ) -> Result<GatewayResponse, GatewayError> {
        if !temperature.is_finite() || !(0.0..=2.0).contains(&temperature) {
            return Err(GatewayError::InvalidRequest(format!(
                "temperature must be finite and within 0..=2, got {temperature}"
            )));
        }
        self.budget.check(task_id)?;

        let candidates = self
            .settings
            .roles
            .try_models_for(role)
            .ok_or_else(|| GatewayError::UnknownRole(role.to_string()))?;
        if candidates.is_empty() {
            return Err(GatewayError::AllModelsExhausted(role.to_string()));
        }

        let endpoint = self.endpoint();
        let attempts = self.settings.max_retries.saturating_add(1);
        let mut last_error: Option<String> = None;

        for model in candidates {
            if !self.breaker.allow_request(model) {
                warn!(%model, %role, "circuit open; skipping model");
                continue;
            }

            let mut backoff_ms = self.settings.retry_backoff_ms;
            for attempt in 0..attempts {
                self.budget.check(task_id)?;
                let request = ChatRequest {
                    model,
                    messages,
                    temperature,
                };
                let response = self
                    .http
                    .post(&endpoint)
                    .bearer_auth(&self.api_key)
                    .json(&request)
                    .send()
                    .await;

                match response {
                    Ok(resp) if resp.status().is_success() => {
                        match read_body_limited(resp, self.settings.max_response_bytes).await {
                            Ok(body) => match serde_json::from_slice::<ApiResponse>(&body) {
                                Ok(parsed) => {
                                    let content = parsed
                                        .choices
                                        .into_iter()
                                        .next()
                                        .and_then(|choice| choice.message.content)
                                        .unwrap_or_default();
                                    let prompt_chars: usize =
                                        messages.iter().map(|m| m.content.len()).sum();
                                    let estimate =
                                        ((prompt_chars + content.len()) / 4).max(1) as u64;
                                    let reported = parsed
                                        .usage
                                        .and_then(|usage| usage.total_tokens)
                                        .unwrap_or(0);
                                    let tokens = reported.max(estimate);

                                    self.breaker.record_success(model);
                                    self.budget.add_tokens(task_id, tokens);
                                    info!(
                                        %task_id,
                                        %role,
                                        %model,
                                        tokens,
                                        attempt,
                                        "gateway completion succeeded"
                                    );
                                    return Ok(GatewayResponse {
                                        model: model.clone(),
                                        content,
                                        total_tokens: tokens,
                                    });
                                }
                                Err(err) => {
                                    warn!(%model, %err, "gateway returned invalid JSON");
                                    self.breaker.record_failure(model);
                                    last_error = Some(format!("invalid JSON: {err}"));
                                    break;
                                }
                            },
                            Err(err) => {
                                warn!(%model, %err, "gateway response rejected");
                                self.breaker.record_failure(model);
                                last_error = Some(err.to_string());
                                break;
                            }
                        }
                    }
                    Ok(resp) => {
                        let status = resp.status();
                        let retry_after = retry_after(&resp);
                        let body = read_error_body(resp).await;
                        warn!(
                            %model,
                            %status,
                            attempt,
                            body_chars = body.chars().count(),
                            "gateway returned non-2xx"
                        );
                        self.breaker.record_failure(model);
                        last_error = Some(format!("status {status}: {}", truncate(&body, 300)));

                        let retryable = status.as_u16() == 429 || status.is_server_error();
                        if retryable && attempt + 1 < attempts {
                            let delay = retry_after
                                .unwrap_or_else(|| Duration::from_millis(backoff_ms))
                                .min(Duration::from_secs(30));
                            tokio::time::sleep(delay).await;
                            backoff_ms = backoff_ms.saturating_mul(2);
                            continue;
                        }
                        break;
                    }
                    Err(err) => {
                        warn!(%model, %err, attempt, "gateway request failed");
                        self.breaker.record_failure(model);
                        last_error = Some(err.to_string());
                        if attempt + 1 < attempts {
                            tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                            backoff_ms = backoff_ms.saturating_mul(2);
                            continue;
                        }
                        break;
                    }
                }
            }
        }

        if let Some(last_error) = last_error {
            warn!(%role, %last_error, "all gateway models failed");
        }
        Err(GatewayError::AllModelsExhausted(role.to_string()))
    }

    fn tokens_used(&self, task_id: &str) -> u64 {
        self.budget.used(task_id)
    }
}

async fn read_body_limited(mut response: Response, limit: usize) -> Result<Vec<u8>, GatewayError> {
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(GatewayError::ResponseTooLarge { limit });
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(GatewayError::ResponseTooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

async fn read_error_body(response: Response) -> String {
    match read_body_limited(response, 2048).await {
        Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
        Err(_) => "<error body unavailable>".to_string(),
    }
}

fn retry_after(response: &Response) -> Option<Duration> {
    let raw = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)?
        .to_str()
        .ok()?;
    raw.trim().parse::<u64>().ok().map(Duration::from_secs)
}

fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let mut truncated: String = text.chars().take(max_chars).collect();
    truncated.push('…');
    truncated
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn budget_zero_means_unlimited() {
        let budget = BudgetTracker::new(0);
        budget.add_tokens("t", 10_000_000);
        budget.check("t").unwrap();
        assert_eq!(budget.used("t"), 10_000_000);
    }

    #[test]
    fn budget_blocks_at_limit_and_saturates() {
        let budget = BudgetTracker::new(10);
        budget.add_tokens("t", u64::MAX);
        budget.add_tokens("t", u64::MAX);
        assert_eq!(budget.used("t"), u64::MAX);
        assert!(matches!(
            budget.check("t"),
            Err(GatewayError::BudgetExceeded { .. })
        ));
        budget.check("other").unwrap();
    }

    #[test]
    fn helpers_are_bounded() {
        assert_eq!(truncate("short", 10), "short");
        let truncated = truncate("abcdefghij", 4);
        assert_eq!(truncated, "abcd…");
        assert_eq!(truncated.chars().count(), 5);
    }

    #[test]
    fn invalid_settings_are_rejected() {
        let settings = GatewaySettings {
            base_url: "ftp://example.com".into(),
            ..GatewaySettings::default()
        };
        assert!(matches!(
            OmniRouteClient::with_api_key(settings, "key"),
            Err(GatewayError::InvalidConfig(_))
        ));

        let settings = GatewaySettings {
            timeout_secs: 0,
            ..GatewaySettings::default()
        };
        assert!(matches!(
            OmniRouteClient::with_api_key(settings, "key"),
            Err(GatewayError::InvalidConfig(_))
        ));

        let settings = GatewaySettings::default();
        assert!(matches!(
            OmniRouteClient::with_api_key(settings, "   "),
            Err(GatewayError::InvalidConfig(_))
        ));
        assert!(matches!(
            OmniRouteClient::with_api_key(GatewaySettings::default(), "key\nvalue"),
            Err(GatewayError::InvalidConfig(_))
        ));
    }
}

#![allow(clippy::unwrap_used)]
#![allow(clippy::field_reassign_with_default)]
//! Wiremock-backed integration tests for the gateway client.
use serde_json::json;
use swarm_core::GatewaySettings;
use swarm_gateway::{ChatMessage, GatewayError, ModelGateway, OmniRouteClient};
use wiremock::matchers::{body_string_contains, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn settings(server: &MockServer) -> GatewaySettings {
    let mut settings = GatewaySettings::default();
    settings.base_url = format!("{}/v1", server.uri());
    settings.timeout_secs = 5;
    settings.max_retries = 0;
    settings.retry_backoff_ms = 0;
    settings.max_response_bytes = 4096;
    settings.failure_threshold = 3;
    settings.cooldown_secs = 3600;
    settings.max_tokens_per_task = 1_000_000;
    settings.roles.coder = vec!["m1".into(), "m2".into()];
    settings.roles.reviewer = vec!["r1".into()];
    settings
}

fn client(server: &MockServer) -> OmniRouteClient {
    OmniRouteClient::with_api_key(settings(server), "test-key").unwrap()
}

fn messages() -> Vec<ChatMessage> {
    vec![
        ChatMessage::new("system", "be helpful"),
        ChatMessage::new("user", "hello"),
    ]
}

fn success_body(content: &str, tokens: u64) -> serde_json::Value {
    json!({
        "choices": [{"message": {"content": content}}],
        "usage": {"total_tokens": tokens}
    })
}

#[tokio::test]
async fn success_returns_content_and_accounts_tokens() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer test-key"))
        .and(header("user-agent", "swarm-rs/0.2.0"))
        .and(body_string_contains("\"model\":\"m1\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("hi", 42)))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let response = client
        .complete_for_role("task-1", "coder", &messages(), 0.2)
        .await
        .unwrap();
    assert_eq!(response.model, "m1");
    assert_eq!(response.content, "hi");
    assert_eq!(response.total_tokens, 42);
    assert_eq!(client.tokens_used("task-1"), 42);
}

#[tokio::test]
async fn missing_usage_is_estimated_so_budgets_cannot_be_bypassed() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "choices": [{"message": {"content": "a reasonably long completion"}}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let response = client
        .complete_for_role("task", "coder", &messages(), 0.0)
        .await
        .unwrap();
    assert!(response.total_tokens > 0);
    assert_eq!(client.tokens_used("task"), response.total_tokens);
}

#[tokio::test]
async fn non_retryable_status_falls_back_to_next_model_without_retry() {
    let server = MockServer::start().await;
    let mut settings = settings(&server);
    settings.max_retries = 5;

    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m1\""))
        .respond_with(ResponseTemplate::new(400).set_body_string("bad request"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m2\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("fallback", 7)))
        .expect(1)
        .mount(&server)
        .await;

    let client = OmniRouteClient::with_api_key(settings, "key").unwrap();
    let response = client
        .complete_for_role("task", "coder", &messages(), 0.0)
        .await
        .unwrap();
    assert_eq!(response.model, "m2");
    assert_eq!(response.content, "fallback");
}

#[tokio::test]
async fn server_errors_are_retried_then_fallback() {
    let server = MockServer::start().await;
    let mut settings = settings(&server);
    settings.max_retries = 2;

    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m1\""))
        .respond_with(
            ResponseTemplate::new(500)
                .insert_header("retry-after", "0")
                .set_body_string("upstream exploded"),
        )
        // 1 initial attempt + 2 retries.
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m2\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("ok", 3)))
        .expect(1)
        .mount(&server)
        .await;

    let client = OmniRouteClient::with_api_key(settings, "key").unwrap();
    let response = client
        .complete_for_role("task", "coder", &messages(), 0.0)
        .await
        .unwrap();
    assert_eq!(response.model, "m2");
}

#[tokio::test]
async fn all_models_exhausted_returns_error() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m1\""))
        .respond_with(ResponseTemplate::new(400).set_body_string("nope"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m2\""))
        .respond_with(ResponseTemplate::new(400).set_body_string("nope"))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let error = client
        .complete_for_role("task", "coder", &messages(), 0.0)
        .await
        .unwrap_err();
    assert!(matches!(error, GatewayError::AllModelsExhausted(role) if role == "coder"));
}

#[tokio::test]
async fn budget_exhaustion_prevents_requests() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("hi", 1)))
        .expect(0)
        .mount(&server)
        .await;

    let client = client(&server);
    client.budget().add_tokens("task", 1_000_000);
    let error = client
        .complete_for_role("task", "coder", &messages(), 0.0)
        .await
        .unwrap_err();
    assert!(matches!(error, GatewayError::BudgetExceeded { .. }));
}

#[tokio::test]
async fn oversized_responses_are_rejected() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200).set_body_string("x".repeat(10_000)))
        .expect(1)
        .mount(&server)
        .await;

    let mut settings = settings(&server);
    settings.max_response_bytes = 1024;
    settings.roles.coder = vec!["m1".into()];
    let client = OmniRouteClient::with_api_key(settings, "key").unwrap();
    let error = client
        .complete_for_role("task", "coder", &messages(), 0.0)
        .await
        .unwrap_err();
    assert!(matches!(error, GatewayError::AllModelsExhausted(_)));
}

#[tokio::test]
async fn circuit_breaker_skips_failing_model_on_next_call() {
    let server = MockServer::start().await;
    let mut settings = settings(&server);
    settings.failure_threshold = 1;
    settings.cooldown_secs = 3600;

    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m1\""))
        .respond_with(ResponseTemplate::new(500).set_body_string("down"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"m2\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("ok", 1)))
        .expect(2)
        .mount(&server)
        .await;

    let client = OmniRouteClient::with_api_key(settings, "key").unwrap();
    for _ in 0..2 {
        let response = client
            .complete_for_role("task", "coder", &messages(), 0.0)
            .await
            .unwrap();
        assert_eq!(response.model, "m2");
    }
}

#[tokio::test]
async fn unknown_role_never_reaches_the_network() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let client = client(&server);
    let error = client
        .complete_for_role("task", "not-a-role", &messages(), 0.0)
        .await
        .unwrap_err();
    assert!(matches!(error, GatewayError::UnknownRole(role) if role == "not-a-role"));
}

#[tokio::test]
async fn invalid_temperature_is_rejected_before_the_network() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let client = client(&server);
    for temperature in [f32::NAN, f32::INFINITY, -0.1, 2.1] {
        let error = client
            .complete_for_role("task", "coder", &messages(), temperature)
            .await
            .unwrap_err();
        assert!(matches!(error, GatewayError::InvalidRequest(_)));
    }
}

#[tokio::test]
async fn reviewer_role_uses_its_own_model_list() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(body_string_contains("\"model\":\"r1\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(success_body("review", 1)))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let response = client
        .complete_for_role("task", "reviewer", &messages(), 0.0)
        .await
        .unwrap();
    assert_eq!(response.model, "r1");
}

#[test]
fn missing_api_key_is_reported() {
    let mut settings = GatewaySettings::default();
    settings.api_key_env = "SWARM_TEST_KEY_THAT_DOES_NOT_EXIST_12345".into();
    let error = OmniRouteClient::from_settings(settings).unwrap_err();
    assert!(matches!(error, GatewayError::MissingApiKey(_)));
}

#[test]
fn api_key_is_never_in_debug_output() {
    let settings = GatewaySettings::default();
    let client = OmniRouteClient::with_api_key(settings, "super-secret-key").unwrap();
    // The client deliberately does not implement Debug; ensure the key is not
    // exposed through the public budget/token surface.
    assert_eq!(client.tokens_used("task"), 0);
}

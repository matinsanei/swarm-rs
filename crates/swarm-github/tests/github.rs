#![allow(clippy::unwrap_used)]
//! Wiremock-backed integration tests for the GitHub client.
use serde_json::{json, Value};
use swarm_github::{GitHubApi, GitHubClient, GitHubError};
use wiremock::matchers::{body_string_contains, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer) -> GitHubClient {
    GitHubClient::with_base_url("acme", "widgets", "test-token", server.uri()).unwrap()
}

fn issue_json(number: u64, is_pr: bool) -> Value {
    let mut value = json!({
        "number": number,
        "title": format!("Issue {number}"),
        "body": "body text",
        "html_url": format!("https://github.com/acme/widgets/issues/{number}"),
        "labels": [{"name": "bug"}]
    });
    if is_pr {
        value["pull_request"] = json!({"url": "https://api.github.com/pulls/1"});
    }
    value
}

#[tokio::test]
async fn list_issues_sends_hardened_headers_and_filters_pull_requests() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues"))
        .and(query_param("state", "open"))
        .and(query_param("per_page", "100"))
        .and(query_param("page", "1"))
        .and(header("authorization", "Bearer test-token"))
        .and(header("accept", "application/vnd.github+json"))
        .and(header("user-agent", "swarm-rs/0.2.0"))
        .and(header("x-github-api-version", "2022-11-28"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_json(json!([issue_json(1, false), issue_json(2, true)])),
        )
        .expect(1)
        .mount(&server)
        .await;

    let issues = client(&server).list_open_issues().await.unwrap();
    assert_eq!(issues.len(), 1);
    assert_eq!(issues[0].number, 1);
    assert_eq!(issues[0].body.as_deref(), Some("body text"));
    assert_eq!(issues[0].labels[0].name, "bug");
}

#[tokio::test]
async fn issues_are_paginated_until_a_short_page() {
    let server = MockServer::start().await;
    let page_one: Vec<Value> = (1..=100).map(|number| issue_json(number, false)).collect();

    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues"))
        .and(query_param("page", "1"))
        .respond_with(ResponseTemplate::new(200).set_body_json(page_one))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues"))
        .and(query_param("page", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([issue_json(101, false)])))
        .expect(1)
        .mount(&server)
        .await;

    let issues = client(&server).list_open_issues().await.unwrap();
    assert_eq!(issues.len(), 101);
    assert_eq!(issues.last().unwrap().number, 101);
}

#[tokio::test]
async fn get_issue_returns_typed_issue() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/42"))
        .respond_with(ResponseTemplate::new(200).set_body_json(issue_json(42, false)))
        .expect(1)
        .mount(&server)
        .await;

    let issue = client(&server).get_issue(42).await.unwrap();
    assert_eq!(issue.number, 42);
    assert_eq!(issue.title, "Issue 42");
}

#[tokio::test]
async fn invalid_numbers_and_events_never_hit_the_network() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200))
        .expect(0)
        .mount(&server)
        .await;

    let client = client(&server);
    assert!(matches!(
        client.get_issue(0).await,
        Err(GitHubError::InvalidInput(_))
    ));
    assert!(matches!(
        client.create_issue_comment(1, "   ").await,
        Err(GitHubError::InvalidInput(_))
    ));
    assert!(matches!(
        client.submit_pr_review(1, "LGTM", "lgtm").await,
        Err(GitHubError::InvalidInput(_))
    ));
    assert!(matches!(
        client
            .create_pull_request("Fix", "swarm/x", "main", &"x".repeat(65_001))
            .await,
        Err(GitHubError::InvalidInput(_))
    ));
    assert!(matches!(
        client
            .create_pull_request("Fix", "main", "main", "body")
            .await,
        Err(GitHubError::InvalidInput(_))
    ));
    assert!(matches!(
        client.add_labels(1, &[]).await,
        Err(GitHubError::InvalidInput(_))
    ));
}

#[tokio::test]
async fn create_pull_request_serializes_payload() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(body_string_contains("\"head\":\"swarm/issue-1\""))
        .and(body_string_contains("\"base\":\"main\""))
        .and(body_string_contains("\"title\":\"Fix the bug\""))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({
            "number": 9,
            "html_url": "https://github.com/acme/widgets/pull/9",
            "state": "open"
        })))
        .expect(1)
        .mount(&server)
        .await;

    let pr = client(&server)
        .create_pull_request("Fix the bug", "swarm/issue-1", "main", "automated")
        .await
        .unwrap();
    assert_eq!(pr.number, 9);
    assert_eq!(pr.state, "open");
}

#[tokio::test]
async fn find_open_pull_request_uses_head_filter_and_returns_first() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .and(query_param("state", "open"))
        .and(query_param("head", "acme:swarm/issue-1"))
        .and(query_param("base", "main"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([{
            "number": 9,
            "html_url": "https://github.com/acme/widgets/pull/9"
        }])))
        .expect(1)
        .mount(&server)
        .await;

    let pr = client(&server)
        .find_open_pull_request("swarm/issue-1", "main")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(pr.number, 9);
}

#[tokio::test]
async fn find_open_pull_request_handles_empty_results() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/pulls"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;

    assert!(client(&server)
        .find_open_pull_request("swarm/issue-1", "main")
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn submit_review_and_merge_use_expected_payloads() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/pulls/9/reviews"))
        .and(body_string_contains("\"event\":\"APPROVE\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"id": 1})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/repos/acme/widgets/pulls/9/merge"))
        .and(body_string_contains("\"merge_method\":\"squash\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"merged": true})))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    client
        .submit_pr_review(9, "APPROVE", "adversarial reviewer approved")
        .await
        .unwrap();
    client.merge_pull_request(9).await.unwrap();
}

#[tokio::test]
async fn labels_and_comments_are_posted() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/labels"))
        .and(body_string_contains("\"needs-human\""))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/repos/acme/widgets/issues/42/comments"))
        .and(body_string_contains("review findings"))
        .respond_with(ResponseTemplate::new(201).set_body_json(json!({"id": 1})))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    client
        .add_labels(42, &["needs-human", "swarm"])
        .await
        .unwrap();
    client
        .create_issue_comment(42, "review findings: none")
        .await
        .unwrap();
}

#[tokio::test]
async fn check_runs_are_fetched_and_parsed() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/commits/feature%2Ffoo/check-runs"))
        .and(query_param("per_page", "100"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "total_count": 1,
            "check_runs": [{
                "name": "CI",
                "status": "completed",
                "conclusion": "success"
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let runs = client(&server).get_check_runs("feature/foo").await.unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].name, "CI");
    assert_eq!(runs[0].conclusion.as_deref(), Some("success"));
}

#[tokio::test]
async fn api_errors_are_mapped_and_bodies_are_bounded() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues/404"))
        .respond_with(ResponseTemplate::new(404).set_body_string("x".repeat(10_000)))
        .expect(1)
        .mount(&server)
        .await;

    let error = client(&server).get_issue(404).await.unwrap_err();
    match error {
        GitHubError::Api { status, body } => {
            assert_eq!(status, 404);
            assert!(
                body.chars().count() <= 1025,
                "body was {} chars",
                body.chars().count()
            );
        }
        other => panic!("unexpected error: {other:?}"),
    }
}

#[tokio::test]
async fn rate_limits_are_reported_with_retry_hint() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues"))
        .respond_with(
            ResponseTemplate::new(429)
                .insert_header("retry-after", "30")
                .set_body_string("slow down"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let error = client(&server).list_open_issues().await.unwrap_err();
    assert!(matches!(
        error,
        GitHubError::RateLimited {
            retry_after_secs: Some(30)
        }
    ));
}

#[tokio::test]
async fn forbidden_with_exhausted_quota_is_a_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/repos/acme/widgets/issues"))
        .respond_with(ResponseTemplate::new(403).insert_header("x-ratelimit-remaining", "0"))
        .expect(1)
        .mount(&server)
        .await;

    let error = client(&server).list_open_issues().await.unwrap_err();
    assert!(matches!(
        error,
        GitHubError::RateLimited {
            retry_after_secs: None
        }
    ));
}

//! Minimal, hardened GitHub REST client.
//!
//! * Tokens are only ever placed in the `Authorization` header; they are never
//!   logged or included in error messages.
//! * Redirects are disabled so a 3xx cannot move the token to another host.
//! * Responses are size-capped before parsing.
//! * Inputs that compose URLs (owner, repo, branch, review event) are validated.
use async_trait::async_trait;
use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::{Client, RequestBuilder, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use thiserror::Error;
use url::{Host, Url};

const DEFAULT_API_URL: &str = "https://api.github.com";
const MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const MAX_ERROR_BODY_CHARS: usize = 1024;

#[derive(Debug, Error)]
pub enum GitHubError {
    #[error("missing GITHUB_TOKEN environment variable")]
    MissingToken,
    #[error("invalid GitHub configuration: {0}")]
    InvalidConfig(String),
    #[error("invalid GitHub input: {0}")]
    InvalidInput(String),
    #[error("github api error ({status}): {body}")]
    Api { status: u16, body: String },
    #[error("github rate limit exceeded (retry after {retry_after_secs:?} seconds)")]
    RateLimited { retry_after_secs: Option<u64> },
    #[error("github response exceeded the {limit} byte limit")]
    ResponseTooLarge { limit: usize },
    #[error("invalid github response body: {0}")]
    InvalidResponse(String),
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Label {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub html_url: String,
    #[serde(default)]
    pub labels: Vec<Label>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct PullRequest {
    pub number: u64,
    pub html_url: String,
    #[serde(default)]
    pub state: String,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct CheckRun {
    pub name: String,
    pub status: String,
    pub conclusion: Option<String>,
}

#[derive(Deserialize)]
struct RawIssue {
    number: u64,
    title: String,
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    labels: Vec<Label>,
    #[serde(default)]
    pull_request: Option<Value>,
}

impl From<RawIssue> for Issue {
    fn from(raw: RawIssue) -> Self {
        Self {
            number: raw.number,
            title: raw.title,
            body: raw.body,
            html_url: raw.html_url,
            labels: raw.labels,
        }
    }
}

#[derive(Deserialize)]
struct CheckRunsResponse {
    #[serde(default)]
    check_runs: Vec<CheckRun>,
}

#[derive(Serialize)]
struct CreatePrRequest<'a> {
    title: &'a str,
    head: &'a str,
    base: &'a str,
    body: &'a str,
}

#[derive(Serialize)]
struct CreateReviewRequest<'a> {
    body: &'a str,
    event: &'a str,
}

#[derive(Serialize)]
struct MergePrRequest<'a> {
    merge_method: &'a str,
}

#[derive(Serialize)]
struct LabelsRequest<'a> {
    labels: &'a [&'a str],
}

#[derive(Serialize)]
struct CommentRequest<'a> {
    body: &'a str,
}

/// Async GitHub surface so the orchestrator can use a fake in tests.
#[async_trait]
pub trait GitHubApi: Send + Sync {
    async fn list_open_issues(&self) -> Result<Vec<Issue>, GitHubError>;
    async fn get_issue(&self, issue_number: u64) -> Result<Issue, GitHubError>;
    async fn create_issue_comment(&self, issue_number: u64, body: &str) -> Result<(), GitHubError>;
    async fn find_open_pull_request(
        &self,
        head: &str,
        base: &str,
    ) -> Result<Option<PullRequest>, GitHubError>;
    async fn create_pull_request(
        &self,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest, GitHubError>;
    async fn submit_pr_review(
        &self,
        pr_number: u64,
        event: &str,
        body: &str,
    ) -> Result<(), GitHubError>;
    async fn merge_pull_request(&self, pr_number: u64) -> Result<(), GitHubError>;
    async fn add_labels(&self, issue_number: u64, labels: &[&str]) -> Result<(), GitHubError>;
    async fn get_check_runs(&self, reference: &str) -> Result<Vec<CheckRun>, GitHubError>;
}

pub struct GitHubClient {
    http: Client,
    owner: String,
    repo: String,
    base_url: String,
}

impl std::fmt::Debug for GitHubClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // The token lives in default headers and is never exposed here.
        f.debug_struct("GitHubClient")
            .field("owner", &self.owner)
            .field("repo", &self.repo)
            .field("base_url", &self.base_url)
            .finish_non_exhaustive()
    }
}

pub const REVIEW_EVENTS: &[&str] = &["APPROVE", "REQUEST_CHANGES", "COMMENT"];

impl GitHubClient {
    pub fn from_env(
        owner: impl Into<String>,
        repo: impl Into<String>,
    ) -> Result<Self, GitHubError> {
        let token = std::env::var("GITHUB_TOKEN").map_err(|_| GitHubError::MissingToken)?;
        let base_url = std::env::var("GITHUB_API_URL")
            .ok()
            .filter(|value| !value.trim().is_empty())
            .unwrap_or_else(|| DEFAULT_API_URL.to_string());
        Self::with_base_url(owner, repo, token, base_url)
    }

    pub fn new(
        owner: impl Into<String>,
        repo: impl Into<String>,
        token: impl Into<String>,
    ) -> Result<Self, GitHubError> {
        Self::with_base_url(owner, repo, token, DEFAULT_API_URL)
    }

    pub fn with_base_url(
        owner: impl Into<String>,
        repo: impl Into<String>,
        token: impl Into<String>,
        base_url: impl Into<String>,
    ) -> Result<Self, GitHubError> {
        let owner = owner.into();
        let repo = repo.into();
        let token = token.into();
        let base_url = base_url.into();

        validate_slug("owner", &owner)?;
        validate_slug("repo", &repo)?;
        if token.trim().is_empty() || token.chars().any(char::is_control) {
            return Err(GitHubError::InvalidConfig(
                "GITHUB_TOKEN is empty or contains control characters".to_string(),
            ));
        }
        let parsed = Url::parse(base_url.trim())
            .map_err(|err| GitHubError::InvalidConfig(format!("invalid API URL: {err}")))?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(GitHubError::InvalidConfig(
                "GitHub API URL must use http or https".to_string(),
            ));
        }
        if parsed.scheme() == "http" {
            let loopback = match parsed.host() {
                Some(Host::Ipv4(ip)) => ip.is_loopback(),
                Some(Host::Ipv6(ip)) => ip.is_loopback(),
                Some(Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
                None => false,
            };
            if !loopback {
                return Err(GitHubError::InvalidConfig(
                    "plain HTTP is only allowed for loopback GitHub API hosts".to_string(),
                ));
            }
        }
        if parsed.host().is_none() {
            return Err(GitHubError::InvalidConfig(
                "GitHub API URL has no host".to_string(),
            ));
        }
        if !parsed.username().is_empty() || parsed.password().is_some() {
            return Err(GitHubError::InvalidConfig(
                "credentials in the API URL are not allowed".to_string(),
            ));
        }
        if parsed.query().is_some() || parsed.fragment().is_some() {
            return Err(GitHubError::InvalidConfig(
                "query strings and fragments are not allowed in the API URL".to_string(),
            ));
        }

        let mut headers = HeaderMap::new();
        headers.insert(
            USER_AGENT,
            HeaderValue::from_static(concat!("swarm-rs/", env!("CARGO_PKG_VERSION"))),
        );
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        headers.insert(
            "x-github-api-version",
            HeaderValue::from_static("2022-11-28"),
        );
        let auth = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|_| {
            GitHubError::InvalidConfig("token is not a valid header value".to_string())
        })?;
        headers.insert(AUTHORIZATION, auth);

        let http = Client::builder()
            .default_headers(headers)
            .timeout(Duration::from_secs(30))
            // Never forward an Authorization header through a redirect.
            .redirect(reqwest::redirect::Policy::none())
            .build()?;

        Ok(Self {
            http,
            owner,
            repo,
            base_url: base_url.trim().trim_end_matches('/').to_string(),
        })
    }

    fn repo_path(&self, suffix: &str) -> String {
        format!(
            "{}/repos/{}/{}{}",
            self.base_url, self.owner, self.repo, suffix
        )
    }

    async fn send(&self, request: RequestBuilder) -> Result<Response, GitHubError> {
        let response = request.send().await?;
        let status = response.status();
        if status.is_success() {
            return Ok(response);
        }

        let retry_after_secs = rate_limit_info(&response);
        if let Some(retry_after_secs) = retry_after_secs {
            return Err(GitHubError::RateLimited { retry_after_secs });
        }

        let body = match read_body_limited(response, MAX_ERROR_BODY_CHARS * 4).await {
            Ok(bytes) => truncate(&String::from_utf8_lossy(&bytes), MAX_ERROR_BODY_CHARS),
            Err(_) => "<error body unavailable>".to_string(),
        };
        Err(GitHubError::Api {
            status: status.as_u16(),
            body,
        })
    }

    async fn read_json<T: serde::de::DeserializeOwned>(
        &self,
        response: Response,
    ) -> Result<T, GitHubError> {
        let body = read_body_limited(response, MAX_RESPONSE_BYTES).await?;
        serde_json::from_slice(&body)
            .map_err(|err| GitHubError::InvalidResponse(format!("invalid JSON: {err}")))
    }

    fn validate_common(&self, issue_number: u64) -> Result<(), GitHubError> {
        if issue_number == 0 {
            return Err(GitHubError::InvalidInput(
                "issue/PR number must be positive".to_string(),
            ));
        }
        Ok(())
    }
}

#[async_trait]
impl GitHubApi for GitHubClient {
    async fn list_open_issues(&self) -> Result<Vec<Issue>, GitHubError> {
        const PER_PAGE: usize = 100;
        const MAX_PAGES: usize = 20;

        let mut issues = Vec::new();
        for page in 1..=MAX_PAGES {
            let url = format!(
                "{}?state=open&per_page={PER_PAGE}&page={page}",
                self.repo_path("/issues")
            );
            let response = self.send(self.http.get(&url)).await?;
            let raw: Vec<RawIssue> = self.read_json(response).await?;
            let raw_len = raw.len();
            issues.extend(
                raw.into_iter()
                    .filter(|issue| issue.pull_request.is_none())
                    .map(Issue::from),
            );
            if raw_len < PER_PAGE {
                break;
            }
        }
        Ok(issues)
    }

    async fn get_issue(&self, issue_number: u64) -> Result<Issue, GitHubError> {
        self.validate_common(issue_number)?;
        let url = self.repo_path(&format!("/issues/{issue_number}"));
        let response = self.send(self.http.get(&url)).await?;
        let raw: RawIssue = self.read_json(response).await?;
        Ok(raw.into())
    }

    async fn create_issue_comment(&self, issue_number: u64, body: &str) -> Result<(), GitHubError> {
        self.validate_common(issue_number)?;
        validate_text("comment", body, 65_000)?;
        let url = self.repo_path(&format!("/issues/{issue_number}/comments"));
        self.send(self.http.post(&url).json(&CommentRequest { body }))
            .await?;
        Ok(())
    }

    async fn find_open_pull_request(
        &self,
        head: &str,
        base: &str,
    ) -> Result<Option<PullRequest>, GitHubError> {
        validate_ref("head branch", head)?;
        validate_ref("base branch", base)?;
        let url = self.repo_path("/pulls");
        let head_filter = format!("{}:{head}", self.owner);
        let response = self
            .send(self.http.get(&url).query(&[
                ("state", "open"),
                ("head", head_filter.as_str()),
                ("base", base),
            ]))
            .await?;
        let pulls: Vec<PullRequest> = self.read_json(response).await?;
        Ok(pulls.into_iter().next())
    }

    async fn create_pull_request(
        &self,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest, GitHubError> {
        validate_text("PR title", title, 256)?;
        validate_ref("head branch", head)?;
        validate_ref("base branch", base)?;
        if head == base {
            return Err(GitHubError::InvalidInput(
                "head and base branches must differ".to_string(),
            ));
        }
        if body.len() > 65_000 {
            return Err(GitHubError::InvalidInput(
                "PR body exceeds 65000 bytes".to_string(),
            ));
        }
        let url = self.repo_path("/pulls");
        let response = self
            .send(self.http.post(&url).json(&CreatePrRequest {
                title,
                head,
                base,
                body,
            }))
            .await?;
        self.read_json(response).await
    }

    async fn submit_pr_review(
        &self,
        pr_number: u64,
        event: &str,
        body: &str,
    ) -> Result<(), GitHubError> {
        self.validate_common(pr_number)?;
        if !REVIEW_EVENTS.contains(&event) {
            return Err(GitHubError::InvalidInput(format!(
                "review event must be one of {REVIEW_EVENTS:?}"
            )));
        }
        if body.len() > 65_000 {
            return Err(GitHubError::InvalidInput(
                "review body exceeds 65000 bytes".to_string(),
            ));
        }
        let url = self.repo_path(&format!("/pulls/{pr_number}/reviews"));
        self.send(
            self.http
                .post(&url)
                .json(&CreateReviewRequest { body, event }),
        )
        .await?;
        Ok(())
    }

    async fn merge_pull_request(&self, pr_number: u64) -> Result<(), GitHubError> {
        self.validate_common(pr_number)?;
        let url = self.repo_path(&format!("/pulls/{pr_number}/merge"));
        self.send(self.http.put(&url).json(&MergePrRequest {
            merge_method: "squash",
        }))
        .await?;
        Ok(())
    }

    async fn add_labels(&self, issue_number: u64, labels: &[&str]) -> Result<(), GitHubError> {
        self.validate_common(issue_number)?;
        if labels.is_empty() {
            return Err(GitHubError::InvalidInput(
                "at least one label is required".to_string(),
            ));
        }
        for label in labels {
            validate_text("label", label, 50)?;
        }
        let url = self.repo_path(&format!("/issues/{issue_number}/labels"));
        self.send(self.http.post(&url).json(&LabelsRequest { labels }))
            .await?;
        Ok(())
    }

    async fn get_check_runs(&self, reference: &str) -> Result<Vec<CheckRun>, GitHubError> {
        validate_ref("reference", reference)?;
        let mut url = Url::parse(&self.base_url)
            .map_err(|err| GitHubError::InvalidConfig(err.to_string()))?;
        {
            let mut segments = url
                .path_segments_mut()
                .map_err(|_| GitHubError::InvalidConfig("base URL cannot be a base".into()))?;
            segments.pop_if_empty();
            segments.extend([
                "repos",
                self.owner.as_str(),
                self.repo.as_str(),
                "commits",
                reference,
                "check-runs",
            ]);
        }
        url.query_pairs_mut().append_pair("per_page", "100");
        let response = self.send(self.http.get(url)).await?;
        let parsed: CheckRunsResponse = self.read_json(response).await?;
        Ok(parsed.check_runs)
    }
}

fn validate_slug(kind: &str, value: &str) -> Result<(), GitHubError> {
    if value.is_empty()
        || value.len() > 100
        || value == "."
        || value == ".."
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(GitHubError::InvalidConfig(format!(
            "invalid repository {kind}: '{value}'"
        )));
    }
    Ok(())
}

fn validate_text(kind: &str, value: &str, max_bytes: usize) -> Result<(), GitHubError> {
    if value.trim().is_empty() {
        return Err(GitHubError::InvalidInput(format!(
            "{kind} must not be empty"
        )));
    }
    if value.len() > max_bytes {
        return Err(GitHubError::InvalidInput(format!(
            "{kind} exceeds {max_bytes} bytes"
        )));
    }
    if value.contains('\0') {
        return Err(GitHubError::InvalidInput(format!(
            "{kind} contains a NUL byte"
        )));
    }
    Ok(())
}

fn validate_ref(kind: &str, value: &str) -> Result<(), GitHubError> {
    swarm_core_ref_validation(value)
        .map_err(|reason| GitHubError::InvalidInput(format!("invalid {kind} '{value}': {reason}")))
}

/// Local copy of the conservative ref rules to keep this crate independent of
/// `swarm-core` (the GitHub client is also usable on its own).
fn swarm_core_ref_validation(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 255 {
        return Err("must be 1..=255 bytes".to_string());
    }
    if name.starts_with('-') || name == "HEAD" {
        return Err("must not start with '-' or equal HEAD".to_string());
    }
    if name.starts_with('/')
        || name.ends_with('/')
        || name.ends_with('.')
        || name.contains("..")
        || name.contains("@{")
        || name.contains("//")
        || name.ends_with(".lock")
    {
        return Err("contains a forbidden sequence".to_string());
    }
    if name
        .chars()
        .any(|c| c.is_whitespace() || c.is_control() || "~^:?*[\\".contains(c))
    {
        return Err("contains a forbidden character".to_string());
    }
    Ok(())
}

async fn read_body_limited(mut response: Response, limit: usize) -> Result<Vec<u8>, GitHubError> {
    if let Some(length) = response.content_length() {
        if length > limit as u64 {
            return Err(GitHubError::ResponseTooLarge { limit });
        }
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        if body.len().saturating_add(chunk.len()) > limit {
            return Err(GitHubError::ResponseTooLarge { limit });
        }
        body.extend_from_slice(&chunk);
    }
    Ok(body)
}

fn rate_limit_info(response: &Response) -> Option<Option<u64>> {
    let status = response.status();
    let remaining = response
        .headers()
        .get("x-ratelimit-remaining")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    let limited = status.as_u16() == 429 || (status.as_u16() == 403 && remaining == Some(0));
    if !limited {
        return None;
    }

    if let Some(seconds) = response
        .headers()
        .get(reqwest::header::RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok())
    {
        return Some(Some(seconds));
    }

    let reset = response
        .headers()
        .get("x-ratelimit-reset")
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse::<u64>().ok());
    match reset {
        Some(reset) => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            Some(Some(reset.saturating_sub(now)))
        }
        None => Some(None),
    }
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
    fn rejects_unsafe_repository_slugs() {
        for owner in ["", ".", "..", "a/b", "a b", "a?b", &"x".repeat(101)] {
            assert!(
                GitHubClient::new(owner, "repo", "token").is_err(),
                "{owner}"
            );
        }
        for repo in ["", ".", "..", "a\\b", "a#b"] {
            assert!(GitHubClient::new("owner", repo, "token").is_err(), "{repo}");
        }
    }

    #[test]
    fn rejects_bad_tokens_and_urls() {
        assert!(GitHubClient::new("o", "r", "").is_err());
        assert!(GitHubClient::new("o", "r", "bad\ntoken").is_err());
        assert!(GitHubClient::new("o", "r", "token").is_ok());
        for url in [
            "ftp://example.com",
            "http://github.example.com",
            "https://user:pass@example.com",
            "https://example.com?x=1",
            "https://example.com#frag",
            "not a url",
        ] {
            assert!(
                GitHubClient::with_base_url("o", "r", "token", url).is_err(),
                "{url}"
            );
        }
    }

    #[test]
    fn review_events_are_allow_listed() {
        assert!(REVIEW_EVENTS.contains(&"APPROVE"));
        assert!(!REVIEW_EVENTS.contains(&"LGTM"));
    }

    #[test]
    fn ref_validation_is_conservative() {
        assert!(validate_ref("branch", "swarm/issue-1").is_ok());
        for invalid in ["", "-x", "HEAD", "a..b", "a b", "a~b", "/x", "x/", "x//y"] {
            assert!(validate_ref("branch", invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn debug_does_not_expose_token() {
        let client = GitHubClient::new("owner", "repo", "super-secret-token").unwrap();
        let rendered = format!("{client:?}");
        assert!(!rendered.contains("super-secret-token"));
        assert!(rendered.contains("owner"));
    }
}

use reqwest::header::{HeaderMap, HeaderValue, ACCEPT, AUTHORIZATION, USER_AGENT};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum GitHubError {
    #[error("missing GITHUB_TOKEN environment variable")]
    MissingToken,
    #[error("invalid header value")]
    InvalidHeader,
    #[error("http error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("github api error ({status}): {body}")]
    Api { status: u16, body: String },
}

#[derive(Debug, Clone, Deserialize)]
pub struct Issue {
    pub number: u64,
    pub title: String,
    pub body: Option<String>,
    pub html_url: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PullRequest {
    pub number: u64,
    pub html_url: String,
}

#[derive(Debug, Serialize)]
struct CreatePrRequest<'a> {
    title: &'a str,
    head: &'a str,
    base: &'a str,
    body: &'a str,
}

#[derive(Debug, Serialize)]
struct CreateReviewRequest<'a> {
    body: &'a str,
    event: &'a str,
}

#[derive(Debug, Serialize)]
struct MergePrRequest<'a> {
    merge_method: &'a str,
}

#[derive(Debug, Serialize)]
struct LabelsRequest<'a> {
    labels: &'a [&'a str],
}

pub struct GitHubClient {
    http: Client,
    owner: String,
    repo: String,
}

impl GitHubClient {
    pub fn from_env(
        owner: impl Into<String>,
        repo: impl Into<String>,
    ) -> Result<Self, GitHubError> {
        let token = std::env::var("GITHUB_TOKEN").map_err(|_| GitHubError::MissingToken)?;
        let mut headers = HeaderMap::new();
        headers.insert(USER_AGENT, HeaderValue::from_static("swarm-rs/0.1"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/vnd.github+json"),
        );
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| GitHubError::InvalidHeader)?;
        headers.insert(AUTHORIZATION, auth);

        let http = Client::builder().default_headers(headers).build()?;
        Ok(Self {
            http,
            owner: owner.into(),
            repo: repo.into(),
        })
    }

    pub async fn list_open_issues(&self) -> Result<Vec<Issue>, GitHubError> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/issues?state=open&per_page=30",
            self.owner, self.repo
        );
        let resp = self.http.get(&url).send().await?;
        if !resp.status().is_success() {
            return Err(GitHubError::Api {
                status: resp.status().as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(resp.json().await?)
    }

    pub async fn create_pull_request(
        &self,
        title: &str,
        head: &str,
        base: &str,
        body: &str,
    ) -> Result<PullRequest, GitHubError> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/pulls",
            self.owner, self.repo
        );
        let resp = self
            .http
            .post(&url)
            .json(&CreatePrRequest {
                title,
                head,
                base,
                body,
            })
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(GitHubError::Api {
                status: resp.status().as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(resp.json().await?)
    }

    pub async fn submit_pr_review(
        &self,
        pr_number: u64,
        event: &str,
        body: &str,
    ) -> Result<(), GitHubError> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/pulls/{pr_number}/reviews",
            self.owner, self.repo
        );
        let resp = self
            .http
            .post(&url)
            .json(&CreateReviewRequest { body, event })
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(GitHubError::Api {
                status: resp.status().as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(())
    }

    pub async fn merge_pull_request(&self, pr_number: u64) -> Result<(), GitHubError> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/pulls/{pr_number}/merge",
            self.owner, self.repo
        );
        let resp = self
            .http
            .put(&url)
            .json(&MergePrRequest {
                merge_method: "squash",
            })
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(GitHubError::Api {
                status: resp.status().as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(())
    }

    pub async fn add_labels(&self, issue_number: u64, labels: &[&str]) -> Result<(), GitHubError> {
        let url = format!(
            "https://api.github.com/repos/{}/{}/issues/{issue_number}/labels",
            self.owner, self.repo
        );
        let resp = self
            .http
            .post(&url)
            .json(&LabelsRequest { labels })
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(GitHubError::Api {
                status: resp.status().as_u16(),
                body: resp.text().await.unwrap_or_default(),
            });
        }
        Ok(())
    }
}

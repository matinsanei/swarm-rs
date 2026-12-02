#![allow(clippy::unwrap_used)]
#![allow(clippy::field_reassign_with_default)]
//! End-to-end pipeline tests with scripted model/GitHub fakes and a real
//! temporary git repository.
use async_trait::async_trait;
use serde_json::json;
use std::collections::VecDeque;
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;
use std::sync::{Arc, Mutex};
use swarm_agents::{PipelineTaskRunner, TaskRunner};
use swarm_core::{AuditLogger, SwarmConfig, TaskNode, TaskStatus};
use swarm_gateway::{ChatMessage, GatewayError, GatewayResponse, ModelGateway};
use swarm_github::{CheckRun, GitHubApi, GitHubError, Issue, PullRequest};

struct Call {
    role: String,
    messages: Vec<ChatMessage>,
}

struct ScriptedGateway {
    queue: Mutex<VecDeque<(String, String)>>,
    calls: Mutex<Vec<Call>>,
}

impl ScriptedGateway {
    fn new(script: Vec<(&str, String)>) -> Self {
        Self {
            queue: Mutex::new(
                script
                    .into_iter()
                    .map(|(role, content)| (role.into(), content))
                    .collect(),
            ),
            calls: Mutex::new(Vec::new()),
        }
    }
}

#[async_trait]
impl ModelGateway for ScriptedGateway {
    async fn complete_for_role(
        &self,
        _task_id: &str,
        role: &str,
        messages: &[ChatMessage],
        _temperature: f32,
    ) -> Result<GatewayResponse, GatewayError> {
        self.calls.lock().unwrap().push(Call {
            role: role.to_string(),
            messages: messages.to_vec(),
        });
        let mut queue = self.queue.lock().unwrap();
        let position = queue.iter().position(|(queued, _)| queued == role);
        let Some(position) = position else {
            return Err(GatewayError::AllModelsExhausted(role.to_string()));
        };
        let (_, content) = queue.remove(position).unwrap();
        Ok(GatewayResponse {
            model: format!("fake-{role}"),
            content,
            total_tokens: 1,
        })
    }

    fn tokens_used(&self, _task_id: &str) -> u64 {
        0
    }
}

#[derive(Default)]
struct FakeGitHub {
    existing_pr: Mutex<Option<PullRequest>>,
    prs: Mutex<Vec<(String, String, String)>>,
    reviews: Mutex<Vec<(u64, String)>>,
    labels: Mutex<Vec<(u64, Vec<String>)>>,
    comments: Mutex<Vec<(u64, String)>>,
    merges: Mutex<Vec<u64>>,
}

#[async_trait]
impl GitHubApi for FakeGitHub {
    async fn list_open_issues(&self) -> Result<Vec<Issue>, GitHubError> {
        Ok(Vec::new())
    }

    async fn get_issue(&self, _issue_number: u64) -> Result<Issue, GitHubError> {
        Err(GitHubError::Api {
            status: 404,
            body: "not found".into(),
        })
    }

    async fn create_issue_comment(&self, issue_number: u64, body: &str) -> Result<(), GitHubError> {
        self.comments
            .lock()
            .unwrap()
            .push((issue_number, body.to_string()));
        Ok(())
    }

    async fn find_open_pull_request(
        &self,
        _head: &str,
        _base: &str,
    ) -> Result<Option<PullRequest>, GitHubError> {
        Ok(self.existing_pr.lock().unwrap().clone())
    }

    async fn create_pull_request(
        &self,
        title: &str,
        head: &str,
        base: &str,
        _body: &str,
    ) -> Result<PullRequest, GitHubError> {
        self.prs
            .lock()
            .unwrap()
            .push((title.to_string(), head.to_string(), base.to_string()));
        Ok(PullRequest {
            number: 7,
            html_url: "https://example.test/pull/7".into(),
            state: "open".into(),
        })
    }

    async fn submit_pr_review(
        &self,
        pr_number: u64,
        event: &str,
        _body: &str,
    ) -> Result<(), GitHubError> {
        self.reviews
            .lock()
            .unwrap()
            .push((pr_number, event.to_string()));
        Ok(())
    }

    async fn merge_pull_request(&self, pr_number: u64) -> Result<(), GitHubError> {
        self.merges.lock().unwrap().push(pr_number);
        Ok(())
    }

    async fn add_labels(&self, issue_number: u64, labels: &[&str]) -> Result<(), GitHubError> {
        self.labels
            .lock()
            .unwrap()
            .push((issue_number, labels.iter().map(|l| l.to_string()).collect()));
        Ok(())
    }

    async fn get_check_runs(&self, _reference: &str) -> Result<Vec<CheckRun>, GitHubError> {
        Ok(Vec::new())
    }
}

struct Repo {
    dir: tempfile::TempDir,
    remote: tempfile::TempDir,
}

fn run_git(dir: &Path, args: &[&str]) -> std::process::Output {
    let output = StdCommand::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("git is installed");
    assert!(
        output.status.success(),
        "git {args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn init_repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init", "-q", "-b", "main"]);
    run_git(dir.path(), &["config", "user.email", "swarm@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Swarm Test"]);
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.txt"), "bug").unwrap();
    run_git(dir.path(), &["add", "-A"]);
    run_git(dir.path(), &["commit", "-q", "-m", "initial"]);

    let remote = tempfile::tempdir().unwrap();
    run_git(remote.path(), &["init", "--bare", "-q"]);
    run_git(
        dir.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );
    Repo { dir, remote }
}

fn remote_has_branch(repo: &Repo, branch: &str) -> bool {
    StdCommand::new("git")
        .args(["rev-parse", "--verify", &format!("refs/heads/{branch}")])
        .current_dir(repo.remote.path())
        .output()
        .unwrap()
        .status
        .success()
}

fn base_config(dir: &Path) -> SwarmConfig {
    let mut config = SwarmConfig::default();
    config.swarm.workers = 1;
    config.swarm.max_review_rounds = 2;
    config.swarm.max_edits_per_round = 10;
    config.swarm.max_file_bytes = 4096;
    config.swarm.require_tests = true;
    config.swarm.test_command = "grep -q fixed src/lib.txt".into();
    config.swarm.lint_command = String::new();
    config.swarm.command_timeout_secs = 15;
    config.swarm.state_db = dir.join(".swarm/state.db").to_string_lossy().to_string();
    config.swarm.audit_log = dir
        .join(".swarm/logs/events.jsonl")
        .to_string_lossy()
        .to_string();
    config.swarm.worktree_root = dir.join(".swarm/worktrees").to_string_lossy().to_string();
    config.validate().unwrap();
    config
}

fn task(scope_paths: Vec<&str>) -> TaskNode {
    TaskNode::new(
        "task",
        Some(1),
        "Fix the bug",
        "The bug description",
        scope_paths
            .into_iter()
            .map(|path| path.to_string())
            .collect(),
        Vec::new(),
    )
}

fn default_task() -> TaskNode {
    task(vec!["src", "tests"])
}

fn coder(edits: &[(&str, &str)]) -> String {
    let edits: Vec<_> = edits
        .iter()
        .map(|(path, content)| json!({"path": path, "content": content}))
        .collect();
    json!({"summary": "fix", "edits": edits}).to_string()
}

fn approve() -> String {
    json!({"decision": "APPROVE", "findings": []}).to_string()
}

fn request_changes(finding: &str) -> String {
    json!({"decision": "REQUEST_CHANGES", "findings": [finding]}).to_string()
}

fn runner(
    config: SwarmConfig,
    repo: &Repo,
    gateway: Arc<ScriptedGateway>,
    github: Arc<FakeGitHub>,
) -> PipelineTaskRunner {
    let audit = Arc::new(AuditLogger::open(&config.swarm.audit_log).unwrap());
    PipelineTaskRunner::new(config, gateway, github, repo.dir.path(), audit)
}

#[tokio::test]
async fn successful_task_pushes_branch_creates_pr_and_approves_it() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", approve()),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github.clone());

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);

    let prs = github.prs.lock().unwrap();
    assert_eq!(prs.len(), 1);
    assert_eq!(prs[0].1, "swarm/task");
    assert_eq!(prs[0].2, "main");
    assert_eq!(
        github.reviews.lock().unwrap().as_slice(),
        &[(7, "APPROVE".to_string())]
    );
    assert!(github.merges.lock().unwrap().is_empty());
    assert!(remote_has_branch(&repo, "swarm/task"));
    assert!(!repo.dir.path().join(".swarm/worktrees/task").exists());
}

#[tokio::test]
async fn accepts_markdown_fenced_json() {
    let repo = init_repo();
    let fenced_coder = format!(
        "```json\n{}\n```",
        coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")])
    );
    let fenced_review = format!("```json\n{}\n```", approve());
    let gateway = Arc::new(ScriptedGateway::new(vec![
        ("coder", fenced_coder),
        ("reviewer", fenced_review),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github);

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
}

#[tokio::test]
async fn reviewer_feedback_is_fed_back_to_the_coder() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", request_changes("add an edge-case test")),
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/edge.txt", "edge")]),
        ),
        ("reviewer", approve()),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway.clone(), github);

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);

    let calls = gateway.calls.lock().unwrap();
    let coder_calls: Vec<_> = calls.iter().filter(|call| call.role == "coder").collect();
    assert_eq!(coder_calls.len(), 2);
    assert!(coder_calls[1]
        .messages
        .iter()
        .any(|message| message.content.contains("add an edge-case test")));
}

#[tokio::test]
async fn exhausted_review_rounds_escalate_and_label_the_issue() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", request_changes("still wrong")),
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", request_changes("still wrong")),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github.clone());

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Escalated);
    assert!(github.prs.lock().unwrap().is_empty());
    assert_eq!(
        github.labels.lock().unwrap().as_slice(),
        &[(1, vec!["needs-human".to_string()])]
    );
    let comments = github.comments.lock().unwrap();
    assert_eq!(comments.len(), 1);
    assert!(comments[0].1.contains("still wrong"));
}

#[tokio::test]
async fn scope_violations_fail_the_task_without_writing() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![(
        "coder",
        coder(&[("crates/other/src/lib.rs", "evil")]),
    )]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github.clone());

    let error = runner.run_task(&default_task(), false).await.unwrap_err();
    assert!(format!("{error:#}").contains("path policy"), "{error:#}");
    assert!(!repo.dir.path().join("crates").exists());
    assert!(github.prs.lock().unwrap().is_empty());
}

#[tokio::test]
async fn path_traversal_is_rejected() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![(
        "coder",
        coder(&[("../escape.txt", "pwned")]),
    )]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github);

    assert!(runner.run_task(&default_task(), false).await.is_err());
    assert!(!repo.dir.path().join(".swarm/worktrees/escape.txt").exists());
    assert!(!repo.dir.path().join("escape.txt").exists());
}

#[tokio::test]
async fn forbidden_workflow_edits_are_rejected() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![(
        "coder",
        coder(&[(".github/workflows/ci.yml", "on: push")]),
    )]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github);

    let error = runner.run_task(&task(vec!["."]), false).await.unwrap_err();
    assert!(format!("{error:#}").contains("forbidden"), "{error:#}");
    assert!(!repo.dir.path().join(".github").exists());
}

#[tokio::test]
async fn secrets_in_edits_are_rejected_and_never_audited() {
    let repo = init_repo();
    let secret = concat!("ghp_", "1234567890abcdefghijklmnopqrstuvwxyz");
    let content = format!("let token = \"{secret}\";");
    let gateway = Arc::new(ScriptedGateway::new(vec![(
        "coder",
        coder(&[("src/lib.txt", &content)]),
    )]));
    let github = Arc::new(FakeGitHub::default());
    let config = base_config(repo.dir.path());
    let audit_path = config.swarm.audit_log.clone();
    let runner = runner(config, &repo, gateway, github);

    let error = runner.run_task(&default_task(), false).await.unwrap_err();
    assert!(format!("{error:#}").contains("github_token"), "{error:#}");
    let audit = fs::read_to_string(audit_path).unwrap();
    assert!(!audit.contains(secret));
}

#[tokio::test]
async fn oversized_files_are_rejected() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![(
        "coder",
        coder(&[("src/lib.txt", &"x".repeat(100))]),
    )]));
    let github = Arc::new(FakeGitHub::default());
    let mut config = base_config(repo.dir.path());
    config.swarm.max_file_bytes = 32;
    let runner = runner(config, &repo, gateway, github);

    let error = runner.run_task(&default_task(), false).await.unwrap_err();
    assert!(format!("{error:#}").contains("max_file_bytes"), "{error:#}");
}

#[tokio::test]
async fn too_many_edits_are_rejected() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![(
        "coder",
        coder(&[("src/a.txt", "a"), ("tests/b.txt", "b")]),
    )]));
    let github = Arc::new(FakeGitHub::default());
    let mut config = base_config(repo.dir.path());
    config.swarm.max_edits_per_round = 1;
    let runner = runner(config, &repo, gateway, github);

    let error = runner.run_task(&default_task(), false).await.unwrap_err();
    assert!(
        format!("{error:#}").contains("max_edits_per_round"),
        "{error:#}"
    );
}

#[tokio::test]
async fn changes_without_tests_are_retried_then_escalated() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        ("coder", coder(&[("src/lib.txt", "fixed")])),
        ("coder", coder(&[("src/lib.txt", "fixed")])),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(
        base_config(repo.dir.path()),
        &repo,
        gateway.clone(),
        github.clone(),
    );

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Escalated);
    assert_eq!(
        gateway
            .calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| call.role == "coder")
            .count(),
        2
    );
    assert_eq!(github.labels.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn malformed_coder_json_is_retried_then_escalated() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        ("coder", "I cannot do that".into()),
        ("coder", "{not valid json".into()),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github);

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Escalated);
}

#[tokio::test]
async fn dry_run_does_not_push_or_touch_github() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", approve()),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github.clone());

    let status = runner.run_task(&default_task(), true).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
    assert!(github.prs.lock().unwrap().is_empty());
    assert!(!remote_has_branch(&repo, "swarm/task"));
}

#[tokio::test]
async fn gateway_failure_marks_the_task_failed() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![]));
    let github = Arc::new(FakeGitHub::default());
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github);

    assert!(runner.run_task(&default_task(), false).await.is_err());
    assert!(!repo.dir.path().join(".swarm/worktrees/task").exists());
}

#[tokio::test]
async fn existing_pull_request_is_reused() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", approve()),
    ]));
    let github = Arc::new(FakeGitHub::default());
    *github.existing_pr.lock().unwrap() = Some(PullRequest {
        number: 42,
        html_url: "https://example.test/pull/42".into(),
        state: "open".into(),
    });
    let runner = runner(base_config(repo.dir.path()), &repo, gateway, github.clone());

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
    assert!(github.prs.lock().unwrap().is_empty());
    assert_eq!(
        github.reviews.lock().unwrap().as_slice(),
        &[(42, "APPROVE".to_string())]
    );
}

#[tokio::test]
async fn auto_merge_is_honoured_when_enabled() {
    let repo = init_repo();
    let gateway = Arc::new(ScriptedGateway::new(vec![
        (
            "coder",
            coder(&[("src/lib.txt", "fixed"), ("tests/regression.txt", "test")]),
        ),
        ("reviewer", approve()),
    ]));
    let github = Arc::new(FakeGitHub::default());
    let mut config = base_config(repo.dir.path());
    config.swarm.auto_merge = true;
    let runner = runner(config, &repo, gateway, github.clone());

    let status = runner.run_task(&default_task(), false).await.unwrap();
    assert_eq!(status, TaskStatus::Completed);
    assert_eq!(github.merges.lock().unwrap().as_slice(), &[7]);
}

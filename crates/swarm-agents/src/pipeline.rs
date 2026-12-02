use crate::roles::{AgentRole, CoderOutput, ReviewDecision, ReviewVerdict};
use anyhow::{Context, Result};
use chrono::Utc;
use std::path::Path;
use std::sync::Arc;
use swarm_core::lock_manager::scopes_overlap;
use swarm_core::{
    AuditEvent, AuditLogger, LockManager, SwarmConfig, TaskDag, TaskNode, TaskStatus,
};
use swarm_gateway::{ChatMessage, OmniRouteClient};
use swarm_git::WorktreeManager;
use swarm_github::GitHubClient;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tracing::{error, info, warn};

pub struct SwarmOrchestrator {
    config: Arc<SwarmConfig>,
    locks: Arc<LockManager>,
    gateway: Arc<OmniRouteClient>,
    github: Arc<GitHubClient>,
    audit: Arc<AuditLogger>,
    git: WorktreeManager,
}

impl SwarmOrchestrator {
    pub fn new(
        config: SwarmConfig,
        repo_root: impl AsRef<Path>,
        github: GitHubClient,
    ) -> Result<Self> {
        let locks = LockManager::open(&config.swarm.state_db)?;
        let gateway = OmniRouteClient::from_settings(config.gateway.clone())?;
        let audit = AuditLogger::new(&config.swarm.audit_log);
        let git = WorktreeManager::new(repo_root, &config.swarm.worktree_root);
        Ok(Self {
            config: Arc::new(config),
            locks: Arc::new(locks),
            gateway: Arc::new(gateway),
            github: Arc::new(github),
            audit: Arc::new(audit),
            git,
        })
    }

    pub async fn run_dag(&self, mut dag: TaskDag, dry_run: bool) -> Result<()> {
        dag.validate()?;
        let semaphore = Arc::new(Semaphore::new(self.config.swarm.workers));
        let mut join_set = JoinSet::new();

        loop {
            let ready: Vec<TaskNode> = dag.ready_tasks().into_iter().cloned().collect();
            if ready.is_empty() && join_set.is_empty() {
                break;
            }

            for task in ready {
                let lease = match self.locks.acquire_lease(
                    &task.id,
                    "orchestrator",
                    &task.scope_paths,
                    self.config.swarm.lease_ttl_secs,
                ) {
                    Ok(l) => l,
                    Err(err) => {
                        warn!(task_id = %task.id, %err, "deferring task due to scope lock");
                        continue;
                    }
                };

                dag.set_status(&task.id, TaskStatus::Running);
                let permit = semaphore.clone().acquire_owned().await?;
                let cfg = self.config.clone();
                let locks = self.locks.clone();
                let gw = self.gateway.clone();
                let gh = self.github.clone();
                let audit = self.audit.clone();
                let git = self.git.clone();

                join_set.spawn(async move {
                    let _permit = permit;
                    let res = execute_task(cfg, gw, gh, audit, git, &task, dry_run).await;
                    let _ = locks.release_lease(&lease.lease_id);
                    (task.id, res)
                });
            }

            if let Some(joined) = join_set.join_next().await {
                match joined {
                    Ok((task_id, Ok(status))) => {
                        info!(%task_id, ?status, "task finished");
                        dag.set_status(&task_id, status);
                    }
                    Ok((task_id, Err(err))) => {
                        error!(%task_id, %err, "task failed");
                        dag.set_status(&task_id, TaskStatus::Failed);
                    }
                    Err(join_err) => {
                        error!(%join_err, "worker task panicked");
                    }
                }
            }
        }

        Ok(())
    }
}

async fn execute_task(
    config: Arc<SwarmConfig>,
    gateway: Arc<OmniRouteClient>,
    github: Arc<GitHubClient>,
    audit: Arc<AuditLogger>,
    git: WorktreeManager,
    task: &TaskNode,
    dry_run: bool,
) -> Result<TaskStatus> {
    let (wt_path, branch) = git
        .create_worktree(&task.id, &config.swarm.base_branch)
        .await?;

    let mut feedback = String::new();
    let mut approved = false;

    for round in 1..=config.swarm.max_review_rounds {
        let prompt = format!(
            "Task: {}\nDescription: {}\nAllowed scopes: {:?}\nPrevious review feedback: {}\nReturn strict JSON matching {{\"summary\": string, \"edits\": [{{\"path\": string, \"content\": string}}]}}.",
            task.title, task.description, task.scope_paths, feedback
        );
        let resp = gateway
            .complete_for_role(
                &task.id,
                AgentRole::Coder.as_str(),
                &[
                    ChatMessage {
                        role: "system".into(),
                        content:
                            "You are a root-cause Rust/systems engineer. Output valid JSON only."
                                .into(),
                    },
                    ChatMessage {
                        role: "user".into(),
                        content: prompt,
                    },
                ],
                0.1,
            )
            .await?;

        let coder_out: CoderOutput =
            serde_json::from_str(&resp.content).context("invalid coder JSON output")?;

        for edit in &coder_out.edits {
            let in_scope = task
                .scope_paths
                .iter()
                .any(|s| scopes_overlap(&edit.path, s));
            if !in_scope {
                anyhow::bail!(
                    "scope violation: {} outside {:?}",
                    edit.path,
                    task.scope_paths
                );
            }
            let target = wt_path.join(&edit.path);
            if let Some(parent) = target.parent() {
                tokio::fs::create_dir_all(parent).await?;
            }
            tokio::fs::write(&target, &edit.content).await?;
        }

        git.verify_red_green(&wt_path, &config.swarm.test_command)
            .await?;
        let lint_out = git.run_shell(&wt_path, &config.swarm.lint_command).await?;
        if !lint_out.success {
            feedback = format!("Lint failed:\n{}", lint_out.stderr);
            continue;
        }

        let diff = git
            .diff_against(&wt_path, &config.swarm.base_branch)
            .await?;
        let review_resp = gateway
            .complete_for_role(
                &task.id,
                AgentRole::AdversarialReviewer.as_str(),
                &[
                    ChatMessage {
                        role: "system".into(),
                        content: "You are an independent read-only adversarial code reviewer. Audit for bugs, edge cases, and regressions. Output JSON: {\"decision\": \"APPROVE\"|\"REQUEST_CHANGES\", \"findings\": [string]}.".into(),
                    },
                    ChatMessage {
                        role: "user".into(),
                        content: diff,
                    },
                ],
                0.0,
            )
            .await?;

        let verdict: ReviewVerdict =
            serde_json::from_str(&review_resp.content).context("invalid reviewer JSON")?;
        let _ = audit.record(&AuditEvent {
            timestamp: Utc::now(),
            task_id: task.id.clone(),
            worker_id: branch.clone(),
            role: AgentRole::AdversarialReviewer.as_str().to_string(),
            action: format!("review_round_{round}"),
            status: format!("{:?}", verdict.decision),
            detail: verdict.findings.join("; "),
        });

        if verdict.decision == ReviewDecision::Approve {
            approved = true;
            break;
        }
        feedback = verdict.findings.join("\n");
    }

    if !approved {
        if let Some(issue_num) = task.issue_number {
            if !dry_run {
                let _ = github.add_labels(issue_num, &["needs-human"]).await;
            }
        }
        let _ = git.remove_worktree(&wt_path).await;
        return Ok(TaskStatus::Escalated);
    }

    if !dry_run {
        let rebased = git.rebase_onto(&wt_path, &config.swarm.base_branch).await?;
        if !rebased {
            let _ = git.remove_worktree(&wt_path).await;
            return Ok(TaskStatus::Failed);
        }
        git.commit_and_push(&wt_path, &branch, &format!("swarm: {}", task.title))
            .await?;
        let pr = github
            .create_pull_request(
                &task.title,
                &branch,
                &config.swarm.base_branch,
                &format!("Automated PR for task `{}`.\n\n- Red/Green tests: PASSED\n- Adversarial Review: APPROVED", task.id),
            )
            .await?;
        let _ = github
            .submit_pr_review(pr.number, "APPROVE", "Adversarial reviewer approved.")
            .await;
        if config.swarm.auto_merge {
            let _ = github.merge_pull_request(pr.number).await;
        }
    }

    let _ = git.remove_worktree(&wt_path).await;
    Ok(TaskStatus::Completed)
}

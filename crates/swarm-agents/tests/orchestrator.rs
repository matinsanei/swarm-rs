#![allow(clippy::unwrap_used)]
#![allow(clippy::field_reassign_with_default)]
//! Scheduler tests using a fake task runner (no model, GitHub or git needed).
use async_trait::async_trait;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use swarm_agents::{SwarmOrchestrator, TaskRunner};
use swarm_core::{SwarmConfig, TaskDag, TaskNode, TaskStatus};

#[derive(Default)]
struct FakeRunner {
    delay: Duration,
    inflight: AtomicUsize,
    max_inflight: AtomicUsize,
    statuses: HashMap<String, TaskStatus>,
    errors: HashSet<String>,
    calls: Mutex<Vec<(String, bool)>>,
}

impl FakeRunner {
    fn with_delay(milliseconds: u64) -> Self {
        Self {
            delay: Duration::from_millis(milliseconds),
            ..Self::default()
        }
    }
}

#[async_trait]
impl TaskRunner for FakeRunner {
    async fn run_task(&self, task: &TaskNode, dry_run: bool) -> anyhow::Result<TaskStatus> {
        self.calls.lock().unwrap().push((task.id.clone(), dry_run));
        let current = self.inflight.fetch_add(1, Ordering::SeqCst) + 1;
        self.max_inflight.fetch_max(current, Ordering::SeqCst);
        tokio::time::sleep(self.delay).await;
        self.inflight.fetch_sub(1, Ordering::SeqCst);

        if self.errors.contains(&task.id) {
            anyhow::bail!("synthetic failure for {}", task.id);
        }
        Ok(self
            .statuses
            .get(&task.id)
            .copied()
            .unwrap_or(TaskStatus::Completed))
    }
}

fn config(dir: &Path, workers: usize) -> SwarmConfig {
    let mut config = SwarmConfig::default();
    config.swarm.workers = workers;
    config.swarm.state_db = dir.join("state.db").to_string_lossy().to_string();
    config.swarm.audit_log = dir.join("events.jsonl").to_string_lossy().to_string();
    config.swarm.worktree_root = dir.join("worktrees").to_string_lossy().to_string();
    config.swarm.lease_ttl_secs = 60;
    config
}

fn task(id: &str, scope: &str, deps: &[&str]) -> TaskNode {
    TaskNode::new(
        id,
        None,
        id,
        "",
        vec![scope.to_string()],
        deps.iter().map(|dep| dep.to_string()).collect(),
    )
}

fn dag(tasks: Vec<TaskNode>) -> TaskDag {
    let mut dag = TaskDag::new();
    for task in tasks {
        dag.add_task(task).unwrap();
    }
    dag
}

fn orchestrator(config: SwarmConfig, runner: Arc<FakeRunner>) -> SwarmOrchestrator {
    SwarmOrchestrator::new(config, runner).unwrap()
}

#[tokio::test]
async fn respects_worker_limit_and_runs_independent_tasks() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::with_delay(30));
    let orchestrator = orchestrator(config(dir.path(), 3), runner.clone());

    let tasks = (0..8)
        .map(|index| task(&format!("t{index}"), &format!("src/{index}"), &[]))
        .collect();
    let summary = orchestrator.run_dag(dag(tasks), false).await.unwrap();

    assert_eq!(summary.completed, 8);
    assert_eq!(summary.failed, 0);
    let max = runner.max_inflight.load(Ordering::SeqCst);
    assert!(max <= 3, "worker limit exceeded: {max}");
    assert!(max >= 2, "expected parallelism, saw {max}");
}

#[tokio::test]
async fn failed_dependency_skips_dependents_but_not_independents() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = FakeRunner::default();
    runner.statuses.insert("a".into(), TaskStatus::Failed);
    let runner = Arc::new(runner);
    let orchestrator = orchestrator(config(dir.path(), 2), runner.clone());

    let summary = orchestrator
        .run_dag(
            dag(vec![
                task("a", "src/a", &[]),
                task("b", "src/b", &["a"]),
                task("independent", "src/c", &[]),
            ]),
            false,
        )
        .await
        .unwrap();

    assert_eq!(summary.failed, 1);
    assert_eq!(summary.skipped, 1);
    assert_eq!(summary.completed, 1);
    assert!(!runner.calls.lock().unwrap().iter().any(|(id, _)| id == "b"));
}

#[tokio::test]
async fn runner_errors_mark_the_task_failed() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = FakeRunner::default();
    runner.errors.insert("a".into());
    let runner = Arc::new(runner);
    let orchestrator = orchestrator(config(dir.path(), 1), runner);

    let summary = orchestrator
        .run_dag(dag(vec![task("a", "src/a", &[])]), false)
        .await
        .unwrap();
    assert_eq!(summary.failed, 1);
}

#[tokio::test]
async fn escalated_dependencies_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = FakeRunner::default();
    runner.statuses.insert("a".into(), TaskStatus::Escalated);
    let runner = Arc::new(runner);
    let orchestrator = orchestrator(config(dir.path(), 1), runner);

    let summary = orchestrator
        .run_dag(
            dag(vec![task("a", "src/a", &[]), task("b", "src/b", &["a"])]),
            false,
        )
        .await
        .unwrap();
    assert_eq!(summary.escalated, 1);
    assert_eq!(summary.skipped, 1);
}

#[tokio::test]
async fn non_terminal_runner_status_is_normalized_to_failed() {
    let dir = tempfile::tempdir().unwrap();
    let mut runner = FakeRunner::default();
    runner.statuses.insert("a".into(), TaskStatus::Running);
    let runner = Arc::new(runner);
    let orchestrator = orchestrator(config(dir.path(), 1), runner);

    let summary = orchestrator
        .run_dag(dag(vec![task("a", "src/a", &[])]), false)
        .await
        .unwrap();
    assert_eq!(summary.failed, 1);
}

#[tokio::test]
async fn externally_leased_scope_is_deferred_and_reported_pending() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let orchestrator = orchestrator(config(dir.path(), 1), runner.clone());

    let lease = orchestrator
        .locks()
        .acquire_lease("external", "other-process", &["src/a".to_string()], 60)
        .unwrap();

    let summary = orchestrator
        .run_dag(dag(vec![task("a", "src/a", &[])]), false)
        .await
        .unwrap();
    assert_eq!(summary.pending, 1);
    assert!(runner.calls.lock().unwrap().is_empty());

    orchestrator.locks().release_lease(&lease.lease_id).unwrap();
}

#[tokio::test]
async fn cyclic_dags_are_rejected_before_any_work() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let orchestrator = orchestrator(config(dir.path(), 1), runner.clone());

    let result = orchestrator
        .run_dag(
            dag(vec![task("a", "src/a", &["b"]), task("b", "src/b", &["a"])]),
            false,
        )
        .await;
    assert!(result.is_err());
    assert!(runner.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn empty_dag_returns_an_empty_summary() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let orchestrator = orchestrator(config(dir.path(), 1), runner);

    let summary = orchestrator.run_dag(TaskDag::new(), false).await.unwrap();
    assert_eq!(summary.completed, 0);
    assert_eq!(summary.tasks.len(), 0);
}

#[tokio::test]
async fn dry_run_flag_is_forwarded_to_every_task() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let orchestrator = orchestrator(config(dir.path(), 2), runner.clone());

    let summary = orchestrator
        .run_dag(
            dag(vec![task("a", "src/a", &[]), task("b", "src/b", &[])]),
            true,
        )
        .await
        .unwrap();
    assert!(summary.dry_run);
    assert!(runner
        .calls
        .lock()
        .unwrap()
        .iter()
        .all(|(_, dry_run)| *dry_run));
}

#[tokio::test]
async fn invalid_task_scope_fails_the_task_instead_of_spinning() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::default());
    let orchestrator = orchestrator(config(dir.path(), 1), runner.clone());

    let summary = orchestrator
        .run_dag(dag(vec![task("a", "../escape", &[])]), false)
        .await
        .unwrap();
    assert_eq!(summary.failed, 1);
    assert!(runner.calls.lock().unwrap().is_empty());
}

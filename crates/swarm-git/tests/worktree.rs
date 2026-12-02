#![allow(clippy::unwrap_used)]
//! Real-git integration tests for worktrees, pushing and Red/Green proof.
use std::fs;
use std::path::Path;
use std::process::Command as StdCommand;
use std::time::Duration;
use swarm_git::{GitError, WorktreeManager};

struct Repo {
    dir: tempfile::TempDir,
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

fn git_text(dir: &Path, args: &[&str]) -> String {
    String::from_utf8_lossy(&run_git(dir, args).stdout)
        .trim()
        .to_string()
}

fn init_repo() -> Repo {
    let dir = tempfile::tempdir().unwrap();
    run_git(dir.path(), &["init", "-q", "-b", "main"]);
    run_git(dir.path(), &["config", "user.email", "swarm@example.com"]);
    run_git(dir.path(), &["config", "user.name", "Swarm Test"]);
    fs::create_dir_all(dir.path().join("src")).unwrap();
    fs::write(dir.path().join("src/lib.txt"), "bug").unwrap();
    fs::write(dir.path().join("README.md"), "# test repo").unwrap();
    run_git(dir.path(), &["add", "-A"]);
    run_git(dir.path(), &["commit", "-q", "-m", "initial"]);
    Repo { dir }
}

fn manager(repo: &Repo) -> WorktreeManager {
    WorktreeManager::new(repo.dir.path(), repo.dir.path().join(".swarm/worktrees"))
        .with_limits(Duration::from_secs(15), 1024 * 1024)
}

fn add_test_file(wt: &Path) {
    fs::create_dir_all(wt.join("tests")).unwrap();
    fs::write(wt.join("tests/fix.txt"), "regression test").unwrap();
}

#[tokio::test]
async fn creates_and_removes_isolated_worktree() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, branch) = manager.create_worktree("issue-1", "main").await.unwrap();
    assert_eq!(branch, "swarm/issue-1");
    assert!(path.join("src/lib.txt").exists());
    assert!(path.join("README.md").exists());
    assert_eq!(
        git_text(&path, &["branch", "--show-current"]),
        "swarm/issue-1"
    );

    manager.remove_worktree(&path).await.unwrap();
    assert!(!path.exists());
}

#[tokio::test]
async fn rejects_invalid_task_ids_and_base_branches() {
    let repo = init_repo();
    let manager = manager(&repo);
    for task_id in ["../evil", "..", "a/b", "a b", "-x", ""] {
        assert!(
            matches!(
                manager.create_worktree(task_id, "main").await,
                Err(GitError::InvalidTaskId(_))
            ),
            "{task_id}"
        );
    }
    assert!(matches!(
        manager.create_worktree("ok", "-bad").await,
        Err(GitError::InvalidArgument(_))
    ));
}

#[tokio::test]
async fn refuses_to_remove_paths_outside_the_managed_root() {
    let repo = init_repo();
    let manager = manager(&repo);
    let outside = tempfile::tempdir().unwrap();
    assert!(matches!(
        manager.remove_worktree(outside.path()).await,
        Err(GitError::InvalidArgument(_))
    ));
    assert!(outside.path().exists());
}

#[tokio::test]
async fn commits_and_pushes_to_a_remote() {
    let repo = init_repo();
    let remote = tempfile::tempdir().unwrap();
    run_git(remote.path(), &["init", "--bare", "-q"]);
    run_git(
        repo.dir.path(),
        &["remote", "add", "origin", remote.path().to_str().unwrap()],
    );

    let manager = manager(&repo);
    let (path, branch) = manager.create_worktree("issue-2", "main").await.unwrap();
    fs::write(path.join("src/lib.txt"), "fixed").unwrap();
    add_test_file(&path);
    manager
        .commit_and_push(&path, &branch, "swarm: fix bug")
        .await
        .unwrap();

    let remote_head = git_text(remote.path(), &["rev-parse", "swarm/issue-2"]);
    assert_eq!(remote_head.len(), 40);
    let subject = git_text(&path, &["log", "-1", "--pretty=%s"]);
    assert_eq!(subject, "swarm: fix bug");
}

#[tokio::test]
async fn empty_change_set_is_a_noop() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, branch) = manager.create_worktree("issue-3", "main").await.unwrap();
    // No origin remote exists; a no-op must not attempt to push.
    manager
        .commit_and_push(&path, &branch, "swarm: nothing")
        .await
        .unwrap();
}

#[tokio::test]
async fn red_green_success_requires_a_failing_test_on_base() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();

    fs::write(path.join("src/lib.txt"), "fixed").unwrap();
    add_test_file(&path);

    manager
        .verify_red_green(
            &path,
            "main",
            "grep -q fixed src/lib.txt",
            &["tests".to_string()],
            true,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn red_green_rejects_changes_without_tests() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    fs::write(path.join("src/lib.txt"), "fixed").unwrap();

    let error = manager
        .verify_red_green(
            &path,
            "main",
            "grep -q fixed src/lib.txt",
            &["tests".to_string()],
            true,
        )
        .await
        .unwrap_err();
    assert!(matches!(error, GitError::NoTestsChanged));
}

#[tokio::test]
async fn red_green_rejects_tests_that_also_pass_on_base() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    fs::write(path.join("src/lib.txt"), "fixed").unwrap();
    add_test_file(&path);

    let error = manager
        .verify_red_green(&path, "main", "true", &["tests".to_string()], true)
        .await
        .unwrap_err();
    match error {
        GitError::RedGreenFailed(message) => {
            assert!(
                message.contains("also pass on the base branch"),
                "{message}"
            );
        }
        other => panic!("unexpected error: {other}"),
    }
    // The temporary red checkout must be cleaned up.
    assert!(!path.with_file_name(".red-task").exists());
}

#[tokio::test]
async fn red_green_rejects_failing_green_phase() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    add_test_file(&path);

    let error = manager
        .verify_red_green(&path, "main", "false", &["tests".to_string()], true)
        .await
        .unwrap_err();
    match error {
        GitError::RedGreenFailed(message) => {
            assert!(message.contains("feature branch"), "{message}");
        }
        other => panic!("unexpected error: {other}"),
    }
}

#[tokio::test]
async fn red_green_can_skip_test_requirement() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    fs::write(path.join("src/lib.txt"), "fixed").unwrap();

    manager
        .verify_red_green(
            &path,
            "main",
            "grep -q fixed src/lib.txt",
            &["tests".to_string()],
            false,
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn changed_files_include_new_files_after_staging() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    fs::write(path.join("src/lib.txt"), "fixed").unwrap();
    fs::write(path.join("src/new.txt"), "new").unwrap();
    manager.stage_all(&path).await.unwrap();

    let changed = manager.changed_files(&path, "main").await.unwrap();
    assert!(changed
        .iter()
        .any(|file| file.path == "src/lib.txt" && file.status == 'M'));
    assert!(changed
        .iter()
        .any(|file| file.path == "src/new.txt" && file.status == 'A'));
}

#[tokio::test]
async fn rebase_succeeds_when_up_to_date_and_aborts_conflicts() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    assert!(manager.rebase_onto(&path, "main").await.unwrap());

    fs::write(path.join("src/lib.txt"), "feature").unwrap();
    run_git(&path, &["add", "-A"]);
    run_git(&path, &["commit", "-q", "-m", "feature change"]);

    fs::write(repo.dir.path().join("src/lib.txt"), "main change").unwrap();
    run_git(repo.dir.path(), &["add", "-A"]);
    run_git(repo.dir.path(), &["commit", "-q", "-m", "main change"]);

    assert!(!manager.rebase_onto(&path, "main").await.unwrap());
    assert_eq!(git_text(&path, &["status", "--porcelain"]), "");
    assert_eq!(git_text(&path, &["branch", "--show-current"]), "swarm/task");
}

#[tokio::test]
async fn shell_commands_scrub_secrets() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();

    std::env::set_var("SWARM_TEST_SECRET_TOKEN", "leaked-value");
    std::env::set_var("SSH_AUTH_SOCK", "/tmp/fake-agent.sock");
    let output = manager
        .run_shell(
            &path,
            "printf '%s|%s|%s|%s' \"$SWARM_TEST_SECRET_TOKEN\" \"$SSH_AUTH_SOCK\" \"$GIT_CONFIG_GLOBAL\" \"$GIT_TERMINAL_PROMPT\"",
        )
        .await
        .unwrap();
    std::env::remove_var("SWARM_TEST_SECRET_TOKEN");
    std::env::remove_var("SSH_AUTH_SOCK");

    assert!(output.success);
    assert_eq!(output.stdout, "||/dev/null|0");
}

#[tokio::test]
async fn shell_commands_have_timeouts_and_output_caps() {
    let repo = init_repo();
    let root = repo.dir.path().join(".swarm/worktrees");
    let quick =
        WorktreeManager::new(repo.dir.path(), &root).with_limits(Duration::from_millis(200), 1024);
    let (path, _) = quick.create_worktree("task", "main").await.unwrap();

    let timeout = quick.run_shell(&path, "sleep 5").await.unwrap_err();
    assert!(matches!(timeout, GitError::Timeout { .. }));

    let capped =
        WorktreeManager::new(repo.dir.path(), &root).with_limits(Duration::from_secs(5), 10);
    let output = capped
        .run_shell(&path, "printf 'abcdefghijklmnopqrstuvwxyz'")
        .await
        .unwrap();
    assert!(output.truncated);
    assert_eq!(output.stdout, "abcdefghij");
}

#[tokio::test]
async fn shell_commands_refuse_to_run_outside_the_workspace() {
    let repo = init_repo();
    let manager = manager(&repo);
    let (path, _) = manager.create_worktree("task", "main").await.unwrap();
    let outside = tempfile::tempdir().unwrap();

    let error = manager.run_shell(outside.path(), "true").await.unwrap_err();
    assert!(matches!(error, GitError::InvalidArgument(_)));
    // A legitimate worktree is allowed.
    assert!(manager.run_shell(&path, "true").await.unwrap().success);
}

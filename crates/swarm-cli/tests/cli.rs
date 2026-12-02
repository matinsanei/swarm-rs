#![allow(clippy::unwrap_used)]
#![allow(clippy::field_reassign_with_default)]
//! CLI integration tests (run the real `swarm` binary in temp directories).
use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};
use swarm_core::LockManager;

const MINIMAL_CONFIG: &str = "[swarm]\n\
state_db = \"state.db\"\n\
audit_log = \"events.jsonl\"\n\
worktree_root = \"worktrees\"\n";

fn bin() -> Command {
    Command::cargo_bin("swarm").unwrap()
}

fn write_config(dir: &Path) -> PathBuf {
    let path = dir.join("swarm.toml");
    fs::write(&path, MINIMAL_CONFIG).unwrap();
    path
}

#[test]
fn help_and_version_work() {
    bin().arg("--help").assert().success().stdout(
        predicate::str::contains("multi-agent GitHub engineering swarm")
            .and(predicate::str::contains("doctor")),
    );
    bin()
        .arg("--version")
        .assert()
        .success()
        .stdout(predicate::str::contains(env!("CARGO_PKG_VERSION")));
}

#[test]
fn init_creates_state_directories_and_embedded_config() {
    let dir = tempfile::tempdir().unwrap();
    bin()
        .current_dir(dir.path())
        .arg("init")
        .assert()
        .success()
        .stdout(predicate::str::contains("Initialized"));
    assert!(dir.path().join(".swarm/logs").is_dir());
    assert!(dir.path().join(".swarm/worktrees").is_dir());
    let config = fs::read_to_string(dir.path().join("swarm.toml")).unwrap();
    assert!(config.contains("[swarm]"));
    assert!(config.contains("workers"));
}

#[test]
fn init_preserves_existing_config_unless_forced() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("swarm.toml"), "sentinel\n").unwrap();
    bin()
        .current_dir(dir.path())
        .arg("init")
        .assert()
        .success()
        .stdout(predicate::str::contains("already exists"));
    assert_eq!(
        fs::read_to_string(dir.path().join("swarm.toml")).unwrap(),
        "sentinel\n"
    );

    bin()
        .current_dir(dir.path())
        .args(["init", "--force"])
        .assert()
        .success();
    let config = fs::read_to_string(dir.path().join("swarm.toml")).unwrap();
    assert!(config.contains("[swarm]"));
}

#[test]
fn status_json_is_empty_without_leases() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    bin()
        .current_dir(dir.path())
        .args(["status", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("[]"));
}

#[test]
fn status_lists_active_leases_and_supports_custom_config_path() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("custom.toml"),
        "[swarm]\nstate_db = \"custom.db\"\naudit_log = \"custom.jsonl\"\nworktree_root = \"wt\"\n",
    )
    .unwrap();
    let locks = LockManager::open(dir.path().join("custom.db")).unwrap();
    let lease = locks
        .acquire_lease("issue-9", "worker-9", &["src".to_string()], 60)
        .unwrap();

    bin()
        .current_dir(dir.path())
        .args(["--config", "custom.toml", "status", "--json"])
        .assert()
        .success()
        .stdout(predicate::str::contains("issue-9"));

    locks.release_lease(&lease.lease_id).unwrap();
}

#[test]
fn unlock_protects_live_leases_and_force_releases_them() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    let locks = LockManager::open(dir.path().join("state.db")).unwrap();
    locks
        .acquire_lease("issue-1", "worker", &["src".to_string()], 60)
        .unwrap();

    bin()
        .current_dir(dir.path())
        .arg("unlock")
        .assert()
        .success()
        .stdout(predicate::str::contains("Reaped 0 expired"));
    assert_eq!(locks.active_count().unwrap(), 1);

    bin()
        .current_dir(dir.path())
        .args(["unlock", "--all"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("--force"));
    assert_eq!(locks.active_count().unwrap(), 1);

    bin()
        .current_dir(dir.path())
        .args(["unlock", "--all", "--force"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Released 1 lease"));
    assert_eq!(locks.active_count().unwrap(), 0);
}

#[test]
fn logs_tail_prints_only_the_requested_lines() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    fs::write(
        dir.path().join("events.jsonl"),
        "{\"line\":1}\n{\"line\":2}\n{\"line\":3}\n",
    )
    .unwrap();

    bin()
        .current_dir(dir.path())
        .args(["logs", "--tail", "2"])
        .assert()
        .success()
        .stdout(
            predicate::str::contains("\"line\":2")
                .and(predicate::str::contains("\"line\":3"))
                .and(predicate::str::contains("\"line\":1").not()),
        );
}

#[test]
fn logs_without_a_log_file_are_graceful() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    bin()
        .current_dir(dir.path())
        .arg("logs")
        .assert()
        .success()
        .stdout(predicate::str::contains("No audit log events"));
}

#[test]
fn doctor_reports_configuration_and_warnings() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    let output = bin()
        .current_dir(dir.path())
        .args(["doctor", "--json"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(json["config"], "ok");
    assert_eq!(json["state_database_ok"], true);
    assert_eq!(json["worktree_root_writable"], true);
    assert!(json["warnings"].is_array());
    assert!(dir.path().join("state.db").exists());
    assert!(dir.path().join("worktrees").is_dir());
}

#[test]
fn doctor_fails_on_blocking_problems() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("blocked"), "not a directory").unwrap();
    fs::write(
        dir.path().join("swarm.toml"),
        "[swarm]\nstate_db = \"blocked/state.db\"\naudit_log = \"events.jsonl\"\nworktree_root = \"blocked/wt\"\n",
    )
    .unwrap();
    bin()
        .current_dir(dir.path())
        .arg("doctor")
        .assert()
        .failure()
        .stderr(predicate::str::contains("blocking"));
}

#[test]
fn missing_config_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    bin()
        .current_dir(dir.path())
        .arg("status")
        .assert()
        .failure()
        .stderr(predicate::str::contains("swarm.toml"));
}

#[test]
fn invalid_repo_is_rejected_before_network_access() {
    let dir = tempfile::tempdir().unwrap();
    write_config(dir.path());
    bin()
        .current_dir(dir.path())
        .args(["plan", "--repo", "not-a-repo"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("not a GitHub repository"));
}

#[test]
fn zero_workers_are_rejected_before_network_access() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        dir.path().join("swarm.toml"),
        "[swarm]\nstate_db = \"state.db\"\naudit_log = \"events.jsonl\"\nworktree_root = \"wt\"\n",
    )
    .unwrap();
    bin()
        .current_dir(dir.path())
        .args(["run", "--repo", "acme/widgets", "--workers", "0"])
        .assert()
        .failure()
        .stderr(predicate::str::contains("workers"));
}

//! `swarm` command-line interface.
use anyhow::{bail, Context, Result};
use clap::{Parser, Subcommand};
use serde::Serialize;
use std::collections::VecDeque;
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use swarm_agents::{RunSummary, SwarmOrchestrator, TaskPlanner};
use swarm_core::{LockManager, SwarmConfig, TaskNode};
use swarm_github::{GitHubApi, GitHubClient, Issue};
use url::Url;

/// Embedded default configuration so `swarm init` works from any directory.
const EXAMPLE_CONFIG: &str = include_str!("../../../swarm.example.toml");

#[derive(Parser)]
#[command(
    name = "swarm",
    version,
    about = "Deterministic, security-hardened multi-agent GitHub engineering swarm",
    propagate_version = true
)]
struct Cli {
    /// Path to swarm.toml
    #[arg(long, global = true, default_value = "swarm.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize swarm.toml and .swarm state directories
    Init {
        /// Overwrite an existing config file
        #[arg(long)]
        force: bool,
    },
    /// Show the task DAG that would be executed (no changes are made)
    Plan {
        /// Repository in owner/repo form (defaults to the origin remote)
        #[arg(long)]
        repo: Option<String>,
        /// Restrict the plan to specific issues (repeatable)
        #[arg(long = "issue")]
        issues: Vec<u64>,
        /// Emit JSON instead of a table
        #[arg(long)]
        json: bool,
    },
    /// Run the swarm against a GitHub repository
    Run {
        /// Repository in owner/repo form (defaults to the origin remote)
        #[arg(long)]
        repo: Option<String>,
        /// Override the configured worker count
        #[arg(long)]
        workers: Option<usize>,
        /// Restrict the run to specific issues (repeatable)
        #[arg(long = "issue")]
        issues: Vec<u64>,
        /// Execute coder/reviewer rounds but never push or open PRs
        #[arg(long)]
        dry_run: bool,
        /// Emit the run summary as JSON
        #[arg(long)]
        json: bool,
    },
    /// Show active scope leases
    Status {
        #[arg(long)]
        json: bool,
    },
    /// Release expired leases
    Unlock {
        /// Release every lease, including live ones (requires --force)
        #[arg(long)]
        all: bool,
        /// Confirm releasing live leases
        #[arg(long)]
        force: bool,
    },
    /// Tail structured JSONL audit events
    Logs {
        #[arg(long, default_value_t = 30)]
        tail: usize,
    },
    /// Check configuration, credentials and local tooling
    Doctor {
        #[arg(long)]
        json: bool,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .with_target(false)
        .init();

    let cli = Cli::parse();
    match cli.command {
        Commands::Init { force } => init(&cli.config, force),
        Commands::Plan { repo, issues, json } => {
            plan(&cli.config, repo.as_deref(), &issues, json).await
        }
        Commands::Run {
            repo,
            workers,
            issues,
            dry_run,
            json,
        } => {
            run(
                &cli.config,
                repo.as_deref(),
                workers,
                &issues,
                dry_run,
                json,
            )
            .await
        }
        Commands::Status { json } => status(&cli.config, json),
        Commands::Unlock { all, force } => unlock(&cli.config, all, force),
        Commands::Logs { tail } => logs(&cli.config, tail),
        Commands::Doctor { json } => doctor(&cli.config, json),
    }
}

fn init(config_path: &Path, force: bool) -> Result<()> {
    std::fs::create_dir_all(".swarm/logs")?;
    std::fs::create_dir_all(".swarm/worktrees")?;

    if config_path.exists() && !force {
        println!(
            "{} already exists; leaving it unchanged (use --force to overwrite)",
            config_path.display()
        );
    } else {
        std::fs::write(config_path, EXAMPLE_CONFIG)
            .with_context(|| format!("write {}", config_path.display()))?;
        println!("Wrote {}", config_path.display());
    }
    println!("Initialized .swarm/logs and .swarm/worktrees");
    println!("Next: export GITHUB_TOKEN and LLM_GATEWAY_API_KEY, then run `swarm doctor`");
    Ok(())
}

async fn plan(
    config_path: &Path,
    repo: Option<&str>,
    requested_issues: &[u64],
    json: bool,
) -> Result<()> {
    let config = SwarmConfig::load_from_path(config_path)?;
    let (owner, name) = resolve_repo(repo)?;
    let client = GitHubClient::from_env(owner, name)?;
    let issues = load_issues(&client, requested_issues).await?;
    let planner = TaskPlanner::from_settings(&config.swarm);
    let dag = planner.plan(&issues)?;

    if json {
        let tasks: Vec<&TaskNode> = dag.all();
        println!("{}", serde_json::to_string_pretty(&tasks)?);
    } else {
        println!("Planned {} task(s) in dependency order:", dag.len());
        for id in dag.topological_order()? {
            if let Some(task) = dag.get(&id) {
                let dependency_note = if task.depends_on.is_empty() {
                    String::new()
                } else {
                    format!(" (depends on {:?})", task.depends_on)
                };
                println!(
                    "  {} #{} {:?} -> {}{}",
                    task.id,
                    task.issue_number.unwrap_or(0),
                    task.scope_paths,
                    task.title,
                    dependency_note
                );
            }
        }
    }
    Ok(())
}

async fn run(
    config_path: &Path,
    repo: Option<&str>,
    workers: Option<usize>,
    requested_issues: &[u64],
    dry_run: bool,
    json: bool,
) -> Result<()> {
    let mut config = SwarmConfig::load_from_path(config_path)?;
    if let Some(workers) = workers {
        config.swarm.workers = workers;
        config.validate()?;
    }

    let (owner, name) = resolve_repo(repo)?;
    let client = GitHubClient::from_env(owner, name)?;
    let issues = load_issues(&client, requested_issues).await?;
    if issues.is_empty() {
        println!("No matching issues found; nothing to do.");
        return Ok(());
    }

    let planner = TaskPlanner::from_settings(&config.swarm);
    let dag = planner.plan(&issues)?;
    println!(
        "Starting swarm: {} task(s), {} worker(s), dry_run={}",
        dag.len(),
        config.swarm.workers,
        dry_run
    );

    let github: Arc<dyn GitHubApi> = Arc::new(client);
    let orchestrator = SwarmOrchestrator::from_config(config, ".", github)?;
    let summary = orchestrator.run_dag(dag, dry_run).await?;
    report_summary(&summary, json)?;

    if summary.failed > 0 || summary.escalated > 0 || summary.pending > 0 {
        bail!(
            "swarm finished with failures (failed={}, escalated={}, pending={})",
            summary.failed,
            summary.escalated,
            summary.pending
        );
    }
    Ok(())
}

fn report_summary(summary: &RunSummary, json: bool) -> Result<()> {
    if json {
        println!("{}", serde_json::to_string_pretty(summary)?);
    } else {
        println!(
            "Completed: {} | Failed: {} | Escalated: {} | Skipped: {} | Pending: {}",
            summary.completed, summary.failed, summary.escalated, summary.skipped, summary.pending
        );
    }
    Ok(())
}

fn status(config_path: &Path, json: bool) -> Result<()> {
    let config = SwarmConfig::load_from_path(config_path)?;
    let locks = LockManager::open(&config.swarm.state_db)?;
    let leases = locks.list_active()?;
    if json {
        println!("{}", serde_json::to_string_pretty(&leases)?);
    } else if leases.is_empty() {
        println!("No active scope leases.");
    } else {
        for lease in leases {
            println!(
                "{} | task={} | worker={} | scopes={:?} | created={} | expires={}",
                lease.lease_id,
                lease.task_id,
                lease.worker_id,
                lease.scope_paths,
                lease.created_at,
                lease.expires_at
            );
        }
    }
    Ok(())
}

fn unlock(config_path: &Path, all: bool, force: bool) -> Result<()> {
    if all && !force {
        bail!("--all releases live leases; re-run with --all --force to confirm");
    }
    let config = SwarmConfig::load_from_path(config_path)?;
    let locks = LockManager::open(&config.swarm.state_db)?;
    let reaped = locks.reap_expired()?;
    println!("Reaped {reaped} expired lease(s).");
    if all {
        let released = locks.release_all()?;
        println!("Released {released} lease(s) (including live leases).");
    }
    Ok(())
}

fn logs(config_path: &Path, tail: usize) -> Result<()> {
    let config = SwarmConfig::load_from_path(config_path)?;
    let path = PathBuf::from(&config.swarm.audit_log);
    let lines =
        tail_lines(&path, tail).with_context(|| format!("read audit log {}", path.display()))?;
    if lines.is_empty() {
        println!("No audit log events.");
    } else {
        for line in lines {
            println!("{line}");
        }
    }
    Ok(())
}

#[derive(Debug, Serialize)]
struct DoctorReport {
    config: String,
    git_version: Option<String>,
    inside_git_repository: bool,
    github_token_set: bool,
    gateway_api_key_set: bool,
    state_database_ok: bool,
    worktree_root_writable: bool,
    remote: Option<String>,
    warnings: Vec<String>,
}

fn doctor(config_path: &Path, json: bool) -> Result<()> {
    let config = SwarmConfig::load_from_path(config_path)?;
    let mut warnings = Vec::new();

    let git_version = Command::new("git")
        .arg("--version")
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_string());
    if git_version.is_none() {
        warnings.push("git is not installed or not on PATH".to_string());
    }

    let inside_git_repository = Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false);
    if !inside_git_repository {
        warnings.push("current directory is not a git repository".to_string());
    }

    let remote = Command::new("git")
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| sanitize_remote(String::from_utf8_lossy(&output.stdout).trim()));
    if remote.is_none() {
        warnings.push("no origin remote; pass --repo explicitly".to_string());
    }

    let github_token_set = env_is_set("GITHUB_TOKEN");
    if !github_token_set {
        warnings.push("GITHUB_TOKEN is not set; GitHub commands will fail".to_string());
    }
    let gateway_api_key_set = env_is_set(&config.gateway.api_key_env);
    if !gateway_api_key_set {
        warnings.push(format!(
            "{} is not set; the LLM gateway will fail",
            config.gateway.api_key_env
        ));
    }

    let state_database_ok = LockManager::open(&config.swarm.state_db)
        .and_then(|locks| locks.active_count().map(|_| ()))
        .is_ok();
    if !state_database_ok {
        warnings.push(format!(
            "state database {} is not usable",
            config.swarm.state_db
        ));
    }

    let worktree_root = Path::new(&config.swarm.worktree_root);
    let worktree_root_writable = std::fs::create_dir_all(worktree_root)
        .and_then(|_| {
            let probe = worktree_root.join(".swarm-doctor-probe");
            std::fs::write(&probe, b"probe")?;
            std::fs::remove_file(&probe)
        })
        .is_ok();
    if !worktree_root_writable {
        warnings.push(format!(
            "worktree root {} is not writable",
            worktree_root.display()
        ));
    }

    let report = DoctorReport {
        config: "ok".to_string(),
        git_version,
        inside_git_repository,
        github_token_set,
        gateway_api_key_set,
        state_database_ok,
        worktree_root_writable,
        remote,
        warnings,
    };

    if json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!("config: {}", report.config);
        println!(
            "git: {}",
            report.git_version.as_deref().unwrap_or("not found")
        );
        println!("inside git repository: {}", report.inside_git_repository);
        println!(
            "origin remote: {}",
            report.remote.as_deref().unwrap_or("not configured")
        );
        println!("GITHUB_TOKEN set: {}", report.github_token_set);
        println!(
            "{} set: {}",
            config.gateway.api_key_env, report.gateway_api_key_set
        );
        println!("state database usable: {}", report.state_database_ok);
        println!("worktree root writable: {}", report.worktree_root_writable);
        for warning in &report.warnings {
            println!("warning: {warning}");
        }
    }

    if !report.state_database_ok || !report.worktree_root_writable {
        bail!("doctor found blocking problems");
    }
    Ok(())
}

fn env_is_set(name: &str) -> bool {
    std::env::var(name)
        .map(|value| !value.trim().is_empty())
        .unwrap_or(false)
}

async fn load_issues(client: &GitHubClient, requested: &[u64]) -> Result<Vec<Issue>> {
    if requested.is_empty() {
        return Ok(client.list_open_issues().await?);
    }
    let mut issues = Vec::new();
    for number in requested {
        let issue = client
            .get_issue(*number)
            .await
            .with_context(|| format!("fetch issue #{number}"))?;
        if !issues
            .iter()
            .any(|existing: &Issue| existing.number == issue.number)
        {
            issues.push(issue);
        }
    }
    Ok(issues)
}

fn resolve_repo(explicit: Option<&str>) -> Result<(String, String)> {
    let raw = match explicit {
        Some(repo) => repo.to_string(),
        None => {
            let output = Command::new("git")
                .args(["remote", "get-url", "origin"])
                .output()
                .context("read origin remote")?;
            if !output.status.success() {
                bail!("--repo was not provided and no origin remote is configured");
            }
            String::from_utf8_lossy(&output.stdout).trim().to_string()
        }
    };
    parse_github_repo(&raw).ok_or_else(|| {
        anyhow::anyhow!(
            "'{}' is not a GitHub repository (expected owner/repo or a GitHub remote URL)",
            sanitize_remote(&raw)
        )
    })
}

/// Strip credentials embedded in a remote URL before displaying or logging it.
fn sanitize_remote(remote: &str) -> String {
    if let Ok(mut url) = Url::parse(remote) {
        if !url.username().is_empty() || url.password().is_some() {
            let _ = url.set_username("");
            let _ = url.set_password(None);
            return url.to_string();
        }
    }
    remote.to_string()
}

fn parse_github_repo(input: &str) -> Option<(String, String)> {
    let trimmed = input.trim();
    let path = if let Some(rest) = trimmed.strip_prefix("git@github.com:") {
        rest.to_string()
    } else if let Some(rest) = trimmed.strip_prefix("github.com/") {
        rest.to_string()
    } else if !trimmed.contains("://") && !trimmed.contains('@') {
        // Bare `owner/repo` form.
        trimmed.to_string()
    } else {
        let url = Url::parse(trimmed).ok()?;
        if !matches!(url.host_str(), Some("github.com")) {
            return None;
        }
        if !matches!(url.scheme(), "https" | "ssh" | "git") {
            return None;
        }
        url.path().trim_start_matches('/').to_string()
    };

    let path = path.trim_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let mut parts = path.split('/');
    let owner = parts.next()?;
    let repo = parts.next()?;
    if parts.next().is_some() {
        return None;
    }
    if !valid_slug(owner) || !valid_slug(repo) {
        return None;
    }
    Some((owner.to_string(), repo.to_string()))
}

fn valid_slug(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 100
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
}

fn tail_lines(path: &Path, count: usize) -> std::io::Result<Vec<String>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    if count == 0 {
        return Ok(Vec::new());
    }
    let mut ring: VecDeque<String> = VecDeque::with_capacity(count);
    for line in BufReader::new(file).lines() {
        ring.push_back(line?);
        if ring.len() > count {
            ring.pop_front();
        }
    }
    Ok(ring.into())
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn parses_github_remote_forms() {
        assert_eq!(
            parse_github_repo("https://github.com/acme/widgets.git"),
            Some(("acme".into(), "widgets".into()))
        );
        assert_eq!(
            parse_github_repo("https://github.com/acme/widgets"),
            Some(("acme".into(), "widgets".into()))
        );
        assert_eq!(
            parse_github_repo("git@github.com:acme/widgets.git"),
            Some(("acme".into(), "widgets".into()))
        );
        assert_eq!(
            parse_github_repo("ssh://git@github.com/acme/widgets.git"),
            Some(("acme".into(), "widgets".into()))
        );
        assert_eq!(
            parse_github_repo("github.com/acme/widgets"),
            Some(("acme".into(), "widgets".into()))
        );
        assert_eq!(
            parse_github_repo("  https://github.com/acme/widgets/  "),
            Some(("acme".into(), "widgets".into()))
        );
    }

    #[test]
    fn parses_bare_owner_repo() {
        assert_eq!(
            parse_github_repo("acme/widgets"),
            Some(("acme".into(), "widgets".into()))
        );
    }

    #[test]
    fn rejects_non_github_or_malformed_repos() {
        for input in [
            "",
            "acme",
            "acme/",
            "/widgets",
            "acme/widgets/extra",
            "https://gitlab.com/acme/widgets",
            "ftp://github.com/acme/widgets",
            "git@gitlab.com:acme/widgets.git",
            "https://github.com/acme/..",
            "https://github.com/acme/wid gets",
        ] {
            assert!(parse_github_repo(input).is_none(), "{input}");
        }
    }

    #[test]
    fn sanitizes_credentials_in_remote_urls() {
        assert_eq!(
            sanitize_remote("https://x-access-token:supersecret@github.com/acme/widgets.git"),
            "https://github.com/acme/widgets.git"
        );
        assert_eq!(
            sanitize_remote("git@github.com:acme/widgets.git"),
            "git@github.com:acme/widgets.git"
        );
        assert_eq!(
            sanitize_remote("https://github.com/acme/widgets.git"),
            "https://github.com/acme/widgets.git"
        );
    }

    #[test]
    fn tails_lines_efficiently() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("events.jsonl");
        std::fs::write(&path, "a\nb\nc\nd\n").unwrap();
        assert_eq!(tail_lines(&path, 2).unwrap(), vec!["c", "d"]);
        assert_eq!(tail_lines(&path, 0).unwrap(), Vec::<String>::new());
        assert_eq!(tail_lines(&path, 100).unwrap().len(), 4);
        assert_eq!(
            tail_lines(&dir.path().join("missing"), 5).unwrap(),
            Vec::<String>::new()
        );
    }

    #[test]
    fn slug_validation() {
        for valid in ["acme", "a-b_c.d", "123"] {
            assert!(valid_slug(valid), "{valid}");
        }
        for invalid in ["", ".", "..", "a b", "a/b", "a#b", &"x".repeat(101)] {
            assert!(!valid_slug(invalid), "{invalid}");
        }
    }
}

use anyhow::Result;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use swarm_agents::SwarmOrchestrator;
use swarm_core::{LockManager, SwarmConfig, TaskDag, TaskNode, TaskStatus};
use swarm_github::GitHubClient;
use tracing::info;

#[derive(Parser)]
#[command(
    name = "swarm",
    version,
    about = "CLI-only multi-agent GitHub engineering swarm"
)]
struct Cli {
    #[arg(long, default_value = "swarm.toml")]
    config: PathBuf,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Initialize swarm.toml, AGENTS.md, and .swarm state directories
    Init,
    /// Run parallel swarm workers against a GitHub repository
    Run {
        #[arg(long)]
        repo: String,
        #[arg(long)]
        workers: Option<usize>,
        #[arg(long)]
        issue: Option<u64>,
        #[arg(long, default_value_t = false)]
        dry_run: bool,
    },
    /// Show active scope leases
    Status {
        #[arg(long, default_value_t = false)]
        json: bool,
    },
    /// Release expired leases
    Unlock {
        #[arg(long, default_value_t = true)]
        expired: bool,
    },
    /// Tail structured JSONL audit events
    Logs {
        #[arg(long, default_value_t = 30)]
        tail: usize,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Init => {
            std::fs::create_dir_all(".swarm/logs")?;
            std::fs::create_dir_all(".swarm/worktrees")?;
            if !PathBuf::from("swarm.toml").exists() && PathBuf::from("swarm.example.toml").exists()
            {
                std::fs::copy("swarm.example.toml", "swarm.toml")?;
            }
            println!("Initialized .swarm/ directories and swarm.toml");
        }
        Commands::Run {
            repo,
            workers,
            issue,
            dry_run,
        } => {
            let mut cfg = SwarmConfig::load_from_path(&cli.config)?;
            if let Some(w) = workers {
                cfg.swarm.workers = w;
            }
            let (owner, name) = repo
                .split_once('/')
                .ok_or_else(|| anyhow::anyhow!("--repo must be in owner/repo format"))?;
            let gh = GitHubClient::from_env(owner, name)?;
            let issues = gh.list_open_issues().await?;

            let mut dag = TaskDag::new();
            for item in issues {
                if let Some(target) = issue {
                    if item.number != target {
                        continue;
                    }
                }
                dag.add_task(TaskNode {
                    id: format!("issue-{}", item.number),
                    issue_number: Some(item.number),
                    title: item.title,
                    description: item.body.unwrap_or_default(),
                    scope_paths: vec!["src".into(), "crates".into()],
                    depends_on: Vec::new(),
                    status: TaskStatus::Pending,
                })?;
            }

            info!(
                workers = cfg.swarm.workers,
                dry_run, "starting swarm orchestrator"
            );
            let orch = SwarmOrchestrator::new(cfg, ".", gh)?;
            orch.run_dag(dag, dry_run).await?;
        }
        Commands::Status { json } => {
            let cfg = SwarmConfig::load_from_path(&cli.config)?;
            let lm = LockManager::open(&cfg.swarm.state_db)?;
            let leases = lm.list_active()?;
            if json {
                println!("{}", serde_json::to_string_pretty(&leases)?);
            } else if leases.is_empty() {
                println!("No active scope leases.");
            } else {
                for l in leases {
                    println!(
                        "{} | task={} | worker={} | scopes={:?} | expires={}",
                        l.lease_id, l.task_id, l.worker_id, l.scope_paths, l.expires_at
                    );
                }
            }
        }
        Commands::Unlock { expired } => {
            if expired {
                let cfg = SwarmConfig::load_from_path(&cli.config)?;
                let lm = LockManager::open(&cfg.swarm.state_db)?;
                let reaped = lm.reap_expired()?;
                println!("Reaped {reaped} expired lease(s).");
            }
        }
        Commands::Logs { tail } => {
            let cfg = SwarmConfig::load_from_path(&cli.config)?;
            let raw = std::fs::read_to_string(&cfg.swarm.audit_log).unwrap_or_default();
            let lines: Vec<&str> = raw.lines().collect();
            let start = lines.len().saturating_sub(tail);
            for line in &lines[start..] {
                println!("{line}");
            }
        }
    }

    Ok(())
}

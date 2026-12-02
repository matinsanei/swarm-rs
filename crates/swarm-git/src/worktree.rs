use std::path::{Path, PathBuf};
use thiserror::Error;
use tokio::process::Command;
use tracing::{info, warn};

#[derive(Debug, Error)]
pub enum GitError {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git command failed ({cmd}): {stderr}")]
    CommandFailed { cmd: String, stderr: String },
    #[error("red/green check failed: {0}")]
    RedGreenFailed(String),
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub success: bool,
    pub stdout: String,
    pub stderr: String,
}

#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    worktree_root: PathBuf,
}

impl WorktreeManager {
    pub fn new(repo_root: impl AsRef<Path>, worktree_root: impl AsRef<Path>) -> Self {
        Self {
            repo_root: repo_root.as_ref().to_path_buf(),
            worktree_root: worktree_root.as_ref().to_path_buf(),
        }
    }

    pub async fn create_worktree(
        &self,
        task_id: &str,
        base_branch: &str,
    ) -> Result<(PathBuf, String), GitError> {
        tokio::fs::create_dir_all(&self.worktree_root).await?;
        let branch = format!("swarm/{task_id}");
        let wt_path = self.worktree_root.join(task_id);
        if wt_path.exists() {
            let _ = self.remove_worktree(&wt_path).await;
        }
        let wt_str = wt_path.to_string_lossy().to_string();
        self.git(
            &self.repo_root,
            &["worktree", "add", "-B", &branch, &wt_str, base_branch],
        )
        .await?;
        info!(%branch, path = %wt_str, "created isolated git worktree");
        Ok((wt_path, branch))
    }

    pub async fn remove_worktree(&self, wt_path: &Path) -> Result<(), GitError> {
        let wt_str = wt_path.to_string_lossy().to_string();
        let _ = self
            .git(&self.repo_root, &["worktree", "remove", "--force", &wt_str])
            .await;
        Ok(())
    }

    pub async fn rebase_onto(&self, wt_path: &Path, base_branch: &str) -> Result<bool, GitError> {
        let res = self.git_raw(wt_path, &["rebase", base_branch]).await?;
        if !res.success {
            warn!(?wt_path, %base_branch, "rebase conflict detected; aborting rebase");
            let _ = self.git_raw(wt_path, &["rebase", "--abort"]).await;
            return Ok(false);
        }
        Ok(true)
    }

    pub async fn diff_against(
        &self,
        wt_path: &Path,
        base_branch: &str,
    ) -> Result<String, GitError> {
        let out = self.git(wt_path, &["diff", base_branch]).await?;
        Ok(out.stdout)
    }

    pub async fn commit_and_push(
        &self,
        wt_path: &Path,
        branch: &str,
        message: &str,
    ) -> Result<(), GitError> {
        self.git(wt_path, &["add", "-A"]).await?;
        let status = self.git(wt_path, &["status", "--porcelain"]).await?;
        if status.stdout.trim().is_empty() {
            return Ok(());
        }
        self.git(wt_path, &["commit", "-m", message]).await?;
        self.git(wt_path, &["push", "-u", "origin", branch]).await?;
        Ok(())
    }

    pub async fn run_shell(&self, cwd: &Path, command: &str) -> Result<CommandOutput, GitError> {
        let out = Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(cwd)
            .output()
            .await?;
        Ok(CommandOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        })
    }

    pub async fn verify_red_green(
        &self,
        wt_path: &Path,
        test_command: &str,
    ) -> Result<(), GitError> {
        let green = self.run_shell(wt_path, test_command).await?;
        if !green.success {
            return Err(GitError::RedGreenFailed(format!(
                "test command failed on feature branch:\n{}",
                green.stderr
            )));
        }
        Ok(())
    }

    async fn git(&self, cwd: &Path, args: &[&str]) -> Result<CommandOutput, GitError> {
        let out = self.git_raw(cwd, args).await?;
        if !out.success {
            return Err(GitError::CommandFailed {
                cmd: format!("git {}", args.join(" ")),
                stderr: out.stderr,
            });
        }
        Ok(out)
    }

    async fn git_raw(&self, cwd: &Path, args: &[&str]) -> Result<CommandOutput, GitError> {
        let out = Command::new("git")
            .args(args)
            .current_dir(cwd)
            .output()
            .await?;
        Ok(CommandOutput {
            success: out.status.success(),
            stdout: String::from_utf8_lossy(&out.stdout).to_string(),
            stderr: String::from_utf8_lossy(&out.stderr).to_string(),
        })
    }
}

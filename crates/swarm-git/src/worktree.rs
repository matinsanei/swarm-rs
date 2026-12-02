//! Isolated git worktrees, hardened command execution and Red/Green proof.
//!
//! ## Security properties
//! * Task ids and branch names are validated before they become paths or refs.
//! * Test/lint commands run with credential-bearing environment variables
//!   removed, a hard timeout and capped output.
//! * Git hooks are disabled for automated commits and pushes.
//! * The Red phase applies only the changed test files to a detached checkout
//!   of the base branch, proving the new test actually fails without the fix.
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use swarm_core::paths::is_test_path;
use swarm_core::validate_branch_name;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, Command};
use tracing::{info, warn};

const DEFAULT_COMMAND_TIMEOUT_SECS: u64 = 1800;
const DEFAULT_MAX_OUTPUT_BYTES: usize = 10 * 1024 * 1024;
const MAX_TASK_ID_LEN: usize = 64;

#[derive(Debug, Error)]
pub enum GitError {
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
    #[error("git command failed ({cmd}): {stderr}")]
    CommandFailed { cmd: String, stderr: String },
    #[error("invalid task id '{0}' (expected 1-64 chars of [A-Za-z0-9_-])")]
    InvalidTaskId(String),
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    #[error("command timed out after {secs}s: {cmd}")]
    Timeout { cmd: String, secs: u64 },
    #[error("red/green check failed: {0}")]
    RedGreenFailed(String),
    #[error("the change does not add or modify a test file; refusing to claim Red/Green proof")]
    NoTestsChanged,
}

#[derive(Debug, Clone)]
pub struct CommandOutput {
    pub success: bool,
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// True when stdout or stderr hit the configured output cap.
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedFile {
    /// Git status letter: A(dded), M(odified), D(eleted), R(enamed), ...
    pub status: char,
    pub path: String,
}

#[derive(Debug, Clone)]
pub struct WorktreeManager {
    repo_root: PathBuf,
    worktree_root: PathBuf,
    command_timeout: Duration,
    max_output_bytes: usize,
}

impl WorktreeManager {
    pub fn new(repo_root: impl AsRef<Path>, worktree_root: impl AsRef<Path>) -> Self {
        Self {
            repo_root: repo_root.as_ref().to_path_buf(),
            worktree_root: worktree_root.as_ref().to_path_buf(),
            command_timeout: Duration::from_secs(DEFAULT_COMMAND_TIMEOUT_SECS),
            max_output_bytes: DEFAULT_MAX_OUTPUT_BYTES,
        }
    }

    pub fn with_limits(mut self, command_timeout: Duration, max_output_bytes: usize) -> Self {
        self.command_timeout = command_timeout;
        self.max_output_bytes = max_output_bytes.max(1);
        self
    }

    pub fn repo_root(&self) -> &Path {
        &self.repo_root
    }

    pub fn worktree_root(&self) -> &Path {
        &self.worktree_root
    }

    /// Create an isolated worktree on `swarm/<task-id>` from `base_branch`.
    pub async fn create_worktree(
        &self,
        task_id: &str,
        base_branch: &str,
    ) -> Result<(PathBuf, String), GitError> {
        validate_task_id(task_id)?;
        validate_branch_name(base_branch).map_err(|reason| {
            GitError::InvalidArgument(format!("invalid base branch: {reason}"))
        })?;

        tokio::fs::create_dir_all(&self.worktree_root).await?;
        let branch = format!("swarm/{task_id}");
        let wt_path = self.worktree_root.join(task_id);

        if wt_path.exists() {
            self.remove_worktree(&wt_path).await?;
        }
        self.prune().await;

        let wt_str = path_arg(&wt_path)?;
        self.git(
            &self.repo_root,
            &["worktree", "add", "-B", &branch, &wt_str, base_branch],
        )
        .await?;
        info!(%branch, path = %wt_str, "created isolated git worktree");
        Ok((wt_path, branch))
    }

    pub async fn remove_worktree(&self, wt_path: &Path) -> Result<(), GitError> {
        self.ensure_worktree_path(wt_path)?;
        let wt_str = path_arg(wt_path)?;
        let removed = self
            .git_raw(&self.repo_root, &["worktree", "remove", "--force", &wt_str])
            .await?;
        if !removed.success {
            // Fall back to a direct removal, but only inside the managed root.
            if wt_path.exists() {
                tokio::fs::remove_dir_all(wt_path).await?;
            }
        }
        self.prune().await;
        Ok(())
    }

    /// Rebase the task branch onto the base branch. Returns `false` (after
    /// aborting the rebase) on conflicts.
    pub async fn rebase_onto(&self, wt_path: &Path, base_branch: &str) -> Result<bool, GitError> {
        validate_branch_name(base_branch).map_err(|reason| {
            GitError::InvalidArgument(format!("invalid base branch: {reason}"))
        })?;
        self.ensure_command_cwd(wt_path)?;

        let result = self.git_raw(wt_path, &["rebase", base_branch]).await?;
        if !result.success {
            warn!(?wt_path, %base_branch, "rebase failed; aborting");
            let _ = self.git_raw(wt_path, &["rebase", "--abort"]).await;
            return Ok(false);
        }
        Ok(true)
    }

    pub async fn stage_all(&self, wt_path: &Path) -> Result<(), GitError> {
        self.git(wt_path, &["add", "-A"]).await?;
        Ok(())
    }

    pub async fn diff_against(
        &self,
        wt_path: &Path,
        base_branch: &str,
    ) -> Result<String, GitError> {
        let out = self.git(wt_path, &["diff", base_branch]).await?;
        Ok(out.stdout)
    }

    /// Files changed relative to `base_branch`, including newly added files
    /// after [`Self::stage_all`].
    pub async fn changed_files(
        &self,
        wt_path: &Path,
        base_branch: &str,
    ) -> Result<Vec<ChangedFile>, GitError> {
        let out = self
            .git(wt_path, &["diff", "--name-status", base_branch])
            .await?;
        let mut files = Vec::new();
        for line in out.stdout.lines() {
            let mut fields = line.split('\t');
            let Some(status) = fields.next() else {
                continue;
            };
            let Some(path) = fields.next_back() else {
                continue;
            };
            let status_char = status.chars().next().unwrap_or('?');
            if path.trim().is_empty() {
                continue;
            }
            files.push(ChangedFile {
                status: status_char,
                path: path.to_string(),
            });
        }
        Ok(files)
    }

    /// Commit all changes without pushing. Returns false when there was
    /// nothing to commit.
    pub async fn commit_all(&self, wt_path: &Path, message: &str) -> Result<bool, GitError> {
        if message.trim().is_empty() || message.contains('\0') {
            return Err(GitError::InvalidArgument(
                "commit message must be non-empty and NUL-free".to_string(),
            ));
        }
        self.ensure_command_cwd(wt_path)?;
        self.stage_all(wt_path).await?;
        let status = self.git(wt_path, &["status", "--porcelain"]).await?;
        if status.stdout.trim().is_empty() {
            return Ok(false);
        }
        self.git(
            wt_path,
            &[
                "-c",
                "commit.gpgsign=false",
                "-c",
                "core.hooksPath=/dev/null",
                "commit",
                "--no-verify",
                "-m",
                message,
            ],
        )
        .await?;
        Ok(true)
    }

    /// Push an existing branch to `origin`, disabling hooks.
    pub async fn push_branch(&self, wt_path: &Path, branch: &str) -> Result<(), GitError> {
        validate_branch_name(branch)
            .map_err(|reason| GitError::InvalidArgument(format!("invalid branch: {reason}")))?;
        self.ensure_command_cwd(wt_path)?;
        self.git(
            wt_path,
            &[
                "-c",
                "core.hooksPath=/dev/null",
                "push",
                "--no-verify",
                "-u",
                "origin",
                branch,
            ],
        )
        .await?;
        Ok(())
    }

    /// Commit all changes and push the branch. Hooks are disabled; an empty
    /// change set is a no-op.
    pub async fn commit_and_push(
        &self,
        wt_path: &Path,
        branch: &str,
        message: &str,
    ) -> Result<(), GitError> {
        validate_branch_name(branch)
            .map_err(|reason| GitError::InvalidArgument(format!("invalid branch: {reason}")))?;
        if self.commit_all(wt_path, message).await? {
            self.push_branch(wt_path, branch).await?;
        }
        Ok(())
    }

    /// Run a test/lint command with secrets scrubbed from the environment.
    pub async fn run_shell(&self, cwd: &Path, command: &str) -> Result<CommandOutput, GitError> {
        if command.trim().is_empty() {
            return Err(GitError::InvalidArgument(
                "command must not be empty".to_string(),
            ));
        }
        self.ensure_command_cwd(cwd)?;
        let mut cmd = Command::new("sh");
        cmd.arg("-c")
            .arg(command)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        scrub_environment(&mut cmd);
        let child = cmd.spawn()?;
        self.collect(child, command).await
    }

    /// Prove the change with a real Red/Green cycle.
    ///
    /// * Green: the test command passes on the feature worktree.
    /// * Red: after applying only the changed test files to the base branch,
    ///   the same command fails.
    pub async fn verify_red_green(
        &self,
        wt_path: &Path,
        base_branch: &str,
        test_command: &str,
        test_path_patterns: &[String],
        require_tests: bool,
    ) -> Result<(), GitError> {
        validate_branch_name(base_branch).map_err(|reason| {
            GitError::InvalidArgument(format!("invalid base branch: {reason}"))
        })?;
        self.ensure_command_cwd(wt_path)?;
        if test_command.trim().is_empty() {
            return Err(GitError::InvalidArgument(
                "test command must not be empty".to_string(),
            ));
        }

        self.stage_all(wt_path).await?;
        let green = self.run_shell(wt_path, test_command).await?;
        if !green.success {
            return Err(GitError::RedGreenFailed(format!(
                "test command failed on the feature branch (exit {:?}):\n{}",
                green.code,
                tail(&green.stderr, &green.stdout)
            )));
        }
        if !require_tests {
            return Ok(());
        }

        let changed = self.changed_files(wt_path, base_branch).await?;
        let test_paths: Vec<String> = changed
            .iter()
            .filter(|file| file.status != 'D')
            .filter(|file| is_test_path(&file.path, test_path_patterns))
            .map(|file| file.path.clone())
            .collect();
        if test_paths.is_empty() {
            return Err(GitError::NoTestsChanged);
        }

        let red_path = self.red_checkout_path(wt_path)?;
        let red_result = self
            .run_red_phase(&red_path, wt_path, base_branch, test_command, &test_paths)
            .await;
        let _ = self.remove_worktree(&red_path).await;
        red_result
    }

    async fn run_red_phase(
        &self,
        red_path: &Path,
        feature_path: &Path,
        base_branch: &str,
        test_command: &str,
        test_paths: &[String],
    ) -> Result<(), GitError> {
        // Fresh detached checkout of the base branch.
        if red_path.exists() {
            let _ = self.remove_worktree(red_path).await;
        }
        let red_str = path_arg(red_path)?;
        self.git(
            &self.repo_root,
            &["worktree", "add", "--detach", &red_str, base_branch],
        )
        .await?;

        // Extract only the test-file changes from the feature branch.
        let mut diff_args: Vec<&str> = vec!["diff", base_branch, "--"];
        diff_args.extend(test_paths.iter().map(String::as_str));
        let patch = self.git(feature_path, &diff_args).await?;
        if patch.stdout.trim().is_empty() {
            return Err(GitError::RedGreenFailed(
                "could not extract a test-only diff for the Red phase".to_string(),
            ));
        }

        let apply = self
            .git_with_input(
                red_path,
                &["apply", "--whitespace=nowarn", "-"],
                &patch.stdout,
            )
            .await?;
        if !apply.success {
            return Err(GitError::RedGreenFailed(format!(
                "failed to apply test changes to the base branch:\n{}",
                tail(&apply.stderr, "")
            )));
        }

        let red = self.run_shell(red_path, test_command).await?;
        if red.success {
            return Err(GitError::RedGreenFailed(
                "tests also pass on the base branch; the change is not proven by a failing test"
                    .to_string(),
            ));
        }
        info!(?red_path, %base_branch, "Red phase confirmed: tests fail without the fix");
        Ok(())
    }

    fn red_checkout_path(&self, wt_path: &Path) -> Result<PathBuf, GitError> {
        let name = wt_path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| GitError::InvalidArgument("worktree has no name".to_string()))?;
        let path = self.worktree_root.join(format!(".red-{name}"));
        self.ensure_worktree_path(&path)?;
        Ok(path)
    }

    fn ensure_worktree_path(&self, path: &Path) -> Result<(), GitError> {
        let root = std::fs::canonicalize(&self.worktree_root).unwrap_or_else(|_| {
            std::fs::canonicalize(&self.repo_root).unwrap_or_else(|_| self.worktree_root.clone())
        });
        let candidate = if path.exists() {
            std::fs::canonicalize(path)?
        } else {
            let parent = path
                .parent()
                .ok_or_else(|| GitError::InvalidArgument("path has no parent".to_string()))?;
            std::fs::canonicalize(parent)?.join(
                path.file_name()
                    .ok_or_else(|| GitError::InvalidArgument("path has no name".to_string()))?,
            )
        };
        if !candidate.starts_with(&root) {
            return Err(GitError::InvalidArgument(format!(
                "worktree path {} escapes {}",
                path.display(),
                root.display()
            )));
        }
        Ok(())
    }

    fn ensure_command_cwd(&self, cwd: &Path) -> Result<(), GitError> {
        let cwd = std::fs::canonicalize(cwd)?;
        let repo = std::fs::canonicalize(&self.repo_root)?;
        let worktrees = std::fs::canonicalize(&self.worktree_root).ok();
        if cwd.starts_with(&repo) || worktrees.as_ref().is_some_and(|root| cwd.starts_with(root)) {
            Ok(())
        } else {
            Err(GitError::InvalidArgument(format!(
                "command cwd {} is outside the repository and worktree roots",
                cwd.display()
            )))
        }
    }

    async fn prune(&self) {
        let _ = self.git_raw(&self.repo_root, &["worktree", "prune"]).await;
    }

    async fn git(&self, cwd: &Path, args: &[&str]) -> Result<CommandOutput, GitError> {
        let out = self.git_raw(cwd, args).await?;
        if !out.success {
            return Err(GitError::CommandFailed {
                cmd: redact_cmd(args),
                stderr: tail(&out.stderr, &out.stdout),
            });
        }
        Ok(out)
    }

    async fn git_raw(&self, cwd: &Path, args: &[&str]) -> Result<CommandOutput, GitError> {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let child = cmd.spawn()?;
        self.collect(child, &redact_cmd(args)).await
    }

    async fn git_with_input(
        &self,
        cwd: &Path,
        args: &[&str],
        input: &str,
    ) -> Result<CommandOutput, GitError> {
        let mut cmd = Command::new("git");
        cmd.args(args)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(input.as_bytes()).await?;
            stdin.shutdown().await?;
        }
        self.collect(child, &redact_cmd(args)).await
    }

    async fn collect(
        &self,
        mut child: Child,
        description: &str,
    ) -> Result<CommandOutput, GitError> {
        let mut stdout = child
            .stdout
            .take()
            .ok_or_else(|| GitError::Io(std::io::Error::other("missing stdout pipe")))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| GitError::Io(std::io::Error::other("missing stderr pipe")))?;
        let limit = self.max_output_bytes;

        let work = async {
            let (out, err) = tokio::join!(
                read_capped(&mut stdout, limit),
                read_capped(&mut stderr, limit)
            );
            let status = child.wait().await?;
            let (out, out_truncated) = out?;
            let (err, err_truncated) = err?;
            Ok::<_, std::io::Error>((status, out, err, out_truncated || err_truncated))
        };

        match tokio::time::timeout(self.command_timeout, work).await {
            Ok(Ok((status, out, err, truncated))) => Ok(CommandOutput {
                success: status.success(),
                code: status.code(),
                stdout: String::from_utf8_lossy(&out).into_owned(),
                stderr: String::from_utf8_lossy(&err).into_owned(),
                truncated,
            }),
            Ok(Err(err)) => Err(GitError::Io(err)),
            Err(_) => Err(GitError::Timeout {
                cmd: description.to_string(),
                secs: self.command_timeout.as_secs(),
            }),
        }
    }
}

/// Task ids become directory names and branch components; allow only a narrow
/// character set.
pub fn validate_task_id(task_id: &str) -> Result<(), GitError> {
    let valid = !task_id.is_empty()
        && task_id.len() <= MAX_TASK_ID_LEN
        && task_id != "."
        && task_id != ".."
        && !task_id.starts_with('-')
        && task_id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if valid {
        Ok(())
    } else {
        Err(GitError::InvalidTaskId(task_id.to_string()))
    }
}

fn path_arg(path: &Path) -> Result<String, GitError> {
    path.to_str()
        .map(str::to_string)
        .ok_or_else(|| GitError::InvalidArgument("path is not valid UTF-8".to_string()))
}

/// Environment variables that must not be visible to model-produced test or
/// lint code.
pub fn is_sensitive_env(name: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    upper.contains("TOKEN")
        || upper.contains("SECRET")
        || upper.contains("PASSWORD")
        || upper.contains("PASSWD")
        || upper.contains("API_KEY")
        || upper.contains("APIKEY")
        || upper.contains("PRIVATE_KEY")
        || upper.contains("CREDENTIAL")
        || matches!(
            upper.as_str(),
            "AWS_ACCESS_KEY_ID"
                | "AWS_SESSION_TOKEN"
                | "GITHUB_TOKEN"
                | "GH_TOKEN"
                | "SSH_AUTH_SOCK"
                | "SSH_AGENT_PID"
                | "GIT_ASKPASS"
                | "GIT_SSH"
                | "GIT_SSH_COMMAND"
                | "GIT_CONFIG_GLOBAL"
                | "GIT_CONFIG_SYSTEM"
        )
}

fn scrub_environment(command: &mut Command) {
    for (name, _) in std::env::vars_os() {
        if let Some(name) = name.to_str() {
            if is_sensitive_env(name) {
                command.env_remove(name);
            }
        }
    }
    // Deterministic, credential-free git behaviour for test/lint subprocesses:
    // no user/system config (credential helpers), no SSH agent, no prompts,
    // and no terminal askpass helpers.
    command
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0");
    #[cfg(unix)]
    command
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_ASKPASS", "/bin/false")
        .env("SSH_ASKPASS", "/bin/false");
}

fn redact_cmd(args: &[&str]) -> String {
    format!("git {}", args.join(" "))
}

fn tail(stderr: &str, stdout: &str) -> String {
    let mut combined = String::new();
    if !stderr.trim().is_empty() {
        combined.push_str(stderr.trim());
    }
    if !stdout.trim().is_empty() {
        if !combined.is_empty() {
            combined.push_str("\n--- stdout ---\n");
        }
        combined.push_str(stdout.trim());
    }
    if combined.chars().count() > 4_000 {
        let truncated: String = combined.chars().take(4_000).collect();
        format!("{truncated}…")
    } else {
        combined
    }
}

async fn read_capped<R: AsyncRead + Unpin>(
    reader: &mut R,
    limit: usize,
) -> std::io::Result<(Vec<u8>, bool)> {
    let mut collected = Vec::new();
    let mut chunk = [0u8; 8192];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut chunk).await?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(collected.len());
        if remaining == 0 {
            truncated = true;
            continue;
        }
        let take = remaining.min(read);
        collected.extend_from_slice(&chunk[..take]);
        if take < read {
            truncated = true;
        }
    }
    Ok((collected, truncated))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn task_id_validation_rejects_traversal() {
        for valid in ["issue-1", "task_2", "ABC123"] {
            validate_task_id(valid).unwrap();
        }
        for invalid in [
            "", ".", "..", "../x", "a/b", "a\\b", "-x", "a b", "a.b", "a\0b",
        ] {
            assert!(validate_task_id(invalid).is_err(), "{invalid}");
        }
        assert!(validate_task_id(&"x".repeat(65)).is_err());
    }

    #[test]
    fn sensitive_env_detection() {
        for name in [
            "GITHUB_TOKEN",
            "LLM_GATEWAY_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "MY_PASSWORD",
            "NPM_TOKEN",
            "DATABASE_CREDENTIAL",
            "SSH_AUTH_SOCK",
            "SSH_AGENT_PID",
            "GIT_ASKPASS",
            "GIT_SSH_COMMAND",
        ] {
            assert!(is_sensitive_env(name), "{name}");
        }
        for name in ["PATH", "HOME", "CARGO_HOME", "RUSTUP_HOME", "SHELL"] {
            assert!(!is_sensitive_env(name), "{name}");
        }
    }

    #[test]
    fn redaction_helpers_bound_output() {
        let long = "x".repeat(5000);
        let tailed = tail(&long, "");
        assert_eq!(tailed.chars().count(), 4_001);

        let combined = tail("err", "out");
        assert!(combined.contains("err"));
        assert!(combined.contains("--- stdout ---"));
        assert!(combined.contains("out"));
    }
}

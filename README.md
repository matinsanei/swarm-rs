# swarm-rs

Deterministic, security-hardened multi-agent GitHub engineering swarm written in Rust.

`swarm-rs` replaces convention-only, comment-based agent coordination with a deterministic
**Control Plane**, **Git Worktree Isolation**, **real Red/Green verification**, an
**independent read-only adversarial reviewer**, and an **OpenAI-compatible LLM gateway**.
Model output is treated as untrusted input at every step: paths, commands, credentials and
diffs pass through explicit policy checks before they can affect a repository.

**Status:** `0.2.0` — 170+ automated tests, including real-git Red/Green tests and
wiremock-backed HTTP contract tests.

---

## Security at a glance

| Control | Implementation |
| :--- | :--- |
| Path traversal / symlink escape | Normalize + scope allow-list + canonical containment + `O_NOFOLLOW` writes (`swarm-core::paths`). |
| Protected paths | Deny-list for `.git`, `.swarm`, `.github/workflows`, `.cargo/config*`, `.gitmodules`; workflow edits require explicit opt-in. |
| Secret leakage | Regex scanner rejects model-provided credentials before writing; audit details and GitHub escalation comments are redacted. |
| Test-command safety | Credential-like environment variables, the SSH agent socket and git credential helpers are removed/disabled; commands have a hard timeout and capped output. |
| Git hook injection | Automated commits/pushes use `--no-verify` and `core.hooksPath=/dev/null`; signing is disabled. |
| Real Red/Green | Tests run on the feature branch, then only the changed test files are applied to a detached base checkout and must fail there. |
| Independent review | A separate reviewer call inspects the diff; blockers escalate to `needs-human` after `max_review_rounds`. |
| HTTP hardening | Redirects disabled, URL scheme/host validation, response-size caps, bounded error bodies, retries only for 429/5xx. |
| Token handling | Tokens come from environment variables, never appear in debug/log output, and are only sent as `Authorization` headers. |
| Concurrency safety | SQLite `IMMEDIATE` transactions + in-process mutex for scope leases; leases auto-renew while a task runs. |
| Supply chain | `Cargo.lock` committed, `cargo audit` in CI, Dependabot enabled. |

See [SECURITY.md](SECURITY.md) and [docs/THREAT_MODEL.md](docs/THREAT_MODEL.md) for the full model,
including residual risks.

## Architecture

```mermaid
flowchart LR
    GH[GitHub Issues / PRs] <-->|REST API| GHA[swarm-github]
    CLI[swarm-cli] --> PLAN[swarm-agents TaskPlanner]
    PLAN --> ORCH[swarm-agents Orchestrator]
    ORCH --> DAG[swarm-core: DAG + SQLite scope leases]
    ORCH --> WT[swarm-git: worktrees + Red/Green]
    ORCH --> GW[swarm-gateway: model fallback + circuit breaker]
    GW -->|OpenAI-compatible /v1| OR[OmniRoute / any compatible proxy]
    WT -->|diff| REV[Independent adversarial reviewer]
    REV -->|APPROVE| PR[Pull request]
    WT -->|PASS| PR
```

Execution flow for each task:

1. The orchestrator validates the DAG and acquires a time-bounded lease over the task's path scopes.
2. A fresh `swarm/<task-id>` worktree is created from the base branch.
3. The coder proposes file edits as JSON. Every edit is validated (scope, deny-list, size, secrets,
   symlink-safe write) before touching disk.
4. Tests run on the branch (Green). Only the changed test files are applied to a detached base
   checkout, where they must fail (Red).
5. Lint runs, then an independent reviewer audits the bounded diff.
6. On approval: commit, rebase onto the base branch, push, create/reuse a PR, submit an approving
   review, and optionally merge (`auto_merge = false` by default).
7. Leases are released and worktrees removed on every exit path; unresolved blockers label the
   issue `needs-human` and post the findings.

## Workspace crates

| Crate | Responsibility |
| :--- | :--- |
| `swarm-core` | Config validation, DAG scheduling, transactional SQLite scope leases, path policy, secret scanner, redacting JSONL audit log. |
| `swarm-gateway` | OpenAI-compatible client: role routing, fallback, bounded retries, circuit breaker, token budgets, response caps. |
| `swarm-git` | Task/branch validation, isolated worktrees, hook-free commit/push, scrubbed/time-boxed command execution, real Red/Green proof. |
| `swarm-github` | Hardened REST client: pagination, PR filtering, PR reuse, reviews, comments, labels, check runs, rate-limit handling. |
| `swarm-agents` | Deterministic issue planner, DAG orchestrator, coder → tester → reviewer pipeline, escalation. |
| `swarm-cli` | `swarm` binary: `init`, `plan`, `run`, `status`, `unlock`, `logs`, `doctor`. |

## Quickstart

```sh
cargo build --release

# In the target repository:
./target/release/swarm init          # writes swarm.toml + .swarm/ directories
./target/release/swarm doctor        # validates config, tools and credentials
```

Export credentials (never commit them):

```sh
export GITHUB_TOKEN="github_pat_..."          # fine-grained, target repo only
export LLM_GATEWAY_API_KEY="your-gateway-key"
# Optional overrides:
# export LLM_GATEWAY_BASE_URL="https://gateway.example/v1"
# export GITHUB_API_URL="https://ghe.example/api/v3"
# export SWARM_WORKERS=4
```

Plan, dry-run, then execute:

```sh
./target/release/swarm plan --repo owner/repo
./target/release/swarm run  --repo owner/repo --dry-run
./target/release/swarm run  --repo owner/repo --workers 4

./target/release/swarm status --json
./target/release/swarm logs --tail 50
./target/release/swarm unlock            # reaps expired leases
./target/release/swarm unlock --all --force
```

`--repo` can be omitted when the current repository has a GitHub `origin` remote.

## Issue directives

Planning is deterministic. Issue bodies can declare scope and dependencies:

```text
Scope: crates/swarm-core, src
Depends-on: #12, issue-13
```

Labels of the form `scope:<path>` are also honoured. Without directives, the
`default_scope_paths` from `swarm.toml` apply. Invalid, absolute or traversal scopes are rejected
at plan time.

## Configuration

See [`swarm.example.toml`](swarm.example.toml) for every option. Highlights:

- `swarm.max_review_rounds` — coder/reviewer retries before `needs-human`.
- `swarm.require_tests` — require a changed test file for Red/Green proof.
- `swarm.forbidden_paths` / `allow_workflow_edits` — protected paths.
- `swarm.max_file_bytes`, `max_edits_per_round`, `max_diff_chars`, `command_timeout_secs` — DoS limits.
- `gateway.max_tokens_per_task` — per-task budget (`0` = unlimited).
- `gateway.max_retries`, `retry_backoff_ms`, `max_response_bytes`, `allow_insecure_http`.
- `gateway.roles.*` — ordered fallback lists per role. Unknown roles are rejected.

Environment overrides: `LLM_GATEWAY_BASE_URL`, `SWARM_WORKERS`, `GITHUB_API_URL`.

## Testing

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

Coverage includes:

- Config validation, DAG ordering/cycles, scope overlap, lease contention and schema migration.
- Path normalization, traversal/symlink escape, forbidden prefixes, secret detection/redaction.
- Gateway and GitHub HTTP behaviour against wiremock: retries, fallbacks, budgets, rate limits,
  pagination, bounded bodies, header contracts.
- Real temporary git repositories: worktree lifecycle, push to a bare remote, rebase conflicts,
  Red/Green success/failure, command timeout/output caps, credential-env scrubbing.
- Orchestrator scheduling with fake runners (worker limits, failure propagation, external leases).
- Full pipeline with scripted model/GitHub fakes: scope violations, traversal, secrets, oversize
  edits, reviewer feedback loops, escalation, dry-run, PR reuse, auto-merge.
- CLI integration tests via `assert_cmd`.

## Residual risks

`swarm-rs` reduces, but cannot eliminate, risk from running model-authored code:

- Test/lint commands execute on the host. Run the swarm in a disposable container or VM with
  restricted network egress and least-privilege tokens.
- Prompt injection can still influence code quality. Deterministic policies and an independent
  reviewer are defence in depth, not a proof of correctness.
- A narrow TOCTOU window remains between path resolution and file creation against an attacker who
  can write to the worktree concurrently.
- Auto-merge is disabled by default; enable it only when branch protection and CI are strong.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

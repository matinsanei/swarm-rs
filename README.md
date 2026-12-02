# swarm-rs

CLI-only multi-agent GitHub engineering swarm written in Rust.

`swarm-rs` replaces convention-only, comment-based agent coordination with a deterministic **Control Plane**, **Git Worktree Isolation**, **Red/Green Verification**, an **Independent Read-Only Adversarial Reviewer**, and an **OmniRoute-compatible LLM Gateway**.

---

## Architecture

```mermaid
flowchart LR
    GH[GitHub Issues / PRs] <-->|REST API| GHA[swarm-github]
    CLI[swarm-cli] --> ORCH[swarm-agents Orchestrator]
    ORCH --> DAG[swarm-core: DAG + SQLite Scope Locks]
    ORCH --> WT[swarm-git: Worktree Pool + Auto-Rebase]
    ORCH --> GW[swarm-gateway: OmniRoute Client + Circuit Breaker]
    GW -->|OpenAI-compatible /v1| OR[OmniRoute / Multi-Provider Proxy]
    WT -->|Red/Green + Clippy + Diff| REV[Read-Only Adversarial Reviewer]
    REV -->|APPROVE| GHA
```

## Workspace Crates

| Crate | Responsibility |
| :--- | :--- |
| `swarm-core` | Config loader, DAG scheduler with cycle detection, SQLite time-bounded lease and path-scope lock manager, JSONL `AGENT-MSG` audit log. |
| `swarm-gateway` | OpenAI-compatible HTTP client built for [OmniRoute](https://github.com/ChrisCompton/omniroute), role-based model routing, fallback combos, circuit breaker, and per-task token budgets. |
| `swarm-git` | Isolated `git worktree` lifecycle, branch management, auto-rebase onto `main`, and Red/Green test execution across `base` vs `head`. |
| `swarm-github` | GitHub REST client for issues, branches, pull requests, diffs, reviews, check runs, labels, and merges. |
| `swarm-agents` | Orchestrator loop (`Planner` -> `Coder` -> `RedGreenTester` -> `AdversarialReviewer` -> `MergeGatekeeper`) with retry caps and `needs-human` escalation. |
| `swarm-cli` | `clap` CLI binary (`init`, `run`, `status`, `unlock`, `logs`). |

## Quickstart

1. Build the CLI:

```sh
cargo build --release
```

2. Initialize a repository:

```sh
./target/release/swarm init
```

3. Configure environment variables (pointing to your OmniRoute instance or any OpenAI-compatible gateway):

```sh
export LLM_GATEWAY_API_KEY="your-gateway-key"
export GITHUB_TOKEN="ghp_your_token_with_repo_scope"
```

4. Launch parallel workers:

```sh
./target/release/swarm run --repo owner/repo --workers 4
```

5. Inspect state, leases, or audit logs:

```sh
./target/release/swarm status --json
./target/release/swarm logs --tail 50
./target/release/swarm unlock --expired
```

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE).

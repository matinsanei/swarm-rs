# Architecture

## Components

| Layer | Crate | Notes |
| :--- | :--- | :--- |
| Control plane | `swarm-core` | Config validation, DAG, leases, path/secret policy, audit log. |
| Model access | `swarm-gateway` | `ModelGateway` trait + OpenAI-compatible implementation. |
| Source control | `swarm-git` | `WorktreeManager`: worktrees, scrubbed commands, Red/Green. |
| GitHub access | `swarm-github` | `GitHubApi` trait + hardened REST implementation. |
| Orchestration | `swarm-agents` | `TaskPlanner`, `SwarmOrchestrator`, `PipelineTaskRunner`. |
| Interface | `swarm-cli` | `swarm` binary. |

The two trait boundaries (`ModelGateway`, `GitHubApi`) and the `TaskRunner` trait exist so scheduling
and pipeline behaviour can be tested without network access. `PipelineTaskRunner` uses the concrete
git worktree manager against a temporary repository in tests.

## State

```text
.swarm/
├── state.db          # SQLite leases (schema v2, auto-migrated from 0.1)
├── logs/events.jsonl # append-only, redacted audit events
└── worktrees/        # one checkout per task + transient .red-* base checkouts
```

The main working tree is never modified by a task. Each task gets `swarm/<task-id>` in its own
worktree; the lease database coordinates file ownership across workers and processes.

## Task lifecycle

```text
Pending --lease acquired--> Running --runner result--> Completed
                                       |               Failed
                                       |               Escalated
                                       └--dependency--> Skipped (dependents)
```

- Independent tasks run concurrently up to `workers`.
- A task whose scope is leased elsewhere is deferred; if nothing can make progress the run stops and
  reports the task as `pending`.
- A failed/escalated/skipped dependency transitively skips its dependents.
- A lease that cannot be renewed is logged; the task continues but the operator is warned.

## Red/Green algorithm

1. Stage all changes in the feature worktree.
2. Compute `git diff --name-status <base>` and select changed non-deleted test files using
   `test_path_patterns`.
3. If none and `require_tests = true`, reject the round (`NoTestsChanged`).
4. Run `test_command` in the feature worktree; it must succeed (Green).
5. Create a detached worktree at `<base>`.
6. Extract a test-only patch: `git diff <base> -- <test files>`, apply it to the detached checkout.
7. Run the same command; it must **fail** (Red).
8. Remove the detached checkout; return a typed result.

Compilation failures on the base checkout count as Red: the new tests cannot pass without the change.

## Coder/reviewer loop

```text
for round in 1..=max_review_rounds:
    coder JSON -> policy checks -> write edits
    Red/Green -> lint -> bounded diff
    reviewer JSON -> APPROVE | REQUEST_CHANGES(findings)
    on REQUEST_CHANGES: findings become the next coder prompt
on exhaustion: label issue needs-human + post redacted findings
on approval: commit -> rebase -> push -> PR -> approving review -> optional merge
```

Policy checks are enforced in Rust, not by the model: the coder cannot widen scope, write protected
paths, exceed size limits or embed credentials. The reviewer is advisory; the operator decides
whether `auto_merge` is safe for their repository.

## Failure semantics

- Gateway/GitHub transport failures abort the task (`Failed`).
- Policy violations abort immediately (not retried).
- Review/Red-Green/lint/malformed-JSON failures consume a review round.
- Rebase conflicts escalate to humans rather than force-pushing.
- Worktrees are removed on every exit path; lease release is best-effort and additionally protected
  by TTL expiry.

## Extending

- Implement `ModelGateway` to target another provider/proxy.
- Implement `GitHubApi` for GitLab/Bitbucket-style hosts.
- Implement `TaskRunner` to change the execution strategy while reusing scheduling/leases.
- Add planner directives in `swarm-agents::planner` — keep planning deterministic and fail-closed.

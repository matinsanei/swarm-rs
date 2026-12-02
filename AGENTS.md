# Swarm Agent Contract

All autonomous workers operating under `swarm-rs` must obey these non-negotiable rules:

1. **Never push directly to `main`.** Every change lives on an isolated `swarm/<task-id>` branch
   inside its own `git worktree`.
2. **Scope leases are mandatory.** Never modify files outside the path prefixes leased to your task
   in `.swarm/state.db`. Paths are normalized; `..`, absolute paths, globs and symlink escapes are
   rejected.
3. **Protected paths are inviolable.** `.git`, `.swarm`, `.github/workflows`, `.cargo/config*` and
   `.gitmodules` are denied by default. Workflow edits require an explicit configuration opt-in.
4. **Root-cause fixes only.** Do not disable failing tests, weaken assertions, bypass compiler or
   linter warnings, or add silent fallbacks.
5. **Real Red/Green proof is required.** A change must add or modify a test that is executed against
   a detached base checkout and fails there, then passes on the task branch.
6. **Independent adversarial review.** A separate read-only reviewer model audits the bounded diff
   before a PR is marked ready. Unresolved blockers after `max_review_rounds` escalate to
   `needs-human` with the findings posted on the issue.
7. **Zero secrets.** Never write tokens, credentials, private keys, `.env` files or `.swarm/`
   runtime artifacts. Model-proposed content is scanned before it reaches disk; audit details and
   escalation comments are redacted.
8. **Commands run with scrubbed environments.** Test and lint commands cannot see credential-like
   environment variables, are time-boxed, and have capped output.
9. **Human escalation over unsafe automation.** If the policy engine, tests or reviewer report a
   blocker, escalate instead of working around it.

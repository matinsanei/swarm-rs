# Swarm Agent Contract

All autonomous workers operating under `swarm-rs` must obey these non-negotiable rules:

1. **Never push directly to `main`.** Every change lives on an isolated `swarm/<task-id>` branch inside its own `git worktree`.
2. **Scope locks are mandatory.** Never modify files outside the path prefixes leased to your task in `.swarm/state.db`.
3. **Root-cause fixes only.** Do not stack silent fallbacks, disable failing tests, or bypass compiler/linter warnings.
4. **Red/Green proof is required.** A bug fix or feature must include a test that fails against `main` (Red) and passes on the task branch (Green).
5. **Independent adversarial review.** A separate read-only reviewer model audits the full diff before a PR is marked ready for merge. Unresolved blockers after `max_review_rounds` escalate to `needs-human`.
6. **Zero secrets.** Never commit tokens, credentials, `.env` files, or `.swarm/` runtime artifacts.

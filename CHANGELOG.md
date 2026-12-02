# Changelog

## 0.2.0

Security-hardening and completeness release.

### Added

- Real Red/Green verification: changed test files are applied to a detached base checkout and must
  fail there before a PR is produced.
- Path policy engine: normalization, scope checks, protected-path deny-list, canonical containment
  and symlink-safe writes (`O_NOFOLLOW`).
- Secret scanner with redaction for audit logs and GitHub escalation comments.
- Credential-environment scrubbing, command timeouts and output caps for test/lint execution.
- `swarm plan`, `swarm doctor`, JSON output for `run`, repeatable `--issue`, repo inference from the
  `origin` remote, and a safe `unlock --all --force`.
- `ModelGateway`, `GitHubApi` and `TaskRunner` traits for deterministic testing.
- Deterministic issue planner (`Scope:` / `Depends-on:` directives, `scope:` labels).
- Gateway: bounded retries with `Retry-After`, response-size caps, role allow-list, conservative
  token estimation when usage is omitted, zero-limit budget semantics, redacted `Debug`.
- GitHub: pagination, PR filtering, PR reuse, issue comments, check runs, rate-limit mapping,
  configurable API base for GitHub Enterprise, bounded error bodies.
- SQLite lease schema v2 with transaction-safe acquisition, renewal, automatic migration from 0.1.
- Extensive test suite (170+ tests) including wiremock HTTP contracts and real-git integration tests.
- Threat model, security policy, architecture docs, CI supply-chain audit, Dependabot, pinned
  toolchain and committed `Cargo.lock`.

### Fixed

- Path traversal and symlink escapes through model-provided edit paths.
- Command output/memory blowups and hangs from untrusted test commands.
- Racing lease acquisition across processes.
- Rebase-before-commit ordering bug in the success path.
- Infinite scheduling spin when every ready task's scope is leased elsewhere.
- Silent failures in the audit logger and swallowed mutex poisoning.
- Unbounded gateway/GitHub response bodies and redirect token exposure.
- GitHub issue pagination limited to 30 and pull requests appearing as issues.

### Changed

- `swarm init` uses an embedded default configuration and supports `--force`.
- `swarm unlock` reaps expired leases; `--all` requires `--force`.
- `max_tokens_per_task = 0` now means unlimited.
- Audit logger construction is fallible and writes are explicit.

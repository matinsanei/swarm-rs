# Security Policy

## Supported versions

| Version | Supported |
| :--- | :--- |
| `0.2.x` | ✅ |
| `0.1.x` | ❌ (superseded; contains known hardening gaps) |

## Reporting a vulnerability

Please **do not open a public issue** for security problems.

Use GitHub's private vulnerability reporting:
[github.com/matinsanei/swarm-rs/security/advisories/new](https://github.com/matinsanei/swarm-rs/security/advisories/new).

Include:

- affected version/commit,
- a minimal reproduction or proof of concept,
- impact assessment (path escape, secret exposure, privilege escalation, etc.),
- any suggested mitigation.

You can expect an acknowledgement within 72 hours and a triage decision within 7 days. Please keep
the report private until a fix is released and you are credited (if desired).

## Security model

`swarm-rs` runs untrusted model output against a real repository. The design assumes:

- **Issue content, model output and diffs are untrusted.** They can contain prompt injection,
  credentials, traversal paths, oversized payloads or malicious tests.
- **Credentials are high-value.** `GITHUB_TOKEN` and `LLM_GATEWAY_API_KEY` must never reach the
  repository, logs, PRs or test processes.
- **The host is not a sandbox.** Tests execute model-authored code; operators are responsible for
  isolating the environment.

### Enforced controls

- Path normalization rejects absolute paths, `..`, Windows drive prefixes, control characters and
  globs in scopes.
- Writes are confined to the task's leased scopes and a deny-list of protected prefixes
  (`.git`, `.swarm`, `.github/workflows`, `.cargo/config*`, `.gitmodules`).
- The nearest existing ancestor is canonicalized and must stay inside the worktree; final symlinks
  are refused (`O_NOFOLLOW` on Unix).
- A credential scanner rejects model-provided secrets before writing. Audit details and GitHub
  escalation comments are redacted.
- Test/lint subprocesses run with credential-like environment variables, SSH agent sockets and
  git credential helpers removed or disabled, a timeout and capped output. Git hooks are disabled
  for automated commits and pushes.
- Git task ids and branch names are validated before becoming paths or refs.
- HTTP clients disable redirects, validate URLs, cap response bodies, bound error bodies and retry
  only 429/5xx responses.
- Scope leases use SQLite `IMMEDIATE` transactions and auto-renew while a task runs.

### Operator responsibilities

- Use a **fine-grained GitHub token** limited to the target repository with only the permissions
  needed (`Contents`, `Issues`, `Pull requests`). Do **not** grant workflow permissions.
- Keep `allow_workflow_edits = false` unless you fully trust the model, gateway and repository.
- Run the swarm on a dedicated machine, container or ephemeral VM. Restrict network egress so
  model-authored tests cannot exfiltrate data.
- Keep `auto_merge = false` unless branch protection and CI independently gate merges.
- Rotate credentials after any suspected exposure, and inspect `.swarm/logs/events.jsonl`.

## Known advisories

`cargo audit` is run in CI and must report no vulnerabilities. At the time of writing it reports one
*allowed warning*: `RUSTSEC-2026-0543` (`chrono` is flagged as unmaintained). This is a maintenance
signal, not a known vulnerability; migrating the timestamp layer to a maintained library is tracked
as follow-up work. Any real vulnerability fails CI.

## Out of scope

- Vulnerabilities that require the operator to intentionally disable documented controls.
- Model quality issues, hallucinations or bad code that still passes the enforced controls.
- Denial of service against third-party providers by an operator with valid credentials.
- Full sandboxing/escaping of model-authored test code (see the threat model's residual risks).

See [`docs/THREAT_MODEL.md`](docs/THREAT_MODEL.md) for the detailed threat model.

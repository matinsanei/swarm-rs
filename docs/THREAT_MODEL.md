# Threat Model

## Assets

| Asset | Why it matters |
| :--- | :--- |
| Repository source and history | Tampering, backdoors, supply-chain compromise. |
| `GITHUB_TOKEN` | Repository write access; workflow scope would enable CI secret exfiltration. |
| `LLM_GATEWAY_API_KEY` | Billing abuse and access to model providers. |
| CI secrets / environment | Reachable from model-authored tests unless scrubbed/isolated. |
| Audit log and lease database | Integrity of coordination and incident reconstruction. |
| Host filesystem | Traversal/symlink attacks could read or write outside the worktree. |

## Actors and trust boundaries

| Actor | Trust |
| :--- | :--- |
| Operator | Trusted to configure and run the swarm. |
| GitHub issue authors | **Untrusted** content. |
| LLM providers / gateway | **Untrusted output**, even when prompts are controlled. |
| Repository content | **Untrusted** (could contain malicious symlinks, hooks, tests). |
| Other local processes | Untrusted; may race the worktree or the SQLite database. |

```text
 [issue author] --untrusted--> [swarm CLI] <--untrusted-- [LLM]
                                    |
                                    | policy engine (path/secret/size/scope)
                                    v
                             [git worktree] --scrubbed--> [test/lint subprocess]
                                    |
                                    v
                              [GitHub API]  (token only in Authorization header)
```

## Threats and mitigations

| # | Threat | Mitigation |
| :--- | :--- | :--- |
| 1 | Model proposes `../../etc/passwd`, absolute paths or `C:\...`. | `normalize_relative` rejects traversal/absolute/drive/control characters; scopes are prefix-checked. |
| 2 | Model writes to `.git`, `.github/workflows`, `.cargo/config` to execute code or exfiltrate CI secrets. | Default deny-list; workflow edits require `allow_workflow_edits = true`. |
| 3 | Symlinked directory or file points outside the worktree. | Canonicalize nearest existing ancestor and require containment; reject final symlinks; `O_NOFOLLOW` writes. |
| 4 | Model embeds a real or hallucinated credential in code/PR text. | Secret scanner (GitHub/AWS/Slack/OpenAI/Google/JWT/private keys/generic assignments) rejects writes; audit and escalation text is redacted. |
| 5 | Model-authored test reads `GITHUB_TOKEN`, gateway keys, the SSH agent or git credential helpers. | Credential-like env vars and SSH agent variables are removed; global/system git config, askpass helpers and terminal prompts are disabled for test/lint subprocesses. |
| 6 | Test hangs or floods logs. | Per-command timeout, capped stdout/stderr, per-file/diff/round size limits. |
| 7 | Malicious repository hooks run on commit/push. | `--no-verify` plus `core.hooksPath=/dev/null`; GPG signing disabled. |
| 8 | Prompt injection in issue body or diff changes agent behaviour. | Task/diff text is delimited and labelled untrusted; deterministic scope/path/secret/size policies are enforced outside the model; independent reviewer audits the diff. |
| 9 | Reviewer approves a bad change. | Reviewer is advisory; Red/Green is executed locally, auto-merge is off by default, escalation posts findings for humans. |
| 10 | Gateway/GitHub redirects move a bearer token to another host. | Redirects disabled in both clients. |
| 11 | SSRF or plaintext credentials via a malicious base URL. | URL scheme/host/userinfo/query validation; non-loopback plain HTTP rejected unless explicitly allowed. |
| 12 | Oversized/malformed provider responses exhaust memory or panic. | Size caps before parsing; bounded error bodies; malformed JSON treated as a model failure. |
| 13 | Retry storm / provider outage. | Retries limited to 429/5xx, exponential backoff, `Retry-After` honoured, per-model circuit breaker. |
| 14 | Token budget abuse. | Per-task token accounting with conservative estimation when providers omit usage; circuit breaker and fallback lists. |
| 15 | Two workers write the same files. | SQLite `IMMEDIATE` transaction re-checks conflicts; in-process mutex; lease renewal; orchestrator defers conflicting tasks. |
| 16 | Lease outlives a long task. | Background renewal at half the TTL while the task runs. |
| 17 | Duplicate PRs or reviews. | `find_open_pull_request` by head/base before creation. |
| 18 | Rate-limit exhaustion. | GitHub 429/403-with-zero-quota mapped to a typed error with retry hint; pagination capped. |
| 19 | Malicious task id escapes the worktree root. | Task ids restricted to `[A-Za-z0-9_-]{1,64}`; branch names validated; worktree paths checked against the managed root. |
| 20 | Command injection through model data. | Model data never reaches `sh -c`; git arguments are passed as `argv`; only operator-configured test/lint strings use a shell. |
| 21 | Audit fraud or accidental secret logging. | Append-only JSONL, mutex-guarded writes, redaction before serialization. |
| 22 | Dependency compromise. | `Cargo.lock` committed, `cargo audit` in CI, Dependabot, `unsafe_code = "forbid"`. |

## Residual risks

1. **Arbitrary test code.** Tests are executed on the host. Environment scrubbing is not a sandbox:
   model-authored code can still read files available to the process and attempt network access.
   Use a disposable container/VM with egress filtering and no unrelated secrets mounted.
2. **Model quality.** Policy checks constrain *where* and *what* is written, not whether the logic is
   correct. Human review remains necessary for high-impact changes.
3. **TOCTOU.** A process with write access to the worktree could swap a directory for a symlink
   between resolution and creation. The window is narrow and requires concurrent local access.
4. **Supply-chain edits.** Manifests and lockfiles are not in the default deny-list (tasks may need
   dependency updates); a malicious model could add a dependency. Review the diff and pin/audit
   dependencies.
5. **Audit log integrity.** The JSONL log is append-only by convention, not cryptographically signed;
   an attacker with filesystem access can modify or delete it.
6. **Auto-merge.** When enabled, the local Red/Green and review are the only gates. Require branch
   protection and independent CI before enabling it.
7. **Git credentials.** Push uses the ambient credential helper/keyring; protect the host account and
   prefer short-lived, repository-scoped tokens.

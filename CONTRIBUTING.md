# Contributing

Thanks for helping improve `swarm-rs`.

## Development setup

```sh
rustup toolchain install stable --component rustfmt clippy
cargo build --workspace
```

## Before opening a pull request

Everything CI runs must pass locally:

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
cargo audit          # optional locally, required in CI
```

## Expectations

- **Tests are mandatory.** Behaviour changes need unit or integration tests. Security-relevant
  changes need negative tests (attack paths must be rejected).
- **No new `unwrap()`/`expect()` in production paths.** Tests may use them with the existing
  `#![allow(clippy::unwrap_used)]` test attributes.
- **Fail closed.** Invalid paths, scopes, config or responses must produce an error, never a silent
  fallback that bypasses a control.
- **No secrets.** Do not commit tokens, `.env` files, `.swarm/` state or test credentials.
- **Keep policy centralized.** Path, secret and size rules belong in `swarm-core`; do not duplicate
  weaker checks in callers.
- **Preserve testability.** Prefer trait boundaries (`ModelGateway`, `GitHubApi`, `TaskRunner`) over
  hard-wired network/git calls.
- **Document security implications** in `docs/THREAT_MODEL.md` when adding a new capability.

## Commit style

Use imperative subjects, for example:

```text
harden: reject symlinked edit targets
feat: add `swarm plan`
test: cover lease schema migration
```

## Security reports

Do not open public issues for vulnerabilities. See [SECURITY.md](SECURITY.md).

## License

By contributing you agree that your contributions are dual-licensed under MIT or Apache-2.0.

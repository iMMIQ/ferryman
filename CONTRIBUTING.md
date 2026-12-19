# Contributing to Ferryman

Thank you for your interest in contributing to Ferryman.

## Development Setup

See [docs/development.md](docs/development.md) for the full architecture overview, toolchain pins (`rust-toolchain.toml`, `.bun-version`, `.nvmrc`, `mise.toml`), and local dev loop.

If you have [`just`](https://github.com/casey/just) installed:

```bash
just setup
just check
```

## Pull Request Checklist

Before opening a PR, verify that local checks match CI:

1. **Rust checks (both feature sets)**:
   - `cargo fmt --all -- --check`
   - `cargo clippy --all-targets --locked --no-default-features -- -D warnings`
   - `cargo clippy --all-targets --locked --no-default-features --features lazycat -- -D warnings`
   - `cargo test --all-targets --locked --no-default-features`
   - `cargo test --all-targets --locked --no-default-features --features lazycat`
2. **Frontend, contract, and documentation checks**:
   - `bun run lint`
   - `bun run format:check`
   - `bun run typecheck`
   - `bun run types:check` (run `bun run types:generate` if Rust wire DTOs changed)
   - `bun run docs:check` (update `docs/cli.md`, `docs/deployment.md`, `docs/formats.md`, or `docs/packaging.md` when flags, env vars, or behavior change)
   - `bun run test:unit`
3. **Browser & supply-chain checks** (when UI, backend API, or lockfiles change):
   - `bun run test`
   - `bun run test:smoke`
   - `bun run deps:check-age` (all newly locked Cargo and Bun packages must be at least 7 days old)

## Conventions

- Record user-visible changes in [CHANGELOG.md](CHANGELOG.md); keep `README*.md` and `docs/*.md` evergreen.
- Avoid `unsafe` Rust (`unsafe_code = "forbid"` is enforced at the workspace level).
- Keep pull requests focused and include regression tests for bug fixes.

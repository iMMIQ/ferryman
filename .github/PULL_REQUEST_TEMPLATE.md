## Summary

<!-- Briefly describe what changed and why. -->

## Type of Change

- [ ] Bug fix
- [ ] New feature
- [ ] Refactor / engineering improvement
- [ ] Documentation / packaging / CI

## Verification

- [ ] `cargo fmt --all -- --check`
- [ ] `cargo clippy` (standalone + `--features lazycat`)
- [ ] `cargo test` (standalone + `--features lazycat`)
- [ ] `bun run lint` & `bun run format:check`
- [ ] `bun run types:check` & `bun run docs:check`
- [ ] `bun run test:unit` / `bun run test` / `bun run test:smoke` (if applicable)
- [ ] `bun run deps:check-age` (if `Cargo.lock` or `bun.lock` changed)

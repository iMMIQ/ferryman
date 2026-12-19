# Unified developer task runner for Ferryman (Rust + Vue/Bun + Docker).
# Install `just`: https://github.com/casey/just

set shell := ["bash", "-euo", "pipefail", "-c"]

default:
    @just --list

# Install JS dependencies from lockfile
setup:
    bun install --frozen-lockfile

# Run Rust web server in local single-user dev mode
dev-web:
    FERRYMAN_ALLOW_LOCAL_USER=true cargo run --bin ferryman-web

# Run Vite frontend dev server (proxies /api -> 127.0.0.1:8080)
dev-ui:
    bun run dev

# Auto-format both Rust and frontend/script files
fmt:
    cargo fmt --all
    bun run format

# Regenerate TypeScript API contracts from Rust DTOs
types:
    bun run types:generate

# Run all fast static checks (mirrors CI without browser/Docker)
check: check-rust check-web

# Run Rust format, clippy (standalone + lazycat + ts-export), and unit/integration tests
check-rust:
    cargo fmt --all -- --check
    cargo clippy --all-targets --locked --no-default-features -- -D warnings
    cargo clippy --all-targets --locked --no-default-features --features lazycat -- -D warnings
    cargo clippy --all-targets --locked --no-default-features --features ts-export -- -D warnings
    if command -v cargo-nextest >/dev/null 2>&1; then \
        cargo nextest run --all-targets --locked --no-default-features; \
        cargo nextest run --all-targets --locked --no-default-features --features lazycat; \
    else \
        cargo test --all-targets --locked --no-default-features; \
        cargo test --all-targets --locked --no-default-features --features lazycat; \
    fi

# Run frontend lint, format, typecheck, contract drift, doc drift, and Bun unit tests
check-web:
    bun run lint
    bun run format:check
    bun run typecheck
    bun run types:check
    bun run docs:check
    bun run test:unit

# Run supply-chain & security audits (7-day release age, bun audit, cargo-deny)
audit:
    bun run deps:check-age
    BUN_CONFIG_REGISTRY=https://registry.npmjs.org bun audit --prod --audit-level=high
    cargo deny check

# Run Playwright mocked UI regression tests
test-ui:
    bun run test

# Build ferryman-web and run real-backend Playwright smoke test
test-smoke:
    cargo build --locked --bin ferryman-web
    bun run test:smoke

# Build and smoke-test the standalone Docker image
docker-smoke tag="ferryman-web:standalone-check":
    docker build -f docker/Dockerfile --target web -t {{tag}} .
    python3 scripts/smoke-image.py web {{tag}}

# Remove local debug artifacts and stale packaged outputs
clean-artifacts:
    rm -rf target/debug dist/*.lpk

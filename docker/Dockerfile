# syntax=docker/dockerfile:1
# Standalone only. Lazycat keeps its native buildscript / embedded-image flow.
# Model inference runs on a configured external HTTP API.

FROM oven/bun:1.5.0-slim@sha256:87bb0c95059d336a4f0eeb75385e4035a6027e7323ac0d91587c2fa83e44123d AS frontend
WORKDIR /frontend
COPY package.json bun.lock bunfig.toml ./
RUN --mount=type=cache,target=/root/.bun/install/cache bun install --frozen-lockfile
COPY tsconfig.json vite.config.ts ./
COPY web ./web
RUN bun run build

# Both targets use musl binaries, independent of the runtime's glibc version.
# Cache compilation separately by architecture; unrelated frontend/docs/data
# changes never enter this stage. BuildKit prunes the unused binary target.
FROM rust:1.100.1-alpine@sha256:68c96a48cf7f805dc474b7f73379b03b79753d9894bf35d2fbdfa5c59b06e8b0 AS rust-source
RUN apk add --no-cache musl-dev gcc
WORKDIR /app
COPY .cargo .cargo
COPY Cargo.toml Cargo.lock ./
COPY crates ./crates

FROM rust-source AS web-binary
ARG TARGETARCH
RUN --mount=type=cache,id=ferryman-registry,target=/usr/local/cargo/registry,sharing=locked \
    --mount=type=cache,id=ferryman-target-${TARGETARCH},target=/app/target,sharing=locked \
    cargo build --release --locked --no-default-features -p ferryman-web --bin ferryman-web \
    && mkdir /out && cp target/release/ferryman-web /out/ferryman-web

FROM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS web
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl fonts-noto-cjk fonts-noto-core fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/* \
    && groupadd --gid 10001 ferryman \
    && useradd --uid 10001 --gid 10001 --home-dir /app --shell /usr/sbin/nologin --no-create-home ferryman \
    && install -d -o ferryman -g ferryman /app /data /documents /remotefs
COPY --from=web-binary /out/ferryman-web /usr/local/bin/ferryman-web
COPY --from=frontend /frontend/dist/web /app/web
WORKDIR /app
ENV FERRYMAN_WEB_LISTEN=0.0.0.0:8080 \
    FERRYMAN_WEB_DIR=/app/web \
    RUST_LOG=info
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8080/healthz || exit 1
USER ferryman:ferryman
ENTRYPOINT ["/usr/local/bin/ferryman-web"]

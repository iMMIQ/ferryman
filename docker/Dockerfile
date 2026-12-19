# syntax=docker/dockerfile:1
# Standalone only. Lazycat keeps its native buildscript / embedded-image flow.
# Model inference runs on a configured external HTTP API.

FROM --platform=$BUILDPLATFORM oven/bun:1.5.0-slim@sha256:87bb0c95059d336a4f0eeb75385e4035a6027e7323ac0d91587c2fa83e44123d AS frontend
WORKDIR /frontend
COPY package.json bun.lock bunfig.toml ./
RUN --mount=type=cache,target=/root/.bun/install/cache bun install --frozen-lockfile
COPY tsconfig.json vite.config.ts ./
COPY web ./web
RUN bun run build

# Stage only the exact fonts, CA bundle, and non-root directory layout needed at
# runtime. These assets are architecture-independent, so always build on host.
FROM --platform=$BUILDPLATFORM debian:bookworm-slim@sha256:8fc23199a66929a35c183c2592c022cd5a99f07fd512fc0e1b9cee4b7329fe2c AS runtime-assets
RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates fonts-noto-cjk fonts-noto-core fonts-dejavu-core \
    && rm -rf /var/lib/apt/lists/* \
    && install -d /out/etc/ssl/certs /out/app/fonts \
    && install -d -m 0755 -o 10001 -g 10001 /out/app /out/data /out/documents /out/remotefs \
    && install -d -m 1777 /out/tmp \
    && printf 'ferryman:x:10001:10001:ferryman:/app:/sbin/nologin\n' > /out/etc/passwd \
    && printf 'ferryman:x:10001:\n' > /out/etc/group \
    && cp /etc/ssl/certs/ca-certificates.crt /out/etc/ssl/certs/ca-certificates.crt \
    && cp /usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc /out/app/fonts/ \
    && for name in NotoSans NotoSansArabic NotoSansHebrew NotoSansDevanagari NotoSansThai; do \
        cp "/usr/share/fonts/truetype/noto/${name}-Regular.ttf" /out/app/fonts/; \
    done \
    && cp /usr/share/fonts/truetype/dejavu/DejaVuSans.ttf /out/app/fonts/ \
    && for pkg in fonts-noto-cjk fonts-noto-core fonts-dejavu-core; do \
        cp "/usr/share/doc/${pkg}/copyright" "/out/app/fonts/${pkg}.copyright"; \
    done

# Pre-compile third-party Rust dependencies in a dedicated layer so application
# source edits reuse compiled crates even on cold cache mounts.
FROM rust:1.100.1-alpine@sha256:68c96a48cf7f805dc474b7f73379b03b79753d9894bf35d2fbdfa5c59b06e8b0 AS rust-deps
RUN apk add --no-cache musl-dev gcc
WORKDIR /app
COPY .cargo .cargo
COPY Cargo.toml Cargo.lock ./
COPY crates/ferryman-core/Cargo.toml crates/ferryman-core/Cargo.toml
COPY crates/ferryman-cli/Cargo.toml crates/ferryman-cli/Cargo.toml
COPY crates/ferryman-web/Cargo.toml crates/ferryman-web/Cargo.toml
RUN mkdir -p crates/ferryman-core/src crates/ferryman-cli/src crates/ferryman-web/src \
    && printf '' > crates/ferryman-core/src/lib.rs \
    && printf 'fn main() {}\n' > crates/ferryman-cli/src/main.rs \
    && printf 'fn main() {}\n' > crates/ferryman-web/src/main.rs
RUN --mount=type=cache,id=ferryman-registry,target=/usr/local/cargo/registry,sharing=locked \
    cargo build --profile dist --locked --no-default-features -p ferryman-web --bin ferryman-web

FROM rust-deps AS web-binary
COPY crates ./crates
RUN --mount=type=cache,id=ferryman-registry,target=/usr/local/cargo/registry,sharing=locked \
    rm -rf target/dist/.fingerprint/ferryman* target/dist/deps/libferryman* target/dist/deps/ferryman* target/dist/ferryman-web* \
    && touch crates/ferryman-core/src/lib.rs crates/ferryman-web/src/main.rs \
    && cargo build --profile dist --locked --no-default-features -p ferryman-web --bin ferryman-web \
    && mkdir /out && cp target/dist/ferryman-web /out/ferryman-web

FROM scratch AS web
COPY --from=runtime-assets /out/ /
COPY --from=web-binary /out/ferryman-web /usr/local/bin/ferryman-web
COPY --from=frontend /frontend/dist/web /app/web
WORKDIR /app
ENV FERRYMAN_WEB_LISTEN=0.0.0.0:8080 \
    FERRYMAN_WEB_DIR=/app/web \
    SSL_CERT_FILE=/etc/ssl/certs/ca-certificates.crt \
    RUST_LOG=info
EXPOSE 8080
HEALTHCHECK --interval=30s --timeout=5s --start-period=10s --retries=3 \
    CMD ["/usr/local/bin/ferryman-web", "--healthcheck"]
USER 10001:10001
ENTRYPOINT ["/usr/local/bin/ferryman-web"]

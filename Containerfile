# syntax=docker/dockerfile:1.7
#
# Two flavours, one per final stage: `full` (the default, with the web
# panel) and `slim` (the proxy alone, a smaller binary).
#
# Local build (compiles from source):
#   podman build -t tasticsplitter:dev .
#   podman build --target slim -t tasticsplitter:dev-slim .
#
# CI build (binaries pre-compiled into artifacts/<flavour>/<arch>/, arch =
# amd64|arm64 to match Docker's TARGETARCH; buildx picks the right one per
# platform):
#   podman build --build-arg BUILDER=prebuilt [--target slim] .
#
# Either way the result is a static musl binary on top of a minimal alpine,
# with no glibc or OpenSSL runtime dependency: SQLite is bundled.

# ARG before the first FROM so it is a global build argument. Default 'builder'
# (local compile); CI passes --build-arg BUILDER=prebuilt to use artifacts/.
ARG BUILDER=builder

# Base-image versions. Defaults mirror versions.env (the single source of
# truth); CI overrides them with --build-arg.
ARG ALPINE_VERSION=3.25
ARG RUST_VERSION=1

# ── Stage 1a: compile from source (default local path) ──────────────────────

# The binary is static, so which alpine the compiler runs on does not matter:
# the rust image's own, as it lags behind alpine's releases.
FROM docker.io/rust:${RUST_VERSION}-alpine AS source

# musl-dev pulls in the C toolchain bits libsqlite3-sys needs to bundle
# SQLite; the rest of the stack is pure Rust.
RUN apk add --no-cache musl-dev

WORKDIR /app

# The commit the panel says it is built from: give it with
# --build-arg TASTICSPLITTER_COMMIT=$(git rev-parse --short HEAD), as the
# repository itself is not copied in.
ARG TASTICSPLITTER_COMMIT

COPY Cargo.toml Cargo.lock build.rs askama.toml ./
COPY protobufs ./protobufs
COPY assets ./assets
COPY src ./src

FROM source AS builder-full
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked --features panel && \
    cp target/release/tasticsplitter /usr/bin/tasticsplitter && \
    strip /usr/bin/tasticsplitter

FROM source AS builder-slim
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/app/target \
    cargo build --release --locked && \
    cp target/release/tasticsplitter /usr/bin/tasticsplitter && \
    strip /usr/bin/tasticsplitter

# ── Stage 1b: pre-built binaries injected from CI (artifacts/ in context) ────

# TARGETARCH (amd64/arm64) is set automatically by buildx per target platform;
# re-declare it here to use it in COPY. The artifacts/<flavour>/<arch>/ layout
# is produced by the release.yml build matrix.
FROM scratch AS prebuilt-full
ARG TARGETARCH
COPY --chmod=0755 artifacts/full/${TARGETARCH}/tasticsplitter /usr/bin/tasticsplitter

FROM scratch AS prebuilt-slim
ARG TARGETARCH
COPY --chmod=0755 artifacts/slim/${TARGETARCH}/tasticsplitter /usr/bin/tasticsplitter

# ── Stage 1c: indirection — 'builder' or 'prebuilt' via build arg ───────────

FROM ${BUILDER}-full AS bins-full
FROM ${BUILDER}-slim AS bins-slim

# ── Stage 2: runtime ────────────────────────────────────────────────────────

FROM docker.io/alpine:${ALPINE_VERSION} AS runtime

RUN addgroup -S -g 10001 tasticsplitter && \
    adduser -S -G tasticsplitter -u 10001 tasticsplitter && \
    mkdir -p /etc/tasticsplitter /var/lib/tasticsplitter && \
    chown -R tasticsplitter:tasticsplitter /var/lib/tasticsplitter

USER tasticsplitter
WORKDIR /var/lib/tasticsplitter

EXPOSE 4403

ENV TASTICSPLITTER_DATA_DIR=/var/lib/tasticsplitter

ENTRYPOINT ["/usr/bin/tasticsplitter"]

# ── Stage 3: the two flavours ───────────────────────────────────────────────

FROM runtime AS slim
COPY --from=bins-slim /usr/bin/tasticsplitter /usr/bin/tasticsplitter

# Last, so a build with no --target is this one. The panel listens on every
# address of the container: it is only reached where its port is published
# (TASTICSPLITTER_NO_PANEL=true turns it off).
FROM runtime AS full
COPY --from=bins-full /usr/bin/tasticsplitter /usr/bin/tasticsplitter
ENV TASTICSPLITTER_PANEL_LISTEN=0.0.0.0:4480
EXPOSE 4480

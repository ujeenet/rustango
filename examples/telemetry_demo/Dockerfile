# syntax=docker/dockerfile:1.7
# Build from the repo root: the app uses the crates beside it.
#   docker build -f examples/telemetry_demo/Dockerfile .
FROM rust:1.94-bookworm AS builder
# The image's own toolchain, not rust-toolchain.toml's `stable`.
ENV RUSTUP_TOOLCHAIN=$RUST_VERSION CARGO_INCREMENTAL=0
WORKDIR /src
COPY . .
WORKDIR /src/examples/telemetry_demo
# The caches make a second build short. They are gone after this step, so the
# program is copied out of them here.
RUN --mount=type=cache,id=rustango-telemetry-demo-registry,target=/usr/local/cargo/registry \
    --mount=type=cache,id=rustango-telemetry-demo-target,target=/build \
    CARGO_TARGET_DIR=/build cargo build --locked --release \
 && cp /build/release/telemetry_demo /telemetry_demo

# Same Debian release as the builder: the binary links the builder's glibc.
FROM debian:bookworm-slim
RUN apt-get update \
 && apt-get install -y --no-install-recommends ca-certificates curl \
 && rm -rf /var/lib/apt/lists/*
COPY --from=builder /telemetry_demo /usr/local/bin/telemetry_demo
COPY examples/telemetry_demo/config /app/config
COPY examples/telemetry_demo/migrations /app/migrations
COPY examples/telemetry_demo/templates /app/templates
RUN useradd --uid 10001 --create-home app && chown -R 10001 /app
USER 10001
WORKDIR /app
EXPOSE 8080
HEALTHCHECK --interval=5s --timeout=3s --start-period=20s --retries=12 \
  CMD curl -fsS http://127.0.0.1:8080/health || exit 1
CMD ["telemetry_demo"]

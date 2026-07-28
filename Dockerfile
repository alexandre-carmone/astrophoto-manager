# syntax=docker/dockerfile:1

# ---------------------------------------------------------------------------
# Stage 1 — build the WASM frontend and the native server.
#
# Both halves need the full Rust toolchain, so they share one builder. The
# runtime image below keeps only the binary and Trunk's dist/ output.
# ---------------------------------------------------------------------------
FROM rust:1.88-bookworm AS builder

ARG TARGETARCH
ARG TRUNK_VERSION=0.21.7
ARG TAILWIND_VERSION=3.4.17

WORKDIR /src

# Trunk and the Tailwind standalone binary are fetched as prebuilt releases;
# `cargo install trunk` from source adds ~10 minutes to every cold build. The
# cargo path stays as a fallback in case the release asset is unavailable.
RUN set -eux; \
    case "${TARGETARCH}" in \
      amd64) trunk_arch=x86_64-unknown-linux-gnu; tw_arch=linux-x64 ;; \
      arm64) trunk_arch=aarch64-unknown-linux-gnu; tw_arch=linux-arm64 ;; \
      *) echo "unsupported arch: ${TARGETARCH}" >&2; exit 1 ;; \
    esac; \
    if ! curl -sSfL "https://github.com/trunk-rs/trunk/releases/download/v${TRUNK_VERSION}/trunk-${trunk_arch}.tar.gz" \
         | tar -xz -C /usr/local/bin trunk; then \
      echo "prebuilt trunk unavailable, building from source"; \
      cargo install --locked trunk; \
    fi; \
    trunk --version; \
    mkdir -p /src/astro-web/bin; \
    curl -sSfL -o /src/astro-web/bin/tailwindcss \
      "https://github.com/tailwindlabs/tailwindcss/releases/download/v${TAILWIND_VERSION}/tailwindcss-${tw_arch}"; \
    chmod +x /src/astro-web/bin/tailwindcss; \
    rustup target add wasm32-unknown-unknown

COPY . .

# BuildKit cache mounts keep the registry and target/ warm between builds. The
# artifacts are copied out of the cache before it is unmounted, since anything
# left inside a cache mount is invisible to later stages.
RUN --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target,sharing=locked \
    set -eux; \
    cd /src/astro-web && trunk build --release; \
    cd /src && cargo build --release -p astro-server; \
    mkdir -p /out; \
    cp /src/target/release/astro-server /out/astro-server

# ---------------------------------------------------------------------------
# Stage 2 — runtime. Nothing but glibc, the binary and the static bundle.
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS runtime

RUN apt-get update \
    && apt-get install -y --no-install-recommends ca-certificates curl \
    && rm -rf /var/lib/apt/lists/*

# Fixed uid/gid so a NAS admin can chown the library volume to a known owner.
# Override at run time with `user:` in compose if the share needs a different one.
RUN groupadd --gid 1000 astro \
    && useradd --uid 1000 --gid 1000 --create-home --shell /usr/sbin/nologin astro

WORKDIR /app
COPY --from=builder /out/astro-server /app/astro-server
COPY --from=builder /src/astro-web/dist /app/dist

ENV ASTRO_HTTP_ADDR=0.0.0.0:8090 \
    ASTRO_LIBRARY_ROOT=/library \
    ASTRO_DIST_DIR=/app/dist \
    RUST_LOG=astro_server=info,tower_http=warn

RUN mkdir -p /library && chown -R astro:astro /library /app
VOLUME ["/library"]
EXPOSE 8090
USER astro

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8090/api/health || exit 1

ENTRYPOINT ["/app/astro-server"]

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
# Stage 1b — the ASTAP plate solver and a star index.
#
# Neither is in the Debian repositories, so both are fetched here. Its own stage
# so a slow or failing download cannot invalidate the Rust build cache.
#
# A failure is deliberately non-fatal. The server probes for the binary at
# startup and skips solving when it is absent, which costs you solver-derived
# coordinates and nothing else — header coordinates and field identification
# work regardless. An image that cannot be built during someone else's outage
# would be the worse failure.
#
# d05 (~100 MB packed, ~107 MB on disk) is the default because it is the
# smallest database that still solves ordinary deep-sky fields: measured against
# d50 on synthetic Tycho-2 fields from 3 degrees down to 0.4, it produced
# identical solutions in the same time. d50 is 900 MB packed and 1.8 GB
# unpacked, and h17/h18 are larger still — none of them belong in an image a NAS
# re-pulls on every tag. Mount one instead and point ASTRO_ASTAP_INDEX_DIR at
# it (see docker-compose.yml), or rebuild with --build-arg ASTAP_INDEX=d50.
# ---------------------------------------------------------------------------
FROM debian:bookworm-slim AS astap

ARG TARGETARCH
ARG ASTAP_INDEX=d05
ARG ASTAP_BASE=https://sourceforge.net/projects/astap-program/files

RUN apt-get update \
    && apt-get install -y --no-install-recommends curl unzip ca-certificates \
    && rm -rf /var/lib/apt/lists/*

RUN set -eux; \
    mkdir -p /opt/astap; \
    case "${TARGETARCH}" in \
      amd64) arch=amd64 ;; \
      arm64) arch=aarch64 ;; \
      arm)   arch=armhf ;; \
      *) echo "no ASTAP build for ${TARGETARCH}; continuing without it" >&2; arch= ;; \
    esac; \
    if [ -n "${arch}" ]; then \
      ( curl -sSfL --retry 3 -o /tmp/astap.zip \
          "${ASTAP_BASE}/linux_installer/astap_command-line_version_Linux_${arch}.zip/download" \
        && unzip -j -o /tmp/astap.zip -d /opt/astap \
        && chmod +x /opt/astap/astap_cli \
        && curl -sSfL --retry 3 -o /tmp/index.zip \
          "${ASTAP_BASE}/star_databases/${ASTAP_INDEX}_star_database.zip/download" \
        && unzip -o /tmp/index.zip -d /opt/astap \
        && /opt/astap/astap_cli | head -1 ) \
      || echo "ASTAP unavailable; the image will run without plate solving" >&2; \
    fi; \
    rm -f /tmp/astap.zip /tmp/index.zip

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
COPY --from=astap /opt/astap /opt/astap

ENV ASTRO_HTTP_ADDR=0.0.0.0:8090 \
    ASTRO_LIBRARY_ROOT=/library \
    ASTRO_DIST_DIR=/app/dist \
    ASTRO_ASTAP_BIN=/opt/astap/astap_cli \
    ASTRO_ASTAP_INDEX_DIR=/opt/astap \
    RUST_LOG=astro_server=info,tower_http=warn

RUN mkdir -p /library && chown -R astro:astro /library /app
VOLUME ["/library"]
EXPOSE 8090
USER astro

HEALTHCHECK --interval=30s --timeout=5s --start-period=20s --retries=3 \
    CMD curl -fsS http://127.0.0.1:8090/api/health || exit 1

ENTRYPOINT ["/app/astro-server"]

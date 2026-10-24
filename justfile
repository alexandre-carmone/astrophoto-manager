set shell := ["bash", "-cu"]

default: run

# Install the toolchain bits needed to build astro. Assumes rustup/cargo exist.
install: setup-tailwind
    rustup target add wasm32-unknown-unknown
    cargo install --locked trunk

# Rebuild the WASM frontend (release) and the server, then run the server.
run: build
    ./target/release/astro-server

build: build-wasm build-server

build-wasm: ensure-trunk
    cd astro-web && trunk build --release

build-server:
    cargo build --release -p astro-server

# Fast typecheck (no codegen) across all three crates.
check:
    cargo check -p astro-core
    cargo check -p astro-server
    cargo check -p astro-web --target wasm32-unknown-unknown

test:
    cargo test -p astro-core
    cargo test -p astro-server
    # astro-web's logic (formatting, the field views) is host-testable; only the
    # Leptos rendering needs wasm, and that is what `just check` covers.
    cargo test -p astro-web --target {{ arch() }}-unknown-linux-gnu

# Dev loop: `just dev-wasm` in one terminal, `just dev-server` in another.
dev-wasm: ensure-trunk
    cd astro-web && trunk watch

dev-server:
    cargo run -p astro-server -- --dist-dir astro-web/dist

ensure-trunk:
    if ! command -v trunk >/dev/null 2>&1; then \
        if [ -x "$HOME/.cargo/bin/trunk" ]; then \
            echo "trunk found in ~/.cargo/bin but not on PATH; add it to your shell rc:"; \
            echo '  export PATH="$HOME/.cargo/bin:$PATH"'; \
            exit 1; \
        else \
            echo "trunk not found; installing via cargo..."; \
            cargo install --locked trunk; \
        fi; \
    fi

clean:
    cargo clean
    rm -rf astro-web/dist

# Download ASTAP and the d05 star database for local development, mirroring what
# the Docker image bakes in. Pass index="d50" for a deeper one (1.8 GB). Point ASTRO_ASTAP_BIN/ASTRO_ASTAP_INDEX_DIR at the
# result, or export them from your shell rc.
astap-dev dir="~/astap" index="d05":
    mkdir -p {{dir}}
    base=https://sourceforge.net/projects/astap-program/files; \
    case "$(uname -m)" in \
      x86_64)        arch=amd64 ;; \
      aarch64|arm64) arch=aarch64 ;; \
      armv7l)        arch=armhf ;; \
      *) echo "no ASTAP build for $(uname -m)"; exit 1 ;; \
    esac; \
    curl -sSfL -o /tmp/astap.zip \
      "$base/linux_installer/astap_command-line_version_Linux_$arch.zip/download"; \
    unzip -j -o /tmp/astap.zip -d {{dir}}; \
    chmod +x {{dir}}/astap_cli; \
    curl -sSfL -o /tmp/index.zip \
      "$base/star_databases/{{index}}_star_database.zip/download"; \
    unzip -o /tmp/index.zip -d {{dir}}; \
    rm -f /tmp/astap.zip /tmp/index.zip; \
    {{dir}}/astap_cli | head -1
    @echo "Now: export ASTRO_ASTAP_BIN={{dir}}/astap_cli ASTRO_ASTAP_INDEX_DIR={{dir}}"

# Regenerate the bundled deep-sky catalogue from OpenNGC and VizieR.
# The output is committed, so this is only run when refreshing the data —
# builds and tests never touch the network. Bump catalog::CATALOG_VERSION after.
dso-catalog cache="/tmp/dso-build":
    python3 scripts/build_dso_catalog.py {{cache}}

# Delete the library database. Does NOT touch imported FITS files.
# Also the way out when the server refuses a database whose 0001 migration has
# since been edited. A library from before the calibrated-lights rework needs
# data/ and thumbs/ moved aside too — the server's refusal says so.
db-reset library_root="./library":
    rm -f {{library_root}}/library.db {{library_root}}/library.db-wal {{library_root}}/library.db-shm
    @echo "Dropped {{library_root}}/library.db — it will be recreated on next start."

# Download the Tailwind v3 standalone binary for the host arch (re-run to upgrade).
setup-tailwind:
    mkdir -p astro-web/bin
    case "$(uname -m)" in \
      x86_64)        tw=tailwindcss-linux-x64 ;; \
      aarch64|arm64) tw=tailwindcss-linux-arm64 ;; \
      *) echo "unsupported arch: $(uname -m)"; exit 1 ;; \
    esac; \
    curl -sLo astro-web/bin/tailwindcss \
      "https://github.com/tailwindlabs/tailwindcss/releases/download/v3.4.17/$tw"
    chmod +x astro-web/bin/tailwindcss

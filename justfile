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

# Delete the library database. Does NOT touch imported FITS files.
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

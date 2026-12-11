#!/bin/sh
# Builds the Rust/Tauri TermClaw for Linux (run on a Linux machine).
#
#   ./build-linux.sh          .deb (release/)
#   ./build-linux.sh test     run the Rust unit tests, then build the .deb
#
# Build dependencies (Debian/Ubuntu):
#   sudo apt install build-essential pkg-config curl wget file libwebkit2gtk-4.1-dev libgtk-3-dev \
#     libayatana-appindicator3-dev librsvg2-dev libssl-dev libxdo-dev
set -e
cd "$(dirname "$0")"

[ "$(uname -s)" = "Linux" ] || { echo "Linux packages must be built on Linux."; exit 1; }
command -v npm >/dev/null 2>&1 || { echo "npm not found. Install Node.js 22 or newer."; exit 1; }
command -v cargo >/dev/null 2>&1 || { echo "cargo not found. Install Rust from https://rustup.rs"; exit 1; }
command -v pkg-config >/dev/null 2>&1 && pkg-config --exists webkit2gtk-4.1 gtk+-3.0 ayatana-appindicator3-0.1 librsvg-2.0 openssl || {
  echo "Missing system libraries. Install them with:"
  echo "  sudo apt install build-essential pkg-config curl wget file libwebkit2gtk-4.1-dev libgtk-3-dev \\"
  echo "    libayatana-appindicator3-dev librsvg2-dev libssl-dev libxdo-dev"
  exit 1
}
cargo tauri --version >/dev/null 2>&1 || { echo "Installing the Tauri CLI..."; cargo install tauri-cli --version "^2" --locked; }

# node_modules may come from another OS (shared folder, copied checkout): esbuild needs its native
# binary for this platform, so reinstall when it does not start.
if [ ! -d node_modules ] || ! node -e "require('esbuild').transformSync('')" >/dev/null 2>&1; then
  echo "Installing dependencies for this platform..."
  npm install
fi

# Version from version.txt into package.json and termclaw-rs/Cargo.toml
node scripts/version.js
VERSION="$(tr -d '[:space:]' < version.txt)"

echo "Building renderer..."
node scripts/build-renderer.js

cd termclaw-rs
if [ "$1" = "test" ]; then
  echo "Running unit tests..."
  cargo test --workspace
fi

# The stdio MCP bridge ships next to the app binary (Tauri externalBin wants a target-triple suffix).
TRIPLE="$(rustc -vV | sed -n 's/^host: //p')"
cargo build --release -p termclaw-mcp-stdio
mkdir -p crates/termclaw-app/binaries
cp target/release/termclaw-mcp-stdio "crates/termclaw-app/binaries/termclaw-mcp-stdio-$TRIPLE"

# The Tauri CLI checks that frontendDist exists before build.rs generates it.
mkdir -p crates/termclaw-app/frontend
( cd crates/termclaw-app && cargo tauri build --bundles deb )

OUT=../release
mkdir -p "$OUT"
rm -f "$OUT"/*.deb
for f in target/release/bundle/deb/*.deb; do
  cp "$f" "$OUT/"
done

echo
echo "Done. Output in $(cd "$OUT" && pwd)"
ls -l "$OUT"/*.deb
echo "Install with: sudo apt install ./release/$(basename "$(ls "$OUT"/*.deb | head -1)")"

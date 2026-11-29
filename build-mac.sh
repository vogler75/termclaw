#!/bin/sh
# Builds the Rust/Tauri TermClaw for macOS (run on a Mac).
#
#   ./build-mac.sh          .app + .dmg + .app.zip (release/)
#   ./build-mac.sh dir      only the .app, fastest
#   ./build-mac.sh test     run the Rust unit tests, then build everything
#
set -e
cd "$(dirname "$0")"

[ "$(uname -s)" = "Darwin" ] || { echo "macOS packages must be built on a Mac."; exit 1; }
command -v npm >/dev/null 2>&1 || { echo "npm not found. Install Node.js 22 or newer."; exit 1; }
command -v cargo >/dev/null 2>&1 || { echo "cargo not found. Install Rust from https://rustup.rs"; exit 1; }
cargo tauri --version >/dev/null 2>&1 || { echo "Installing the Tauri CLI..."; cargo install tauri-cli --version "^2" --locked; }

if [ ! -d node_modules ]; then
  echo "Installing dependencies..."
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

# signingIdentity "-" (tauri.conf.json) = ad-hoc signature: no certificate needed, not notarized.
if [ "$1" = "dir" ]; then
  BUNDLES=app
else
  BUNDLES=app,dmg
fi
# The Tauri CLI checks that frontendDist exists before build.rs generates it.
mkdir -p crates/termclaw-app/frontend
( cd crates/termclaw-app && cargo tauri build --bundles "$BUNDLES" )

OUT=../release
rm -rf "$OUT" && mkdir -p "$OUT"
BUNDLE_DIR=target/release/bundle
cp -R "$BUNDLE_DIR/macos/TermClaw.app" "$OUT/"
if [ "$1" != "dir" ]; then
  cp "$BUNDLE_DIR"/dmg/*.dmg "$OUT/TermClaw-$VERSION-arm64.dmg"
  ditto -c -k --sequesterRsrc --keepParent "$BUNDLE_DIR/macos/TermClaw.app" "$OUT/TermClaw-$VERSION-arm64-mac.zip"
fi

echo
echo "Done. Output in $(cd "$OUT" && pwd)"
echo "Not notarized: after copying the app to Applications run once"
echo "  xattr -dr com.apple.quarantine \"/Applications/TermClaw.app\""

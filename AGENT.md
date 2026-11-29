# Notes for coding agents working on this repository

## CI on GitHub

- Do **not** trigger GitHub Actions (no `gh workflow run`, no re-runs, no re-enabling push/PR triggers).
- `.github/workflows/build.yml` (Rust build: tests, E2E, `build-win.bat` / `build-mac.sh`, release-binary smoke test) runs only on manual dispatch (`workflow_dispatch`). The maintainer starts it by hand once the app has reached a stable state.
- `.github/workflows/release.yml` runs when a version tag `v*` is pushed. Only the maintainer creates and pushes version tags; agents never push tags.
- The version lives in `version.txt`; change it only with `node scripts/version.js <x.y.z>` (also updates `package.json`, `package-lock.json` and `termclaw-rs/Cargo.toml`). `release.ps1` publishes a release and is run by the maintainer only.
- Verify changes locally instead: `npm test` (renderer tests + `cargo test --workspace`), `cargo clippy --workspace` in `termclaw-rs`, and `npm run e2e` (Playwright drives the `termclawd` Web UI; see README for the optional `TERMCLAW_E2E_SSH`, `TERMCLAW_E2E_WSL` and `TERMCLAW_E2E_OPENCODE` targets).

## Project basics

- Rust app (Tauri 2) in `termclaw-rs/`: `termclaw-core` (store, secrets, sessions, API dispatcher, Web UI server), feature crates (`termclaw-git`, `-docker`, `-monitor`, `-files`, `-hosts`, `-mcp`, `-agent`, `-opencode`, `-schedules`, `-coding-agents`), wired up in `termclaw-modules`; `termclaw-app` is the desktop shell, `termclawd` the headless daemon, `termclaw-mcp-stdio` the stdio MCP bridge.
- Renderer in `src/renderer` (bundled by `scripts/build-renderer.js` into `dist/`, embedded by `termclaw-app/build.rs`; the Tauri bridge is `termclaw-app/bridge/tauri-bridge.js`).
- Coding agent adapters: `termclaw-rs/crates/termclaw-coding-agents` (one adapter per agent on a shared interface, plus the deploy runner). Local Windows projects use PowerShell, everything else `sh`, so test both paths.
- UI texts are English.

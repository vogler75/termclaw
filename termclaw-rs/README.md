# TermClaw Rust Conversion (`termclaw-rs`)

**Status:** Implemented. Phases 0–6 are done; the Electron app has been removed and this workspace is TermClaw (see the status note under Phase 6 in `CONVERSION-PLAN.md` for what is still open). The documents below are the original analysis and plan (baseline: TermClaw `v0.5.2`) and are kept for reference.

## Executive Summary

1. **Is conversion possible?** **Yes**, pending the Phase 0 spike. An audit of all 30 backend modules (`src/main`, 10,115 lines) and `bin/termclaw-mcp-stdio.js` (30 lines) shows **only 5 non-stdlib runtime dependencies**: `electron` (3 files), `node-pty` (1 file), `@xterm/headless` + `@xterm/addon-serialize` (1 file), and `@modelcontextprotocol/sdk` + `zod` (2 files). Nothing in the backend relies on V8 or Node-exclusive behavior; three renderer behaviours do rely on Electron (file paths on drop/paste, `webContents.paste()`, Chromium clipboard rules).
2. **Best language choice:** **Rust** (with **Tauri 2** for the desktop shell and a **GUI-independent `termclaw-core` library**), keeping the existing `src/renderer` HTML/CSS/vanilla-JS/`xterm.js` frontend with small changes to drop, paste and clipboard handling.
3. **Why Rust beats Go for TermClaw:** The three highest-risk subsystems of TermClaw — **Windows ConPTY** (`portable-pty`), **headless VT100 terminal emulation with scrollback/serialization/bracketed-paste** (`vt100` / `alacritty_terminal`), and **cross-platform desktop shell with system tray, dialogs, notifications, single-instance lock, and native file drag-drop** (**Tauri 2**) — have decisively stronger, production-proven libraries in Rust than in Go.
4. **Why keep `src/renderer`:** The renderer is 8,527 lines of framework-free DOM + `xterm.js` and is **already shared** with the built-in Web UI server (`src/main/web.js`, added in `v0.5.1`). Rewriting the UI natively (egui/iced/gpui or Fyne/Gio) would roughly triple the project size, lose `xterm.js`'s mature terminal/IME/Unicode/selection engine, and break browser Web UI parity.
5. **Bonus architectural unlock:** Separating `termclaw-core` from the Tauri 2 shell allows a core-only `termclawd` binary as a **true zero-GUI daemon** (the desktop binary's `--headless` still links the WebView), collapses the MCP stdio bridge into a tiny native subcommand (`termclaw mcp-stdio`), and lets a ported Playwright E2E suite run against the Web UI server in standard Chromium.

## Open Questions Phase 0 Must Answer

1. **Windows `enc:` format:** expected to be AES-256-GCM with a DPAPI-wrapped key in `Local State`, not per-value DPAPI. Decrypt a real fixture.
2. **Drag-and-drop on Windows:** native file-drop paths and HTML5 drag-reordering must work in the same build, or a fallback is chosen.
3. **VT crate:** `vt100` resize/reflow behaviour versus `@xterm/headless`, as seen by MCP `read_output` and the reattach snapshot.
4. **`session:data` transport:** Tauri `Channel` versus events, with UTF-8 chunk-boundary handling.
5. **macOS Keychain prompts** with ad-hoc signing: once, or on every update.

Effort: about 7–8 weeks nominal, 10–12 realistic (see `CONVERSION-PLAN.md` section 5).

## Documents in This Directory

| Document | Purpose |
|---|---|
| [FEASIBILITY-AND-LANGUAGE-CHOICE.md](./FEASIBILITY-AND-LANGUAGE-CHOICE.md) | Full v0.5.2 codebase & dependency audit, subsystem-by-subsystem feasibility, detailed Rust vs Go comparison matrix, and architectural trade-offs |
| [CONVERSION-PLAN.md](./CONVERSION-PLAN.md) | Phased engineering roadmap (Phase 0 spike through Phase 6 cutover), Cargo workspace layout, crate selections, `safeStorage` migration, WKWebView/ConPTY risk mitigations, and E2E/CI/packaging plan |
| [MODULE-AND-IPC-MAP.md](./MODULE-AND-IPC-MAP.md) | Exact 1:1 mapping of all 30 backend JS modules and 14 unit test suites to Rust modules, plus the complete inventory of all 140 IPC API methods and 29 event channels |

## Baseline Inventory (`v0.5.2`)

| Area | Files | Lines | Conversion Action |
|---|---:|---:|---|
| `src/main/**` (Electron main process) | 30 | 10,115 | Rewrite in Rust (`termclaw-core` + `termclaw-app`) |
| `bin/termclaw-mcp-stdio.js` | 1 | 30 | Replace with native Rust subcommand/binary |
| `src/renderer/**` (vanilla DOM + `xterm.js`) | 17 | 8,527 | **Keep** (+ `tauri-bridge.js`, small drop/paste/clipboard changes) |
| `test/**` (unit tests, `node:test`) | 15 | 2,382 | Port to Rust `cargo test` golden & integration tests |
| `test-e2e/**` (Playwright `_electron`) | 4 | 1,546 | Port to Playwright Chromium against `--web` (94 in-process call sites) + packaged smoke test |
| **IPC Contract** | — | — | **140** `call()` methods, **29** `on()` events, `pathForFile` |

> Note: An earlier high-level proposal exists in [`../docs/PORT-PLAN.md`](../docs/PORT-PLAN.md) written against `v0.4.2`. This directory supersedes it with a complete `v0.5.2` analysis covering the subsystems added since then (Web UI server, system tray & background/headless mode, Docker volume browser, Host Monitor, Git/PR client, opt-in File Viewer/Editor, Scheduled Prompts + Cron, SSH Askpass password auth, standalone Host shells, and 140 IPC methods).

## Local Toolchain Check

Both toolchains are already present in the current development environment:
- Rust: `rustc 1.92.0`, `cargo 1.92.0`
- Go: `go 1.27.4`
- Node (still used only at build time for `esbuild` bundling of `src/renderer`): `node v26.13.1`

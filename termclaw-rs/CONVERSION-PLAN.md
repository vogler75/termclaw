# TermClaw JavaScript → Rust Conversion Plan

Target architecture: **Cargo workspace (`termclaw-core` + `termclaw-app` on Tauri 2 + `termclawd` + `termclaw-mcp-stdio`)**, keeping `src/renderer/` with small, listed changes (see section 4, items 2 and 3).

> Revised after a review against the `v0.5.2` source. Points marked **(verify)** rest on recollection of library/Chromium behaviour and must be confirmed in Phase 0 before they are relied on.

---

## 1. Target Architecture & Workspace Layout

Separating the headless core from the Tauri 2 desktop shell keeps the codebase clean and testable via `cargo test` without a GUI. A zero-GUI server needs its **own binary** (`termclawd`) that links only `termclaw-core`: `termclaw-app --headless` skips creating a window at runtime, but the executable still links the system WebView (on Linux it will not start without WebKitGTK installed).

```text
termclaw/
├── src/renderer/                  # KEPT (8,527 LOC vanilla DOM + xterm.js); small drop/paste/clipboard changes
├── scripts/build-renderer.js      # Bundles src/renderer -> dist/ (bridge bundling dropped)
├── version.txt                    # Single source of truth for version (read by build.rs & tauri.conf.json)
├── build/                         # Icons (icon.png, icon.ico, icon.icns)
└── termclaw-rs/                   # Rust workspace (the app since the Phase 6 cutover)
    ├── Cargo.toml                 # Workspace manifest
    ├── crates/
    │   ├── termclaw-core/         # Pure Rust backend (ZERO GUI/Tauri dependencies)
    │   │   ├── Cargo.toml
    │   │   └── src/
    │   │       ├── lib.rs         # AppCore orchestration + HostPlatform trait
    │   │       ├── api.rs         # 140-method JSON RPC dispatcher (shared by Tauri IPC & WebServer)
    │   │       ├── events.rs      # Broadcast event bus (29 channels + 8ms session:data batching)
    │   │       ├── store.rs       # config.json atomic persistence, normalization, secret stripping
    │   │       ├── secrets.rs     # Native encryption (enc2:) + legacy Electron safeStorage reader (enc:)
    │   │       ├── audit.rs       # In-memory ring + JSONL audit.log
    │   │       ├── askpass.rs     # SSH_ASKPASS helper script installer (.cmd / .sh)
    │   │       ├── connect.rs     # Spawn specs: local shells, WSL, SSH, tmux, X11, Windows PowerShell
    │   │       ├── terminal.rs    # Headless VT100 mirror (scrollback, serialize, OSC 7, DEC ?2004, BEL)
    │   │       ├── sessions/
    │   │       │   ├── mod.rs     # SessionManager, BaseSession, ordering, persistence, idle ticker
    │   │       │   ├── pty.rs     # TerminalSession via portable-pty + auto-reconnect + password fill
    │   │       │   ├── agent.rs   # OpenCode v2 HTTP/SSE AgentSession
    │   │       │   └── acp.rs     # ACP JSON-RPC 2.0 stdio AcpSession
    │   │       ├── opencode.rs    # OpenCodeClient (REST + SSE) + LocalOpenCodeServer + binary discovery
    │   │       ├── orchestrators.rs
    │   │       ├── cron.rs        # 5-field local-time cron parser + nextRun + human describer
    │   │       ├── schedules.rs   # ScheduleManager + precheck + bracketed-paste terminalText
    │   │       ├── hosts.rs       # HostMonitor (TCP check, ssh -G, remote tmux count, findFree)
    │   │       ├── forwards.rs    # ForwardManager (ssh -N -L lifecycle)
    │   │       ├── files.rs       # LocalFiles, RemoteFiles (cat/tar), DockerVolumeFiles, image paste
    │   │       ├── docker.rs      # HTTP/1.1 keep-alive over `docker system dial-stdio` + 8B frame decoder
    │   │       ├── monitor.rs     # Linux /proc remote sampler + rate & process calculations
    │   │       ├── git.rs         # Multi-repo scanner, batched POSIX / local Win git, PR/MR status
    │   │       ├── mcp/
    │   │       │   ├── mod.rs     # Streamable HTTP /mcp server (12 tools, status resource, subscriptions)
    │   │       │   ├── oauth.rs   # Built-in OAuth 2.1 AS (RFC 9728/8414/7591/CIMD/PKCE)
    │   │       │   └── oauth_external.rs # External OIDC/JWKS JWT validator (RS/PS/ES/EdDSA)
    │   │       ├── coding_agents/
    │   │       │   ├── mod.rs     # CodingAgent trait, JSONC parser, JSON & TOML block mergers
    │   │       │   ├── registry.rs# 8 agent adapters (claude, codex, opencode, agy, copilot, pi, cursor, qwen)
    │   │       │   ├── target.rs  # POSIX & PowerShell stdin script runner + @@TERMCLAW section parser
    │   │       │   ├── deploy.rs  # 2-round-trip detect/plan/write deploy runner
    │   │       │   ├── skills.rs  # SkillsRepo + Git source sync
    │   │       │   └── apm.rs     # APM package reference validation & deploy commands
    │   │       └── web.rs         # Axum HTTP + SSE Web UI server (serves embedded/disk dist/)
    │   ├── termclaw-mcp-stdio/    # Tiny standalone binary (or subcommand) replacing bin/termclaw-mcp-stdio.js
    │   │   ├── Cargo.toml
    │   │   └── src/main.rs
    │   ├── termclawd/             # Core-only server binary (Web UI + MCP, no Tauri/WebView linkage)
    │   │   ├── Cargo.toml
    │   │   └── src/main.rs
    │   └── termclaw-app/          # Tauri 2 desktop shell + CLI entry point (--headless = no window, WebView still linked)
    │       ├── Cargo.toml
    │       ├── build.rs           # Sync version from ../version.txt
    │       ├── tauri.conf.json
    │       ├── capabilities/default.json
    │       ├── bridge/tauri-bridge.js # ~70-line drop-in window.termclaw adapter for Tauri IPC
    │       └── src/
    │           ├── main.rs        # CLI flags (--headless, --web, --web-port, --web-bind, mcp-stdio)
    │           ├── platform.rs    # TauriPlatform implementing HostPlatform (dialogs, tray, notif, clip, opener)
    │           ├── tray.rs        # Dynamic TrayIconBuilder + context menu matching syncTray()
    │           ├── menu.rs        # Native app menu (File, Edit, View, Window — critical for macOS Cmd+C/V)
    │           └── ipc.rs         # Single `api_call(method, args)` command + event emitter
    └── tests/                     # Cross-crate integration tests & golden fixtures
```

### The `HostPlatform` Trait Boundary

All Electron-specific side effects live behind one small async trait in `termclaw-core`:

```rust
#[async_trait::async_trait]
pub trait HostPlatform: Send + Sync {
    fn open_external(&self, url: &str) -> Result<()>;
    fn open_path(&self, path: &Path) -> Result<()>;
    fn show_in_folder(&self, path: &Path) -> Result<()>;
    fn copy_text(&self, text: &str) -> Result<()>;
    fn trigger_paste(&self) -> Result<()>;
    async fn save_dialog(&self, default_name: &str, ext: &str) -> Result<Option<PathBuf>>;
    async fn open_file_dialog(&self, multi: bool, ext: Option<&str>) -> Result<Vec<PathBuf>>;
    async fn open_dir_dialog(&self, title: &str, default_dir: Option<&Path>) -> Result<Option<PathBuf>>;
    fn notify(&self, title: &str, body: &str, action: Option<NotifyAction>);
    fn request_attention(&self);
    fn sync_tray(&self);
    fn is_session_focused(&self, session_id: &str) -> bool;
}
```

- **Desktop mode (`termclaw-app`)**: implements `HostPlatform` via Tauri 2 APIs & plugins.
- **Headless / Web mode (`--headless --web`)** and **Unit / E2E tests**: implements `HeadlessPlatform` (logs notifications into `notification_log`, returns clear errors for desktop-only native dialogs just like web mode, no GUI runtime initialized at all!).

---

## 2. Recommended Rust Crate Stack

| Need | Primary Crate(s) | Notes |
|---|---|---|
| Async runtime | `tokio` (full) | Processes, timers, TCP, pipes, broadcast channels, cancellation (`tokio-util` `CancellationToken`) |
| Desktop shell | `tauri` v2 + `tauri-plugin-dialog`, `tauri-plugin-notification`, `tauri-plugin-opener`, `tauri-plugin-clipboard-manager`, `tauri-plugin-single-instance` | Tray (`tray-icon`) & menus are built into Tauri 2 core |
| Cross-platform PTY | `portable-pty` | WezTerm's ConPTY + Unix PTY crate; zero Node rebuild issues |
| Headless VT100 | `vt100` (Phase 0 check: verify scrollback serialization) — fallback: `alacritty_terminal` | `vt100` has built-in `bracketed_paste()` and `contents_formatted()`; pair with 15-line OSC 7 scanner and custom 2,000-line scrollback serializer if `vt100` only formats viewport. **(verify)** `vt100` does not reflow wrapped lines on resize as `@xterm/headless` does; this changes `lines(n)` (MCP `read_output`) and the reattach snapshot after a resize |
| HTTP server (Web UI + MCP + OAuth) | `axum` + `tower-http` | SSE built-in (`axum::response::Sse`), clean router composition |
| Docker `dial-stdio` HTTP/1.1 client | `hyper` + `hyper-util` + `http-body-util` | `http1::handshake` directly over `TokioIo<StdioDuplex>` with 6-connection keep-alive pool |
| HTTP/SSE client (OpenCode, CIMD, JWKS) | `reqwest` (rustls-tls, stream) | Pure-Rust TLS (no OpenSSL dependency on Windows/macOS) |
| MCP server & client | `rmcp` (`modelcontextprotocol/rust-sdk`) | Streamable HTTP transport, tools, resource templates, subscriptions, push notifications |
| Crypto, OAuth & JWKS/JWT | `sha2`, `rand`, `base64`, `subtle`, `jsonwebtoken` (or `aws-lc-rs` / `ring` + `jwk` parser) | Verify RS256/384/512, PS256/384/512, ES256/384/512, EdDSA |
| OS Secret Storage & `safeStorage` migration | Windows: `windows-sys` (`CryptUnprotectData`) + `aes-gcm` + reader for the `Local State` key file; macOS: `security-framework` + `pbkdf2` + `aes` + `cbc`; Native `enc2:`: `keyring` + `aes-gcm` | Read of existing Electron `enc:` blobs; the Windows format must be confirmed with a real fixture (section 4, item 1) |
| Serialization & utilities | `serde`, `serde_json`, `uuid`, `chrono`, `regex`, `dirs`, `clap`, `tracing`, `rust-embed` | Matches JS behavior closely (local-time `chrono` for `cron.rs`) |

---

## 3. Phased Execution Plan

Every phase ends with concrete, runnable **exit criteria** verified locally on macOS and Windows before advancing.

---

### Phase 0: Go/No-Go Technical Spike (3–5 days)

**Goal:** De-risk the ONLY non-trivial unknowns (WKWebView on macOS, WebView2 on Windows, `portable-pty`, headless VT serialization, IPC throughput, and drag-drop/paste) before porting 10,000 lines of backend code.

**Deliverables:**
1. Initialize `termclaw-rs/` Cargo workspace with `termclaw-app` (Tauri 2) loading the **unmodified** `dist/renderer.js` + `dist/renderer.css` + `src/renderer/styles.css`.
2. Write the ~70-line `tauri-bridge.js` exposing `window.termclaw = { call, on, pathForFile }`.
3. Wire one local terminal session (`portable-pty` → 8ms batched `session:data` → `xterm.js`) + `write`, `resize`, `copy`, `paste`, `saveImage`.
   - Decide the transport for `session:data`: Tauri `Channel` vs plain events (benchmark both).
   - The coalescer decodes PTY **bytes**: hold back an incomplete trailing UTF-8 sequence until the next chunk (`node-pty` did this for us).
   - `saveImage` receives up to 64 MB (`src/renderer/files.js:94`); send it as a raw binary invoke body, not a JSON number array.
4. Implement native Edit menu (macOS `Cmd+C`/`Cmd+V`), `TrayIconBuilder` prototype, and Tauri `DragDropEvent` → DOM hit-test prototype.
5. Decrypt an `enc:` blob written by the real Electron `v0.5.2` app on Windows and on macOS (throwaway code is fine).

**Mandatory Spike Verification Checklist (Windows 11 + macOS arm64):**
- [ ] Typing, resize, `Ctrl+C`/`Ctrl+V` (Windows), `Cmd+C`/`Cmd+V` (macOS), right-click Copy & Paste (text, copied files, and screenshots/images).
- [ ] **macOS European keyboard check:** Option+N (`~`), Option+L (`@`), Option+5/6 (`[ ]`), Option+7 (`|`) work when `macOptionMeta` is `false`, and send `ESC` when `true`.
- [ ] OSC 52 clipboard write succeeds even when window is unfocused.
- [ ] Dragging files from Finder/Explorer onto a terminal OR File Explorer delivers native local paths to the exact dropped element.
- [ ] **With that same build**, HTML5 drag-reordering still works on Windows: sessions/projects (`src/renderer/app.js:527`) and hosts (`src/renderer/pages.js:377`). **(verify)** Tauri's `dragDropEnabled: true` is documented to disable in-page HTML5 drag-and-drop on WebView2. If both cannot work together, pick the fallback in section 4, item 2 before Phase 1.
- [ ] `navigator.clipboard.writeText` from click handlers and context-menu actions works in WKWebView (about 15 call sites in `git.js`, `docker.js`, `files.js`, `pages.js`, `chat.js`, `file-viewer.js`), or the bridge polyfill covers all of them.
- [ ] Legacy `enc:` fixture decrypts on Windows and macOS; note how often macOS asks for Keychain access across two differently built binaries.
- [ ] `Ctrl/Cmd + wheel` font zoom works without zooming the whole WebView page.
- [ ] **Throughput & scale benchmark:** `seq 1000000` (or `1..200000` in PowerShell) does not freeze UI; 16 simultaneous active terminals in Overview mode stay responsive (measure RAM & CPU vs Electron).
- [ ] **Headless VT check:** Verify `vt100` (vs `alacritty_terminal`) can serialize 2,000 scrollback lines + viewport colors/attributes accurately back into `xterm.js`, extract OSC 7 CWD, and report DEC `?2004` bracketed paste state.
- [ ] **Resize check:** fill scrollback with long wrapped lines, resize narrower and wider, then compare `lines(50)` and the serialized snapshot with `@xterm/headless`. Decide whether the difference is acceptable or `alacritty_terminal` is needed.

**Exit Criterion:** Zero unresolved WebView/PTY blockers on either Windows or macOS, and a written decision for: drag-drop mode, `session:data` transport, VT crate, and the Windows `enc:` format. If a fatal WKWebView blocker emerges (e.g. broken IME/Option/clipboard with no workaround), stop here with minimal sunk cost.

---

### Phase 1: Core Skeleton, IPC Dispatcher, Store, Secrets & Web Server (1 week)

**Goal:** Stand up the complete `termclaw-core` foundation, config compatibility, secret migration, native shell chrome, and `--web` / `--headless` parity.

**Modules to port:**
- `store.rs` (`src/main/store.js`): Exact `config.json` schema, defaults, `normalizeProject`/`normalizeHost`, `psremote` migration, `stripSecrets`, atomic `.tmp` rename, 200ms debounced save, `TERMCLAW_USER_DATA`, and legacy `Agent Terminal Manager` folder migration.
- `audit.rs` (`src/main/audit.js`): In-memory ring (2,000 entries, load last 500 from `audit.log`) + async JSONL append + `audit:entry` event.
- `secrets.rs` (`src/main/secrets.js`):
  - **Read path:** Supports `plain:`, legacy Electron `enc:` (Windows: format confirmed in Phase 0, see section 4 item 1; macOS Keychain `"TermClaw Safe Storage"` + PBKDF2-HMAC-SHA1 + AES-128-CBC `v10`), and new `enc2:` (OS keychain/DPAPI + AES-256-GCM).
  - **Write path:** `enc2:` (or `plain:` fallback when keychain unavailable) — but only after the beta; see Phase 6 for the rollback rule.
  - **Verification:** Encrypt fixture blobs with the real Electron app on Windows and macOS; add automated round-trip decryption tests in `secrets.rs`!
- `askpass.rs` (`src/main/askpass.js`): Write `ssh-askpass.cmd` / `ssh-askpass.sh` with `0o700` permissions on POSIX.
- `events.rs` + `api.rs`: Full `api` dispatch router skeleton returning `NotImplemented` for unported methods, plus 8ms `session:data` coalescer.
- `web.rs` (`src/main/web.js`): Axum HTTP + SSE server (`/`, `/auth`, `/logout`, `/api`, `/events`, `/web-bridge.js`, static `dist/` assets, `?token=` HttpOnly cookie, timing-safe comparison, 25s SSE keepalive ping).
- `termclaw-app`: CLI argument parser (`--web`, `--web-port`, `--web-bind`, `--headless`, `--background`), `TrayIconBuilder` + `syncTray()`, single-instance lock, native menu, dialogs, notifications, opener, `saveImage` (SHA-256 dedup + 7-day cleanup).

**Exit Criteria:**
- App launches on Windows and macOS, reads an existing Electron `config.json` (including `enc:` credentials) cleanly without data loss, displays projects/hosts/settings in the UI, and serves the identical UI at `http://127.0.0.1:47901` in `--headless --web` mode.
- Unit tests ported & passing for `store`, `secrets`, `askpass`, `audit`, `web`.

---

### Phase 2: Terminal Core — Connect, PTY Sessions, Hosts, Forwards & Files (1.5–2 weeks)

**Goal:** Daily-driver usability for all terminal workflows (local, WSL, SSH, tmux, X11, multi-host, port forwarding, and full File Explorer/Viewer/Editor).

**Modules to port:**
- `connect.rs` (`src/main/connect.js`):
  - Exact 1:1 port of `tmuxName`, `tmuxScript` (including legacy `atm-` takeover and `mouse on`), `plainScript`, `LOGIN_SHELL`, `windowsSessionCommand` (UTF-16LE base64 PowerShell `-EncodedCommand`), `x11Mode` (`off | wsl | display`), `detectLocalShells` (60s cache, `wsl.exe -l -q` UTF-16LE decoding, Git Bash discovery, `/etc/shells`), `buildSpawn`, `buildTmuxKill`, `buildForwardArgs`, `buildRemoteExec`.
  - Port `test/unit.test.js` (connect/store/session tests), `test/windows-ssh.test.js`, and `test/ssh-password.test.js` as exact golden tests.
- `terminal.rs` + `sessions/mod.rs` + `sessions/pty.rs` (`src/main/sessions.js`):
  - `portable-pty` spawn with `TERM`, `COLORTERM`, `TERMCLAW_SESSION`, `TERMCLAW_SID`, `WSLENV`.
  - Headless VT emulator (5,000-line scrollback, `lines(n)`, `serialize(2000)`, OSC 7 `cwd`, DEC `?2004` `bracketedPasteMode`).
  - 512 KB raw ring buffer + `rawOffset` + `stripAnsi` (with `\r` carriage-return emulation) for `readSince(marker)`.
  - Status state machine: `starting | working | waiting | exited | error | disconnected`, 500ms quiet-threshold tick, BEL detection (stripping OSC sequences first), 1,000ms bell grace, 800ms resize grace, `hadInput` guard against initial shell notification.
  - Stored password prompt auto-fill within first 60s (`isPasswordPrompt`), `postStart` 400ms delayed write, `send()` 120ms text-then-`\r` split.
  - Auto-reconnect exponential backoff (2s → 30s, max 20 attempts), `disconnect`/`reconnect` (single & per-project), session drag-reorder, `restoreAll`, `HOSTS_PROJECT_ID` standalone host terminals.
- `hosts.rs` (`src/main/hosts.js`): TCP reachability with 3s timeout, `ssh -G` alias resolution fallback on DNS error, remote `tmux ls | wc -l`, `findFree`, `createDirectory`, 30s periodic check.
- `forwards.rs` (`src/main/forwards.js`): Auto-managed background `ssh -N -L` tied to active terminal sessions per SSH project.
- `files.rs` (`src/main/files.js`): `LocalFiles`, `RemoteFiles` (streaming `cat` / `tar` with 200ms progress events and atomic `.termclaw-part` files, `sessionCwd` via OSC 7 → tmux pane path → `/proc` `TERMCLAW_SID` → home), `DockerVolumeFiles` (read-only `busybox`/`alpine` container mount), binary/image detection (`MAX_TEXT_BYTES` 512 KB, `MAX_IMAGE_BYTES` 5 MB). Port `test/files.test.js`.

**Milestone / Exit Criteria:**
- Daily use with local, WSL, SSH+tmux, multi-host sessions, port forwards, drag-drop uploads, image paste, and File Explorer/Viewer/Editor works identically to Electron.

---

### Phase 3: Tool Tabs — Git, Docker & Host Monitor (1 week)

**Goal:** Complete parity for all three infrastructure/dev tool tabs.

**Modules to port:**
- `git.rs` (`src/main/git.js`):
  - Multi-repo discovery (configured paths + depth + prune list), 30s scan cache.
  - Batched single-SSH POSIX script with `@@TCG` exit/stderr markers (`batchScript` / `parseBatch`) + direct `git.exe` loop on local Windows.
  - Status (`--porcelain=v2 --branch -z`), diffs (1 MB cap), commits/log (300 limit), branches, stashes, conflict resolution, undo/revert, `.gitignore` + untrack, remote web URL parser (GitHub/GitLab/Bitbucket), PR/MR status & checkout via `gh`/`glab`.
- `docker.rs` (`src/main/docker.js`):
  - `StdioDuplex` + `hyper` HTTP/1.1 keep-alive connection pool (max 6) over `docker system dial-stdio` (local, WSL, SSH).
  - 8-byte multiplexed container log `FrameDecoder` + streaming `docker:logs` events + cancel handle (`dockerLogsStop`).
  - Fast (3s) + slow (60s) polling while watched, 60s idle connection teardown, CPU/memory/net/blkio stats, host `df`/`meminfo`/`loadavg`, bulk container/image/volume actions, prune, `dockerShell`. Port `test/docker.test.js`.
- `monitor.rs` (`src/main/monitor.js`):
  - Persistent remote `/proc` shell loop (2s interval, static facts every 30th tick, `df` every 5th tick, 15s idle stop) + `@@TC` section parser + CPU/disk/network/process delta rate computation. Port `test/monitor.test.js`.

**Exit Criteria:**
- Git, Docker (including volume browsing + logs + container shell), and Monitor tabs pass unit tests and live verification against local + SSH/WSL targets.

---

### Phase 4: MCP Server, OAuth 2.1, Agents (OpenCode & ACP), Orchestrators, Schedules & Coding-Agent Deploy (2 weeks)

**Goal:** 100% feature parity with TermClaw `v0.5.2`.

**Modules to port:**
- `mcp/` (`mcp.js`, `mcp-oauth.js`, `mcp-oauth-external.js`) + `termclaw-mcp-stdio`:
  - Axum + `rmcp` Streamable HTTP `/mcp` with `Mcp-Session-Id`, 12 tools (`list_projects`, `list_sessions`, `read_output`, `wait_until_idle`, `wait_for_any_idle`, `send_to_session`, `open_session`, `run_command`, `list_hosts`, `find_free_host`, `create_directory`, `create_project`), `session://{project}/{name}/status` resource template, subscribe/unsubscribe, debounced `notifications/resources/list_changed`, `notifications/resources/updated`, internal orchestrator tokens, read-only token tool filtering, audit logging.
  - Built-in OAuth 2.1 AS (RFC 9728, RFC 8414, RFC 7591 DCR, CIMD fetch+cache, PKCE S256, in-app approval flow, refresh rotation, RFC 7009 revocation). Port `test/mcp-oauth.test.js`.
  - External OIDC/JWKS JWT verifier (`RS/PS/ES 256/384/512`, `EdDSA`, key-rotation reload throttling, group claims). Port `test/mcp-oauth-external.test.js`.
  - Native `termclaw mcp-stdio` subcommand (or standalone `termclaw-mcp-stdio` executable) — update `bridgePath()` to point to it.
- `opencode.rs` + `sessions/agent.rs` (`opencode.js`, `agent.js`):
  - Local `opencode serve` spawn + `findOpencode`, remote/WSL `opencode serve` inside tmux + SSH `-L` tunnel, REST API + reconnecting SSE event stream, streaming live state (`text`, `thought`, `tools`, `compaction`), permissions & structured questions, token/cost `computeUsage`, slash commands, model/variant picker.
- `sessions/acp.rs` (`acp.js`):
  - Newline-delimited JSON-RPC 2.0 over stdio (local + Windows `.cmd`/`.ps1` shim handling + SSH + WSL), `initialize`, `session/new`, `session/load`, `session/prompt`, `session/cancel`, `session/set_mode`, `session/set_config_option`, `session/request_permission` + approval policies (`ask | reads | all`), diffs, plans, usage, early-update buffering. Port `test/acp.test.js` (using fake ACP fixture).
- `orchestrators.rs` (`orchestrators.js`):
  - Local OpenCode server per orchestrator, scoped internal MCP token, session conflict checking, event-driven prompt queue on `waiting` transition, `maxRounds` brake, pause/resume/interrupt/stop, 3 built-in templates.
- `cron.rs` + `schedules.rs` (`cron.js`, `schedules.js`):
  - Exact 5-field cron parser (`parseCron`, `nextRun`, `describeCron`), 15s tick loop, `precheck`, `busy` policies (`wait | skip | send`), `startIfStopped`, `terminalText` respecting `bracketedPasteMode`, 20-run history, session rename tracking. Port `test/schedules.test.js`.
- `coding_agents/*` (`base.js`, `registry.js`, `target.js`, `deploy.js`, `skills.js`, `apm.js`):
  - All 8 adapters, JSONC parser & `mergeJsonServers`, marked `mergeTomlBlock`, `Target` POSIX + PowerShell stdin runner, `SkillsRepo` + Git sync, `apm` commands. Port `test/agents-core.test.js`, `test/agents-adapters.test.js`, `test/apm.test.js`, `test/skill-sources.test.js`.

**Exit Criteria:**
- All 140 IPC methods and 29 event channels implemented and tested.
- Every single one of the 14 existing `test/*.test.js` suites has a passing Rust equivalent under `cargo test`.

---

### Phase 5: E2E Test Suite, Packaging & CI Parity (1 week)

**Goal:** Automated cross-platform testing and release artifacts matching existing Windows x64 and macOS arm64 distribution.

**Deliverables:**
1. **Cross-platform Playwright E2E Suite (Windows + macOS + Linux):**
   - Add a `TERMCLAW_TEST_MODE=1` test-only endpoint (`/test-api`, enabled *only* when both `TERMCLAW_USER_DATA` and `TERMCLAW_TEST_MODE=1` are set) exposing the small set of helpers `test-e2e/run.js` previously accessed via `app.evaluate(() => globalThis.__termclaw...)` (`sessions`, `output`, `send`, `status`, `info`, `notificationLog`).
   - Drive the real Rust binary (`termclawd --web --web-port=...`) with standard Playwright Chromium, without `_electron` or macOS `tauri-driver`.
   - Budget this as a real port, not a reuse: `test-e2e/run.js` has 94 `app.evaluate` / `__termclaw` call sites, far more than six helpers cover. Inventory them first and size `/test-api` from that list.
   - Not coverable through `--web`: file drop and file paste (the web bridge's `pathForFile` returns `''`), right-click `paste`, tray, native dialogs, notifications. These go into the packaged desktop test below or a manual checklist.
2. **Packaged Desktop Smoke Test (`test-e2e/packaged.js`):**
   - Launches the built Tauri `.exe` / `.app` with isolated `TERMCLAW_USER_DATA` + `--web`, verifies native app startup, PTY execution, MCP 401/auth response, and native `termclaw-mcp-stdio` bridge binary existence & execution.
   - Optionally runs `tauri-driver` on Windows for native WebView2 window verification.
3. **Packaging & Build Scripts:**
   - Windows x64: Tauri NSIS installer (`TermClaw Setup <ver>.exe`) + the bare `TermClaw <ver>.exe` as the portable build. Tauri has no portable target; the bare exe needs the WebView2 runtime on the machine (present on Windows 11, usually on Windows 10) — say so in the release notes.
   - macOS arm64: `.dmg` + `.app.zip` with ad-hoc signature (`-`), matching `build-mac.sh` and `.github/workflows/release.yml`.
   - Local scripts (`build-mac.sh`, `build.bat`) — do **not** alter GitHub Actions triggers per `AGENT.md` until maintainer approves cutover.

**Exit Criteria:**
- Full Rust unit test suite (`cargo test`) passes on Windows and macOS.
- Full E2E suite (local, SSH/tmux, WSL, Docker, Monitor, Git, Files, MCP, OAuth, ACP, OpenCode, Orchestrators, Schedules) passes against the Rust build.
- Packaged installer/DMG installs cleanly on fresh Windows 11 and macOS arm64 machines and passes packaged smoke test.

---

### Phase 6: Parallel Beta & Clean Cutover (2–4 weeks observation)

> **Status (2026-11-29): cutover done locally (not committed).** Electron (`src/main`, `bin/`, the Electron tests and E2E scripts, electron-builder and the Node backend dependencies) is removed; `build.bat`, `build-mac.sh`, `package.json` and `release.ps1` (via `npm test`) use the Rust build; secrets are written as `enc2:` and readable `enc:` blobs are migrated at startup. Still open: `.github/workflows/{build,release}.yml` (left untouched on purpose; they still build Electron), testing on Windows, and an agent-kind test against a real OpenCode server.

1. Ship Rust builds as parallel beta releases (e.g., `v0.6.0-beta.1`) sharing the exact same user-data directory and `config.json`.
   - Rollback rule: Electron cannot read `enc2:`, and a `.bak` file does not bring back secrets saved after it was taken. During the beta the Rust build therefore **writes legacy `enc:`** (it already has the key material to read it). Switch the write path to `enc2:` and migrate only at cutover. If writing `enc:` proves impractical on one OS, state in the beta notes that secrets saved in the beta are lost on rollback. Still write `config.json.pre-rust.bak` on first launch.
2. Track real-world Windows & macOS feedback (WKWebView quirks, ConPTY edge cases, SSH/WSL reconnects, Tray behavior, memory usage).
3. Once stable with zero regressions:
   - Promote `termclaw-rs` to primary build in `build.bat`, `build-mac.sh`, `release.ps1`, and `.github/workflows/{build,release}.yml`.
   - Remove `src/main/`, `bin/`, `electron`, `node-pty`, `@xterm/headless`, `@xterm/addon-serialize`, `@modelcontextprotocol/sdk`, `zod`, `@electron/rebuild`, `electron-builder`.
   - Retain `src/renderer/` + `esbuild` + `@xterm/xterm` (and addons) strictly as the lightweight frontend build step.

---

## 4. Deep-Dive on the 5 Trickiest Engineering Details

### 1. Legacy Electron `safeStorage` (`enc:`) Decryption
- **Windows (verify with a fixture):** Current Chromium `OSCrypt` does not DPAPI-protect each value. Expected format: the blob is `v10` + 12-byte nonce + AES-256-GCM ciphertext and tag; the AES key sits base64-encoded in `os_crypt.encrypted_key` of the `Local State` JSON file in the user-data folder, prefixed with `DPAPI` and wrapped by `CryptProtectData`. Rust reads `Local State`, unwraps the key with `CryptUnprotectData`, then decrypts with `aes-gcm`. Only blobs without the `v10` prefix are plain DPAPI. `Local State` must therefore be preserved and never rewritten by the Rust app.
- **macOS:** Electron `safeStorage` stores a random secret in Keychain (`service = "TermClaw Safe Storage"`, `account = "TermClaw"`), derives a 16-byte key via PBKDF2-HMAC-SHA1 (`salt = b"saltysalt"`, `iterations = 1003`), and encrypts with AES-128-CBC (`iv = b"                "`, PKCS#7 padding) prefixed with `b"v10"`. The service/account names are **(verify)**. Reading this Keychain item from a differently signed app triggers a Keychain access prompt; with ad-hoc signing each build has a new identity, so the prompt can recur on **every update**, and the same applies to the `enc2:` key held via `keyring`. Measure this in Phase 0; if it recurs, a stable signing identity is a prerequisite for a good upgrade experience.
- **Mitigation:** Test against actual `config.json` files produced by Electron `v0.5.2` on both Windows and macOS during Phase 1; create `config.json.pre-rust.bak` automatically on first migration.

### 2. Native Drag-and-Drop File Paths in Tauri 2 (`pathForFile`)
- `src/renderer/terms.js` and `src/renderer/files.js` call `window.termclaw.pathForFile(file)` inside DOM `drop` and `paste` handlers.
- In Tauri 2, browser `File` objects do not carry full OS paths; instead Tauri emits `tauri://drag-drop` with `{ paths: string[], position: { x, y } }`.
- **Conflict to settle in Phase 0:** `dragDropEnabled: true` is what makes Tauri deliver paths, but on Windows it is documented to disable HTML5 drag-and-drop inside the page **(verify)**, which the renderer uses to reorder sessions, projects and hosts.
- **Fallback if both cannot coexist on Windows:** set `dragDropEnabled: false` and either (a) rewrite the three reorder interactions with pointer events, or (b) accept dropped files as bytes through the File API and upload them via a new streaming endpoint (which would also give the Web UI drop uploads it lacks today). Both are renderer work beyond the bridge.
- **Bridge solution if they coexist:**
  - Keep `dragDropEnabled: true` in Tauri.
  - On `tauri://drag-drop`, `tauri-bridge.js` converts physical `(x, y)` to CSS coordinates (`x / devicePixelRatio`, `y / devicePixelRatio`), calls `document.elementFromPoint(cx, cy)`, finds the closest `.termwrap[data-sid]` or `#files-pane` drop target, and dispatches a lightweight `CustomEvent('termclaw:drop-paths', { detail: { paths } })` (with a tiny 6-line listener in `terms.js` and `files.js`).
  - For **pasted files** from Finder/Explorer (`Cmd/Ctrl+V`), macOS/Windows clipboard APIs in Rust (`CF_HDROP` on Windows, `NSFilenamesPboardType` / `NSPasteboardTypeFileURL` on macOS) can read copied file paths directly inside `api.paste`!

### 3. Right-Click `Paste` (`api.paste`) in Desktop & WebView
- Electron uses `win.webContents.paste()` to synthesize a real DOM `paste` event carrying text, files, and images. The handler at `src/renderer/terms.js:126` reads `clipboardData.files` and resolves paths with `pathForFile`, so **every** paste route (shortcut, Edit menu, context menu) depends on file paths that a system WebView does not expose. This is a renderer change, not only a bridge one: the handler needs a second entry point taking `{ paths, text, images }`.
- In Tauri 2:
  - **macOS:** Send `[NSApp sendAction:@selector(paste:) to:nil from:nil]` (fires WKWebView's native `paste` event cleanly), OR read clipboard in Rust.
  - **Windows & Unified fallback:** Have `api.paste` return `{ paths, text, imageBytes, mime }` from Rust (`arboard` + Win32 `CF_HDROP` / macOS `NSPasteboard`) and let `tauri-bridge.js` feed it straight into the active terminal's paste handler — works consistently on both OSes and fixes right-click paste reliably.

### 4. Headless Terminal Serialization (`serialize(2000)`)
- `sessions.js` calls `serializer.serialize({ scrollback: 2000 })` when the UI reloads, opens the Web UI in a browser, or recovers from a renderer crash.
- In Rust:
  - `vt100::Parser::new(rows, cols, 5000)` handles screen + 5,000-line scrollback + `bracketed_paste()` out of the box, and `screen.contents_formatted()` formats the viewport.
  - `vt100` does not reflow on resize **(verify)**, unlike `@xterm/headless`; `lines(n)` reads the whole buffer (`sessions.js:349`), so MCP `read_output` and orchestrators see different text after a resize. Covered by the Phase 0 resize check.
  - If `vt100`'s `contents_formatted()` does not include scrollback history directly, write a small (~80-line) scrollback+viewport ANSI serializer using `screen.set_scrollback(offset)` + `screen.rows_formatted(...)` (or switch to `alacritty_terminal` / `wezterm-term` during Phase 0 if full color/attribute scrollback fidelity needs it).
  - Run a lightweight state-machine scanner on incoming PTY bytes (before feeding the VT parser) for **OSC 7** (`\x1b]7;file://...(\x07|\x1b\\)`) and **BEL** (`\x07` outside OSC), matching `sessions.js` lines 39–42 and 148–152.

### 5. Docker `dial-stdio` Keep-Alive HTTP/1.1 Transport
- `docker.js` runs multiple concurrent requests (`GET /containers/json`, per-container `GET /containers/:id/stats?stream=0`, `GET /containers/:id/logs?follow=1`) over a pool of up to 6 `docker system dial-stdio` child processes.
- In Rust: wrap `ChildStdin` + `ChildStdout` into a `StdioStream` implementing `tokio::io::AsyncRead + AsyncWrite` (collecting last 2 KB of `ChildStderr` so exit errors surface Docker's real error message instead of bare EOF), hand it to `hyper::client::conn::http1::handshake(TokioIo::new(stream))`, and pool idle `SendRequest` handles with a 60s idle reaper matching `IDLE_CLOSE_MS`.

---

## 5. Effort Estimate Summary

| Phase | Scope | Rough Effort (with coding agents) |
|---|---|---|
| **Phase 0** | Tauri 2 + `portable-pty` + VT100 + macOS/Windows spike | 3–5 days |
| **Phase 1** | `termclaw-core` skeleton, `store`, `secrets` migration, `audit`, `askpass`, `web`, tray/menu | 1 week |
| **Phase 2** | `connect`, `sessions` (PTY + VT100), `hosts`, `forwards`, `files` (local/SSH/WSL/volume) | 1.5–2 weeks |
| **Phase 3** | `git`, `docker` (`dial-stdio`), `monitor` | 1 week |
| **Phase 4** | `mcp` + `oauth` + `oauth-external` + `mcp-stdio`, `opencode`/`agent`, `acp`, `orchestrators`, `schedules`/`cron`, `coding-agents/*` | 2 weeks |
| **Phase 5** | Full unit test parity, Playwright Web-UI E2E (port of 94 in-process call sites), packaged smoke test, Windows/macOS installers | 2 weeks |
| **Phase 6** | Beta rollout, stabilization, Electron removal | 2–4 weeks calendar (low active effort) |
| **Total active build time** | **Full production parity (`v0.5.2`)** | **~7–8 weeks nominal; plan for 10–12** |

The nominal figure assumes no Phase 0 fallback is needed. Phases 2 and 4 hold most of the timing-dependent behaviour (status state machine, reconnect, ACP, OpenCode SSE, OAuth) and are the likeliest to double. A drag-drop or VT-crate fallback from Phase 0 adds about a week each.

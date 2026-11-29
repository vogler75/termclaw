# Feasibility Analysis & Language Selection: Rust vs Go

Baseline analyzed: **TermClaw `v0.5.2`** (commit `3d4df56`, 2026-11).

---

## 1. Is It Possible to Convert TermClaw to Rust or Go?

**Short answer: Yes — completely possible, with zero fundamental blockers.**

A complete import audit across all 30 files in `src/main/` (10,115 lines) and `bin/termclaw-mcp-stdio.js` (30 lines) reveals that the entire backend uses **only 5 non-stdlib dependencies**:

| External Dependency | Used In | Role in TermClaw | Native Replacement Difficulty |
|---|---|---|---|
| `electron` | `main.js`, `preload.js`, `secrets.js` | Desktop window, IPC, Tray, native Menu, Dialogs, Notifications, Clipboard, Shell opener, Single-instance lock, `safeStorage` | **Medium–High** (needs WebView shell + Tray + `safeStorage` migration) |
| `node-pty` | `sessions.js` | Local & SSH/WSL PTY spawn, resize, kill, UTF-8 I/O on Windows (ConPTY) and macOS (Unix PTY) | **Medium** (easy in Rust via `portable-pty`; harder on Windows in Go) |
| `@xterm/headless` + `@xterm/addon-serialize` | `sessions.js`, `schedules.js` (1 read) | 5,000-line scrollback buffer, `lines(n)` for MCP/orchestrators, `serialize(2000)` ANSI snapshot on reattach, OSC 7 `cwd`, DEC `?2004` `bracketedPasteMode` | **Medium** (strong in Rust; weak in Go) |
| `@modelcontextprotocol/sdk` + `zod` | `mcp.js`, `bin/termclaw-mcp-stdio.js` | Streamable HTTP MCP server (`/mcp`, 12 tools, 1 resource template, subscriptions, push notifications) + stdio bridge | **Low–Medium** (official SDKs exist in both Rust and Go) |
| *(None else)* | Remaining 24 backend files | Pure OS/FS/process (`ssh`, `wsl.exe`, `git`, `docker`, `tar`, `opencode`, `acp`), HTTP/SSE, TCP, JSON, crypto | **Low** (straightforward 1:1 port in both Rust and Go) |

### Why the Architecture Makes Conversion Unusually Clean

1. **Single IPC Choke Point:** The entire 8,527-line renderer (`src/renderer/`) never touches Electron or Node directly. It communicates exclusively through three primitives on `window.termclaw`:
   - `window.termclaw.call(method, ...args)` — 140 RPC methods
   - `window.termclaw.on(channel, cb)` — 29 server-push event channels
   - `window.termclaw.pathForFile(file)` — local OS path resolution for dropped/pasted files (called in only 2 files: `terms.js` and `files.js`)
2. **Browser Compatibility Already Proven (`v0.5.1`):** `src/main/web.js` already serves the exact same `dist/renderer.js` bundle over HTTP (`POST /api` + SSE `GET /events` + `/web-bridge.js`) to any standard web browser. The renderer is already decoupled from Electron internals.
3. **Orchestration, Not Heavy Algorithms:** Roughly 70% of `src/main/` builds shell/PowerShell/SSH/WSL/tmux/git/docker command lines, pipes child process stdio, parses text output, and manages JSON state. This code ports almost 1:1 into strongly typed Rust or Go and becomes significantly safer and easier to reason about with static types.

---

## 2. Subsystem-by-Subsystem Feasibility Audit (`v0.5.2`)

Every single subsystem in `v0.5.2` was verified directly against the source code:

| Subsystem | Source Files (LOC) | Key Technical Details Discovered in Code | Rust Feasibility | Go Feasibility |
|---|---:|---|---|---|
| **Desktop Shell, Tray & OS APIs** | `main.js`, `preload.js` (942) | Window lifecycle, `Tray` + dynamic context menu (`syncTray`), `Menu` + macOS Edit menu, single-instance lock, `dialog` (open/save/dir/multi), `Notification` with click-to-focus, `clipboard` write even when unfocused (OSC 52), `webContents.paste()`, `shell.openExternal`/`openPath`/`showItemInFolder`, `flashFrame`, drag-drop local paths | **High (Tauri 2)**: First-class official support for every single API above, including native `TrayIconBuilder` | **Medium (Wails)**: Wails v2 lacks native Tray (needs CGo `systray`, fragile with Cocoa on macOS); Wails v3 is still pre-stable |
| **Terminal PTY Sessions** | `sessions.js`, `connect.js`, `askpass.js` (981) | Windows ConPTY (`powershell.exe`, `pwsh.exe`, `cmd.exe`, Git Bash, `wsl.exe`, `ssh.exe`), macOS/Linux PTY, resize, exit codes, auto-reconnect backoff, 512 KB raw ring buffer, BEL/idle detection with grace periods, password prompt fill, `SSH_ASKPASS` helper script | **Very High**: `portable-pty` (WezTerm) is battle-tested on Windows ConPTY + macOS/Linux; eliminates `node-pty` rebuild & macOS `spawn-helper` chmod bugs | **Medium–Low on Windows**: `creack/pty` is Unix-only; third-party ConPTY wrappers (`UserExistsError/conpty`, `go-pty`) are far less proven under `wsl.exe`/`ssh.exe` edge cases |
| **Headless VT100 Mirror** | `sessions.js`, `schedules.js` | 5,000-line scrollback, `lines(n)` plain text, `serialize(2000)` ANSI snapshot on reload/reattach, OSC 7 `file://host/path` CWD extraction, DEC `?2004` `bracketedPasteMode` flag (used by `schedules.js:terminalText`) | **Very High**: `vt100` (built-in `bracketed_paste()`, `rows()`, `contents_formatted()`) or `alacritty_terminal`/`wezterm-term` + tiny OSC 7 byte-scanner | **Low–Medium**: `charmbracelet/x/vt` is experimental (`x/`); `vt10x` is unmaintained and lacks truecolor, scrollback serialization, and DEC `?2004` |
| **Web UI Server & Headless Mode** | `web.js` (377) | HTTP server (`POST /api`, SSE `GET /events` with 25s ping, `?token=` cookie sign-in, `/auth`, `/logout`, timing-safe token check, static bundle serving), `--web`, `--headless`, `--background` | **Very High**: `axum` + `tokio::sync::broadcast` SSE + `rust-embed` (embeds `dist/` into binary); true 0-GUI headless daemon on Linux/macOS/Windows | **Very High**: stdlib `net/http` + `embed.FS` + SSE; true 0-GUI headless daemon |
| **Docker Engine API (`dial-stdio`)** | `docker.js` (479) | Runs HTTP/1.1 keep-alive (pool of 6) + streaming log GET over child process stdin/stdout (`ssh … docker system dial-stdio`, `wsl.exe`, or local `docker`), 8-byte multiplexed frame decoder, CPU/mem/net/blkio stats | **High**: `hyper` `http1::handshake` over `TokioIo<StdioDuplex>` (~80 LOC custom transport) | **Very High**: stdlib `http.Transport{DialContext}` over `net.Conn` pipe wrapper (~60 LOC) |
| **MCP Server + OAuth 2.1 + Bridge** | `mcp.js`, `mcp-oauth.js`, `mcp-oauth-external.js`, `bin/termclaw-mcp-stdio.js` (1,068) | Streamable HTTP `/mcp` (`Mcp-Session-Id`), 12 tools, `session://{project}/{name}/status` resource + subscribe/unsubscribe + push notifications, cancellation on `wait_until_idle`/`wait_for_any_idle`, built-in OAuth 2.1 AS (RFC 9728/8414/7591/CIMD/PKCE S256), external OIDC/JWKS JWT verifier (`RS/PS/ES 256/384/512` + `EdDSA`), stdio bridge | **High**: `axum` + official `rmcp` crate + `jsonwebtoken`/`ring` or `aws-lc-rs`; native `termclaw mcp-stdio` subcommand | **Very High**: stdlib `net/http` + official `modelcontextprotocol/go-sdk` + stdlib `crypto/*` + `jwx`; native subcommand |
| **ACP Client & OpenCode Agent/Orchestrators** | `acp.js`, `agent.js`, `opencode.js`, `orchestrators.js` (2,522) | `acp.js` is hand-rolled JSON-RPC 2.0 over child stdio (local + SSH + WSL + Windows `.cmd`/`.ps1` shims); `opencode.js` is REST + SSE client + local process manager + SSH `-L` tunnel; `orchestrators.js` runs event-driven loops with internal scoped MCP tokens | **High**: `tokio::process` + `serde_json` + `reqwest` + SSE parser; strong enums for ACP/OpenCode event variants | **Very High**: `os/exec` + `encoding/json` + `net/http` + goroutines |
| **Files & Docker Volume Browser** | `files.js` (483) | Local FS, remote SSH/WSL (`cat` files, `tar` folders, progress callbacks every 200ms, atomic `.termclaw-part` rename, CWD discovery via OSC 7 / tmux / `/proc`), read-only Docker volume browser (`busybox`/`alpine` container mount), image paste dedup (`sha256` in temp dir) | **Very High**: `tokio::fs` + `tokio::process` piped streams (`tokio::io::copy` with byte-counter wrapper) | **Very High**: `os` + `os/exec` `io.Pipe` + `io.Copy` |
| **Git, Host Monitor, Hosts, Forwards** | `git.js`, `monitor.js`, `hosts.js`, `forwards.js` (1,383) | Batched POSIX sh / Windows `git.exe` execution + marker parsing, PR/MR via `gh`/`glab`, streaming `/proc` sampler over SSH/WSL, TCP reachability + `ssh -G` config resolution, `ssh -N -L` port forwards | **Very High**: `tokio::process`, `tokio::net::TcpStream`, `regex` | **Very High**: `os/exec`, `net.DialTimeout`, `regexp` |
| **Schedules & Cron** | `schedules.js`, `cron.js` (365) | Custom 5-field local-time cron parser & human describer, precheck command, busy wait/skip/send policy, auto-start stopped sessions/orchestrators, 20-run history | **Very High**: Direct ~100-line port with `chrono` (local timezone handling) | **Very High**: Direct ~100-line port with stdlib `time` |
| **Coding Agents Deploy & SkillsRepo** | `coding-agents/*` (1,069) | 8 agent adapters (Claude, Codex, OpenCode, Antigravity, Copilot, pi, Cursor, Qwen), JSONC comment/trailing-comma stripper + JSON merge, marked TOML block merger, local/Git skills sync, APM CLI integration, POSIX + PowerShell `-EncodedCommand` script generator | **Very High**: Pure string/JSON/FS/git logic; ports cleanly with exact golden-test parity | **Very High**: Pure string/JSON/FS/git logic; ports cleanly |
| **Config Store, Audit Log & Secrets** | `store.js`, `audit.js`, `secrets.js` (446) | Atomic JSON config (`config.json.tmp` → rename), debounced 200ms save, legacy folder migration (`Agent Terminal Manager`), JSONL `audit.log`, **Electron `safeStorage` `enc:` decryption** | **Medium–High**: `serde`/`serde_json` + Windows `Local State` key (DPAPI-wrapped) + AES-256-GCM reader (verify with fixture) / macOS `security-framework` Keychain + AES-128-CBC/PBKDF2 legacy reader | **High**: `encoding/json` + `golang.org/x/sys/windows` DPAPI / Keychain CGo + `crypto/aes` legacy reader |

---

## 3. Rust vs Go: Head-to-Head Comparison for TermClaw

| Criterion | Weight for TermClaw | Rust (Tauri 2 + `termclaw-core`) | Go (Wails + Go backend) | Winner |
|---|---:|---|---|---|
| **Windows ConPTY reliability** | Critical | `portable-pty` (WezTerm), proven in production on Windows 10/11 with PowerShell, WSL, OpenSSH | `creack/pty` has no Windows support; smaller ConPTY crates/wrappers carry real edge-case risk | **Rust** |
| **Headless VT100 emulator** | Critical | `vt100` / `alacritty_terminal` / `wezterm-term` — full scrollback, ANSI serialize, DEC `?2004` | No comparably mature, stable Go package with serialization & modern DEC modes | **Rust** |
| **Desktop shell + System Tray + OS integration** | Critical | **Tauri 2**: stable v2, native `TrayIconBuilder`, `single-instance`, `dialog`, `notification`, `opener`, `clipboard`, drag-drop paths, NSIS/DMG bundler, no CGo issues | Wails v2 lacks native tray (CGo `systray` conflicts with macOS Cocoa); Wails v3 still pre-stable; smaller plugin ecosystem | **Rust** |
| **HTTP, SSE, OAuth/JWKS, Docker `dial-stdio`, `ssh`/`git` spawning** | High | Strong (`tokio`, `axum`, `hyper`, `reqwest`, `jsonwebtoken`/`ring`), slightly more boilerplate | Exceptional — Go stdlib (`net/http`, `crypto/*`, `os/exec`, goroutines) shines here | **Go** |
| **MCP SDK maturity** | High | Official `rmcp` (`modelcontextprotocol/rust-sdk`) supports Streamable HTTP, tools, resources, subscriptions | Official `modelcontextprotocol/go-sdk` supports Streamable HTTP, tools, resources | **Tie** |
| **Binary size & memory footprint** | High | ~10–15 MB installer, ~15–25 MB backend RAM (no GC pauses under 16 active terminals) | ~15–25 MB installer, ~25–40 MB backend RAM (low-latency GC, completely fine in practice) | **Rust** (slight) |
| **Zero-GUI headless daemon (`--headless --web`)** | Medium | Separate core-only binary `termclawd` (`termclaw-core` has zero GUI linkage; the Tauri app binary still links the WebView) | Native single binary (without Wails tags) | **Tie** |
| **Build speed & developer ergonomics** | Medium | Slower cold builds (~1–2 min with Tauri); steeper learning curve (`async`/lifetimes/borrowing) | Fast builds (~5–15 s); simple, readable, easy for any contributor to pick up | **Go** |
| **Cross-platform CI packaging (Windows x64 + macOS arm64)** | High | First-class `tauri-apps/tauri-action` / `cargo tauri build` for NSIS, portable, DMG, `.app` zip | Wails CLI builds NSIS + `.app`; requires CGo + Xcode on macOS; extra glue for DMG/portable/tray | **Rust** |

### Verdict: Choose **Rust (Tauri 2 + `termclaw-core`)**

**Why Rust is the best choice for TermClaw specifically:**
- TermClaw is not a generic web service — it is a **Windows + macOS desktop terminal & agent orchestrator**.
- Its three hardest, highest-risk technical components (**Windows ConPTY**, **headless VT100 terminal emulation**, and **desktop WebView shell with system tray, single-instance, drag-drop paths, and installers**) are **exact areas where Rust has the strongest ecosystem in existence** (WezTerm's `portable-pty`, Alacritty/vt100 crates, and Tauri 2).
- Go's advantages (simpler concurrency and stdlib HTTP/crypto) help on the *easy* parts of TermClaw (MCP, OAuth, Web UI, Docker HTTP, Git/Monitor spawning), whereas choosing Go would force us to build or patch fragile Windows ConPTY, headless VT100 serialization, and macOS CGo tray workarounds — spending far more time than Go saves.
- With AI coding agents helping implement and maintain the Rust codebase, Rust's stricter compiler and algebraic `enum` types (e.g., modeling `SessionKind::Terminal | Agent | Acp`, `ProjectType::Local | Ssh | Wsl`, `AcpUpdate`, `OpenCodeEvent`) become a **net force multiplier**: compile-time exhaustiveness prevents the silent `undefined` bugs that dynamic JS relies on runtime checks for.

### When Go Would Be the Better Pick Instead

Choose **Go** *only if* one of these becomes true:
1. You decide to drop the native desktop window entirely and ship TermClaw purely as a **browser-only local daemon (`termclawd`) + macOS/Linux primary target**, or
2. Long-term human maintainers strongly prefer Go and are willing to accept maintaining custom Windows ConPTY and VT100 emulation code.

---

## 4. Architectural Decision: Keep `src/renderer` vs Native UI Rewrite

| Option | Effort | Keeps `xterm.js`? | Keeps Web UI (`web.js`)? | Installer Size | Verdict |
|---|---:|:---:|:---:|---:|---|
| **A. Rust (`termclaw-core`) + Tauri 2 + keep `src/renderer`** | ~10k LOC rewrite | Yes (small drop/paste changes) | Yes (100% shared) | ~10–15 MB | **Recommended** |
| **B. Go + Wails + keep `src/renderer`** | ~10k LOC rewrite + PTY/VT/Tray risk | Yes (small drop/paste changes) | Yes (100% shared) | ~15–25 MB | Viable fallback |
| **C. Pure Native UI (Rust egui/iced/gpui or Go Fyne/Gio)** | ~30k+ LOC rewrite | No — must build terminal renderer, IME, CJK, selection, OSC 52, links, contrast, tile scaling | **No** — must maintain a second web frontend or drop Web UI | ~10–20 MB | **Do not do** |

### Why Option A Dominates

- `src/renderer/` is **8,527 lines** of battle-tested, zero-framework DOM + `xterm.js` covering terminals, tabs/tiles/overview scaling, chat Markdown + inline diffs, GitHub-Desktop-like Git client, Docker dashboard, Host Monitor charts, File Explorer + syntax-highlighted Viewer + opt-in Editor, Schedules, Orchestrators, and Settings.
- Keeping `src/renderer/` (adding a `tauri-bridge.js` matching `preload.js` and `web-bridge.js`, plus small changes to the drop and paste handlers and possibly to drag-reordering on Windows) cuts total conversion effort by **more than half**. Visuals carry over; behaviour under WKWebView/WebView2 still has to be verified, so this is not a guarantee of zero regression.

---

## 5. Honest Costs, Risks & Real Gains

### What We Gain
- **~8–10× smaller downloads:** ~10–15 MB installer/DMG instead of ~110 MB+ Electron bundles (no bundled Chromium or Node.js).
- **Lower idle & active memory:** No separate Node main process or bundled Chromium runtime; native Rust backend uses ~15–30 MB RAM even with 15+ sessions.
- **No native Node build pain:** Eliminates `node-pty`, `@electron/rebuild`, `asarUnpack`, and the macOS `spawn-helper` executable-bit bug.
- **True zero-GUI headless server mode:** a separate `termclawd` binary (core only) runs on headless Linux VMs, Docker containers, or Windows servers without X11/Xvfb/Electron. The desktop binary's `--headless` flag is not that: it still links the system WebView. Linux is not a shipping target today, so this is new scope, not parity.
- **Native MCP stdio bridge:** `termclaw mcp-stdio` replaces `node dist/termclaw-mcp-stdio.js` — clients like Claude Desktop / Claude Code no longer depend on Node.js being installed.
- **Type-safe backend:** Single compiled binary with strict serde schemas, exhaustive state machines, and structured async cancellation.

### What It Costs & Key Risks to De-Risk Early
1. **System WebView differences (especially macOS WKWebView):**
   - Windows WebView2 is Chromium-based (very close to Electron).
   - **Windows drag-and-drop conflict:** Tauri's native file drop (`dragDropEnabled: true`) is documented to disable HTML5 drag-and-drop inside WebView2, which the renderer uses to reorder sessions, projects and hosts. Both must be shown working together in Phase 0, or a fallback chosen.
   - macOS WKWebView is WebKit/Safari: **must be tested in Phase 0** for:
     - `macOptionIsMeta` and European/German keyboard Option combinations (`~`, `@`, `[`, `]`, `|`),
     - Native Edit menu (`Cmd+C`/`Cmd+V` require native menu roles in WKWebView),
     - Clipboard copy/paste (including image paste & right-click `api.paste`),
     - Native drag-and-drop file paths (`tauri::DragDropEvent` coordinates mapped to terminal / File Explorer drop zones),
     - `navigator.clipboard.writeText` at about 15 renderer call sites outside the terminal,
     - `xterm.js` throughput and 16-terminal Overview smoothness.
2. **Existing encrypted secrets (`enc:` in `config.json`):**
   - Users upgrading from Electron have `enc:` blobs encrypted by Electron `safeStorage` (Windows: expected to be AES-256-GCM with a DPAPI-wrapped key in the `Local State` file, **not** per-value DPAPI — confirm with a fixture; macOS Keychain `"TermClaw Safe Storage"` + PBKDF2-SHA1 + AES-128-CBC `v10`).
   - Must implement a verified decryptor. Migration to `enc2:` happens only at cutover: Electron cannot read `enc2:`, so writing it during the beta breaks rollback.
   - On macOS with ad-hoc signing, the Keychain access prompt may recur on every update.
3. **E2E test harness migration:**
   - Playwright's `_electron` driver cannot drive Tauri windows, and `tauri-driver` does not support macOS.
   - **Approach:** Run Playwright Chromium against the built-in `--web` server + a native packaged app smoke test (launching the built `.exe`/`.app`, opening a PTY, verifying MCP + Web UI).
   - **Cost:** `test-e2e/run.js` reaches into the main process at 94 places (`app.evaluate` / `__termclaw`); each needs a test endpoint or a rewrite. File drop/paste, tray, dialogs and notifications are not reachable through the Web UI and lose automated coverage unless the packaged test picks them up.
4. **Engineering investment:**
   - Rewriting ~10,100 lines of backend code + ~2,400 lines of unit tests + E2E/CI packaging is roughly 7–8 weeks nominal and more realistically 10–12, plus a parallel beta period before retiring Electron.
5. **Headless terminal emulator differences:**
   - `vt100` is not a drop-in for `@xterm/headless`: no reflow on resize (verify), which affects MCP `read_output` and the reattach snapshot. PTY output also arrives as bytes, so partial UTF-8 sequences at chunk boundaries must be buffered.

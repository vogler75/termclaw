# Module, Test & IPC Contract Map (`v0.5.2` → Rust)

This document is the 1:1 checklist for migrating every backend file, test suite, IPC method, and event channel from TermClaw `v0.5.2` into `termclaw-rs`.

---

## 1. Backend Module Mapping (31 files, 10,145 LOC)

| Current JS File | LOC | Target Rust Module | Phase | Key Crates / Port Notes |
|---|---:|---|---:|---|
| `src/main/main.js` | 922 | `termclaw-app/src/{main,platform,tray,menu,ipc}.rs` + `termclaw-core/src/{lib,api,events}.rs` | 0–1 | Split Electron chrome (`HostPlatform`) from headless `AppCore` & 140-method `api.rs` dispatcher; 8ms `session:data` coalescer |
| `src/main/preload.js` | 20 | `termclaw-app/bridge/tauri-bridge.js` | 0 | Expose `window.termclaw = { call, on, pathForFile }` via `@tauri-apps/api` + `tauri://drag-drop` hit-test |
| `src/main/store.js` | 388 | `termclaw-core/src/store.rs` | 1 | Exact `config.json` serde models + `#[serde(default)]`, `psremote` migration, `stripSecrets`, atomic `.tmp` rename, 200ms debounce, `HOSTS_PROJECT_ID = "__hosts__"` |
| `src/main/secrets.js` | 28 | `termclaw-core/src/secrets.rs` | 1 | Native `enc2:` (OS keychain/DPAPI + AES-256-GCM, written only after cutover) + legacy Electron `enc:` reader/writer (Win: `Local State` DPAPI-wrapped key + AES-256-GCM `v10`, verify with fixture; macOS Keychain PBKDF2+AES-128-CBC `v10`) + `plain:` fallback |
| `src/main/audit.js` | 30 | `termclaw-core/src/audit.rs` | 1 | Ring buffer (2,000 max, load last 500 from `audit.log`) + async JSONL append |
| `src/main/askpass.js` | 44 | `termclaw-core/src/askpass.rs` | 1 | Write `ssh-askpass.cmd` / `ssh-askpass.sh` (`chmod 0o700` on Unix) |
| `src/main/web.js` | 377 | `termclaw-core/src/web.rs` | 1 | `axum` HTTP + SSE server, `?token=` & `POST /auth` HttpOnly cookie, `subtle::ConstantTimeEq`, 25s ping, `rust-embed` static assets |
| `src/main/connect.js` | 352 | `termclaw-core/src/connect.rs` | 2 | `tmuxName`, `tmuxScript` (incl. `atm-` takeover & `mouse on`), `LOGIN_SHELL`, `windowsSessionCommand` (UTF-16LE base64), `x11Mode`, `detectLocalShells` (UTF-16LE `wsl.exe -l -q`, Git Bash, `/etc/shells`), `buildSpawn`, `buildTmuxKill`, `buildForwardArgs`, `buildRemoteExec` |
| `src/main/sessions.js` | 585 | `termclaw-core/src/terminal.rs` + `sessions/{mod,pty}.rs` | 2 | `portable-pty`, `vt100` (5,000 scrollback, `lines()`, `serialize(2000)`, DEC `?2004`), OSC 7 & BEL scanner, 512 KB raw ring, `stripAnsi`, 500ms idle ticker, grace windows, password fill, exponential auto-reconnect |
| `src/main/hosts.js` | 117 | `termclaw-core/src/hosts.rs` | 2 | `tokio::net::TcpStream` (3s timeout), `ssh -G` fallback on DNS error, remote `tmux ls \| wc -l`, `findFree`, `createDirectory` |
| `src/main/forwards.js` | 84 | `termclaw-core/src/forwards.rs` | 2 | Auto-managed `ssh -N -L` child process per SSH project with active terminal sessions |
| `src/main/files.js` | 483 | `termclaw-core/src/files.rs` | 2 | `LocalFiles`, `RemoteFiles` (`cat`/`tar` streaming + 200ms progress + atomic `.termclaw-part`), `DockerVolumeFiles` (read-only `busybox`/`alpine` mount), `sessionCwd` |
| `src/main/git.js` | 799 | `termclaw-core/src/git.rs` | 3 | Multi-repo scan (30s TTL), batched POSIX `@@TCG` script / local Win `git.exe`, porcelain v2 parser, 1 MB diff cap, stashes/branches/conflicts/PRs (`gh`/`glab`), remote web URL builder |
| `src/main/docker.js` | 479 | `termclaw-core/src/docker.rs` | 3 | `hyper` HTTP/1.1 keep-alive pool (max 6) over `docker system dial-stdio`, 8-byte `FrameDecoder`, 3s/60s polling, 60s idle close, stats/df/bulk/prune/logs/shell |
| `src/main/monitor.js` | 383 | `termclaw-core/src/monitor.rs` | 3 | Persistent `/proc` SSH/WSL loop (2s interval, 15s idle stop), `@@TC` section parser, CPU/disk/net/process delta rates, `df` mount filter |
| `src/main/mcp.js` | 485 | `termclaw-core/src/mcp/mod.rs` | 4 | `axum` + `rmcp` Streamable HTTP `/mcp`, 12 tools, `session://{project}/{name}/status` resource + subscriptions + push updates, cancellation, scoped orchestrator tokens, read-only filtering |
| `src/main/mcp-oauth.js` | 417 | `termclaw-core/src/mcp/oauth.rs` | 4 | Built-in OAuth 2.1 AS: RFC 9728, RFC 8414, RFC 7591 DCR, CIMD, PKCE S256, in-app approval polling page, refresh rotation, RFC 7009 revoke |
| `src/main/mcp-oauth-external.js` | 136 | `termclaw-core/src/mcp/oauth_external.rs` | 4 | OIDC/RFC 8414 discovery, JWKS cache with 60s key-rotation throttle, JWT verify (`RS/PS/ES 256/384/512`, `EdDSA`), group claim mapping |
| `bin/termclaw-mcp-stdio.js` | 30 | `termclaw-mcp-stdio/src/main.rs` (or `termclaw mcp-stdio`) | 4 | Native stdio ↔ Streamable HTTP MCP bridge (~2 MB binary, zero Node dependency) |
| `src/main/opencode.js` | 371 | `termclaw-core/src/opencode.rs` | 4 | `findOpencode`, `freePort`, `OpenCodeClient` (`reqwest` REST + SSE), `LocalOpenCodeServer` (Windows `taskkill /t /f`), `normalizeTokens`, `computeUsage`, `simplifyMessages` |
| `src/main/agent.js` | 932 | `termclaw-core/src/sessions/agent.rs` | 4 | `AgentSession`: local or remote tmux `opencode serve` + SSH `-L` tunnel, SSE event reducer, live streaming state, permissions & questions, slash commands, model picker |
| `src/main/acp.js` | 883 | `termclaw-core/src/sessions/acp.rs` | 4 | `AcpConnection` (newline JSON-RPC 2.0 over stdio) + `AcpSession` (opencode, copilot, custom, Windows `.cmd`/`.ps1` shims, approvals, diffs, plans, modes, models, early update queue) |
| `src/main/orchestrators.js` | 336 | `termclaw-core/src/orchestrators.rs` | 4 | Built-in OpenCode orchestrators, 3 prompt templates, scoped internal MCP token, conflict detection, event queue drain, `maxRounds` brake |
| `src/main/cron.js` | 90 | `termclaw-core/src/cron.rs` | 4 | Exact 5-field local-time cron parser (`chrono`), `nextRun` (5-year scan), `describeCron` |
| `src/main/schedules.js` | 275 | `termclaw-core/src/schedules.rs` | 4 | `ScheduleManager`, 15s ticker, `precheck`, `busy` policies, `startIfStopped`, `terminalText` (`bracketedPasteMode`), 20-run history |
| `src/main/coding-agents/base.js` | 123 | `termclaw-core/src/coding_agents/mod.rs` | 4 | `CodingAgent` trait, `parseJsonc`, `mergeJsonServers`, `mergeTomlBlock` with managed markers |
| `src/main/coding-agents/registry.js` | 162 | `termclaw-core/src/coding_agents/registry.rs` | 4 | All 8 adapters: `claude`, `codex`, `opencode` (v1/v2 detection), `agy`, `copilot`, `pi`, `cursor`, `qwen` |
| `src/main/coding-agents/target.js` | 209 | `termclaw-core/src/coding_agents/target.rs` | 4 | POSIX (`bash -s`/`sh -s`) & PowerShell (`-EncodedCommand` bootstrap) stdin script execution + `@@TERMCLAW` section parser |
| `src/main/coding-agents/deploy.js` | 254 | `termclaw-core/src/coding_agents/deploy.rs` | 4 | 2-round-trip detect/plan/write deploy runner, manifest management, APM actions |
| `src/main/coding-agents/skills.js` | 219 | `termclaw-core/src/coding_agents/skills.rs` | 4 | `SkillsRepo`: scan, frontmatter/first-paragraph parsing, Git source clone/fetch/reset, conflict detection, import/create |
| `src/main/coding-agents/apm.js` | 102 | `termclaw-core/src/coding_agents/apm.rs` | 4 | Reference regex validation, `refToSource`, `describeRef`, target mapping, deploy/action commands, ANSI cleanup |

---

## 2. Test Suite Migration Mapping

| Current Test File | LOC | Rust Test Target | Phase |
|---|---:|---|---:|
| `test/unit.test.js` | 844 | `termclaw-core` unit tests (`connect`, `store`, `sessions`, `audit`, `web`, `hosts`) | 1–2 |
| `test/windows-ssh.test.js` | 71 | `connect::tests::windows_ssh` + `coding_agents::target::tests` | 2 |
| `test/ssh-password.test.js` | 85 | `askpass::tests` + `connect::tests::ssh_password` + `sessions::tests::password_prompt` | 1–2 |
| `test/files.test.js` | 147 | `files::tests` (listing, binary/image read, volume path sanitization) | 2 |
| `test/docker.test.js` | 216 | `docker::tests` (`FrameDecoder`, CPU/mem/net/blkio stats, `parseHostStats`, `dialSpec`) | 3 |
| `test/monitor.test.js` | 130 | `monitor::tests` (`parseSample`, `parseDf`, `buildSnapshot`, `cpuUsage`) | 3 |
| `test/mcp-oauth.test.js` | 152 | `mcp::oauth::tests` (DCR, CIMD, PKCE S256, approval flow, token rotation, revoke) | 4 |
| `test/mcp-oauth-external.test.js` | 88 | `mcp::oauth_external::tests` (mock OIDC/JWKS server, RS/PS/ES/EdDSA verification, groups) | 4 |
| `test/acp.test.js` (+ `fixtures/fake-acp-agent.js`) | 130 | `sessions::acp::tests` (with Rust or Node fake ACP subprocess fixture) | 4 |
| `test/schedules.test.js` | 183 | `cron::tests` + `schedules::tests` | 4 |
| `test/agents-core.test.js` | 99 | `coding_agents::tests` (`parseJsonc`, `mergeJsonServers`, `mergeTomlBlock`, `parseSections`) | 4 |
| `test/agents-adapters.test.js` | 66 | `coding_agents::registry::tests` | 4 |
| `test/apm.test.js` | 62 | `coding_agents::apm::tests` | 4 |
| `test/skill-sources.test.js` | 34 | `coding_agents::skills::tests` | 4 |
| `test-e2e/run.js`, `launch.js`, `smoke.js` | 1,499 | Playwright Chromium against `termclawd --web` + `/test-api` (gated by `TERMCLAW_TEST_MODE=1`); 94 `app.evaluate`/`__termclaw` call sites to port; drop/paste/tray/dialog checks move to the packaged test | 5 |
| `test-e2e/packaged.js` | 43 | `test-e2e/packaged-rs.js` (launch built `.exe`/`.app`, verify PTY + MCP 401 + `termclaw-mcp-stdio`) | 5 |

---

## 3. Complete IPC Contract (140 Methods + 29 Events)

`src/main/main.js` exposes **exactly** these 140 methods to `window.termclaw.call(method, ...args)` (the renderer calls 132 of them; `acpAgents`, `schedList`, `importConfigText`, `exportConfigText`, `mcpStatus`, `agentsTools`, `agentsUpdateSkillsAndDeploy`, `agentsDeploy` have no renderer caller and are reached by tests or internally — port them, but at lower priority) and subscribes to these 29 channels via `window.termclaw.on(channel, cb)`. Maintaining identical JSON request/response shapes keeps `src/renderer/` changes limited to section 3.3.

### 3.1 `window.termclaw.call()` Methods (140 total)

| Category | Count | Methods |
|---|---:|---|
| **App State, Settings, Web & OS** | 18 | `getState`, `webStatus`, `webRegenerateToken`, `updateSettings`, `exportConfig`, `importConfig`, `importConfigText`, `exportConfigText`, `openDataDir`, `detectOpencode`, `copy`, `paste`, `saveImage`, `openExternal`, `showInFolder`, `setActive`, `localShells`, `auditList` |
| **Projects & Ordering** | 8 | `saveProject`, `deleteProject`, `moveProject`, `moveProjectTo`, `setSortProjectsByName`, `setLayout`, `disconnectProject`, `reconnectProject` |
| **Developer Hosts** | 7 | `saveHost`, `deleteHost`, `moveHost`, `moveHostTo`, `setSshPassword`, `checkHosts`, `checkHostSsh` |
| **Sessions (Core & Terminal)** | 14 | `openSession`, `startAll`, `closeSession`, `renameSession`, `setSessionFlags`, `moveSessionTo`, `moveSession`, `write`, `resize`, `reconnect`, `disconnect`, `serialize`, `runCommand`, `acpAgents` |
| **Agent & ACP Sessions** | 15 | `agentSend`, `agentMessages`, `agentInterrupt`, `agentRefreshModel`, `agentSetApproval`, `agentSetOption`, `agentPermission`, `agentQuestionReply`, `agentQuestionReject`, `agentLog`, `agentSlashCommands`, `agentRunSlash`, `agentModels`, `agentSetModel`, `agentLogin` |
| **Files & Transfers** | 9 | `filesList`, `filesRead`, `filesWrite`, `filesDropTarget`, `filesExists`, `filesMkdir`, `filesUpload`, `filesPickUpload`, `filesDownload` |
| **Git Tab** | 9 | `gitRepos`, `gitState`, `gitDiff`, `gitCommitInfo`, `gitCommitDiff`, `gitStashShow`, `gitPrStatus`, `gitPrList`, `gitAction` *(21 sub-actions inside `gitAction`)* |
| **Docker Tab** | 8 | `dockerWatch`, `dockerUnwatch`, `dockerRefresh`, `dockerBulk`, `dockerPrune`, `dockerLogs`, `dockerLogsStop`, `dockerShell` |
| **Host Monitor Tab** | 3 | `monitorWatch`, `monitorUnwatch`, `monitorRefresh` |
| **MCP Server & OAuth** | 12 | `mcpStatus`, `createToken`, `renewToken`, `revokeToken`, `deleteToken`, `listTokens`, `oauthGrants`, `oauthPending`, `oauthDecide`, `oauthRevoke`, `oauthDelete`, `oauthTestIssuer` |
| **Orchestrators** | 9 | `orchSave`, `orchRemove`, `orchStart`, `orchStop`, `orchPause`, `orchResume`, `orchInterrupt`, `orchSend`, `orchMessages` |
| **Scheduled Prompts** | 6 | `schedList`, `schedSave`, `schedRemove`, `schedEnable`, `schedRun`, `schedPreview` |
| **MCP Library, APM, Skills & Coding Agents** | 22 | `libraryGet`, `librarySave`, `libraryDelete`, `apmLibrarySave`, `apmLibraryDelete`, `apmDescribeRef`, `apmAction`, `agentsTools`, `skillSourceSave`, `apmToSkillSource`, `skillSourceDelete`, `skillSourceSync`, `agentsUpdateSkillsAndDeploy`, `skillsList`, `skillsCreate`, `skillsImport`, `skillsOpenDir`, `skillsChooseDir`, `agentsList`, `agentsDetect`, `agentsInstall`, `agentsDeploy` |

*(Exact count verified against `src/main/main.js` `const api = { ... }`: 18 + 8 + 7 + 14 + 15 + 9 + 9 + 8 + 3 + 12 + 9 + 6 + 22 = **140 methods**.)*

### 3.2 `window.termclaw.on()` Push Event Channels (29 total)

| Category | Channels |
|---|---|
| **Sessions & Terminals** (8) | `session:data`, `session:opened`, `session:closed`, `session:updated`, `sessions:reordered`, `session:status`, `focus-session`, `show-view` |
| **Agent / ACP Sessions** (5) | `agent:messages`, `agent:live`, `agent:log`, `agent:permission`, `agent:question` |
| **Infrastructure & Tools** (6) | `hosts:status`, `forwards:status`, `docker:update`, `docker:logs`, `monitor:update`, `files:progress` |
| **MCP, OAuth & Web** (5) | `mcp:status`, `oauth:request`, `oauth:decided`, `audit:entry`, `web:status` |
| **Config, Orchestrators & Schedules** (5) | `config:changed`, `orch:list`, `orch:messages`, `orch:live`, `sched:list` |

### 3.3 Renderer Bridge Additions and Changes

The renderer needs these adjustments to support Tauri 2 alongside Electron and Web UI (items 3–5 depend on Phase 0 results):
1. **`termclaw-app/bridge/tauri-bridge.js`** (~70 LOC, injected by Tauri): implements `window.termclaw.call`, `window.termclaw.on`, `window.termclaw.pathForFile`, listens to `tauri://drag-drop` and dispatches `termclaw:drop-paths` on the element under the cursor, and polyfills `navigator.clipboard.writeText` via `call('copy', text)` for WKWebView reliability.
2. **~6-line listener** in `src/renderer/terms.js` and `src/renderer/files.js` for `termclaw:drop-paths` (plus handling structured return data from `call('paste')` if `paste` returns clipboard payload instead of relying on Electron's `webContents.paste()`).
3. **Paste entry point** in `src/renderer/terms.js` (handler at line 126): today every paste route relies on a DOM `paste` event whose `clipboardData.files` resolve to paths via `pathForFile`. A system WebView does not expose those paths, so the handler needs a second entry taking `{ paths, text, images }` from `call('paste')`, and `Cmd/Ctrl+V` with copied files must be routed through it.
4. **Drag-reordering** in `src/renderer/app.js:527` and `src/renderer/pages.js:377`: if Tauri's native file drop disables HTML5 drag-and-drop on Windows, either these move to pointer events or file drops move to byte uploads through the File API.
5. **`saveImage`** (`src/renderer/files.js:94`): pass the bytes as a raw binary invoke body under Tauri instead of a `Uint8Array` serialized to JSON.

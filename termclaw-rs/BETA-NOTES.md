# TermClaw Rust build — release notes draft

TermClaw is now a Rust app (Tauri 2 + `termclaw-core`); the Electron app has been removed. It uses the
**same user-data directory and `config.json`** as the Electron versions, so an update keeps projects,
hosts, settings and saved secrets.

## Upgrading from an Electron version

- On first launch the Rust build copies `config.json` to `config.json.pre-rust.bak` (once; never
  overwritten).
- Secrets (passwords, tokens, MCP library secrets) are now stored in the new **`enc2:`** format
  (AES-256-GCM; the key comes from the existing "TermClaw Safe Storage" keychain item on macOS and
  from DPAPI on Windows). On the first start, every secret saved by the Electron build (`enc:`) is
  read and rewritten as `enc2:`.
- If the OS keychain is not available, secrets fall back to `plain:` exactly like the Electron build.

## Going back to an Electron version

Electron versions cannot read `enc2:`. After the first start of the Rust build, an Electron version
sees saved passwords and tokens as missing. To go back:

1. Quit TermClaw (tray → Quit, or Cmd/Ctrl+Q).
2. Replace `config.json` with `config.json.pre-rust.bak`. All changes made with the Rust build are
   then lost, including newly saved secrets.
3. Start the Electron version.

## Known differences from the Electron build

- Notifications have no click action (the Tauri notification plugin does not support it on desktop).
- No automatic reload after a renderer crash; use View → Reload.
- Open sessions are restored immediately at startup.
- The stdio MCP bridge is a native binary (`termclaw-mcp-stdio`, next to the app) instead of
  `node termclaw-mcp-stdio.js`; update stdio client configs (the MCP page shows the new snippet).
- Windows: the portable `TermClaw <version>.exe` needs the WebView2 runtime (present on Windows 10/11
  with current updates). The installer downloads it when missing.
- OpenCode 1.18+ changed its API. TermClaw supports the new health check, prompt format and
  `session.next.*` events. These features have no counterpart in the new API and fail or have no
  effect there: skill attachments on prompts, `/command` and `!shell` in the agent input, project
  instructions, and adding MCP servers to a running agent. The new API of OpenCode 1.18 is not
  finished upstream: its model list is empty, and after a model switch prompts are stored but never
  run, so agent sessions only work with OpenCode's own default model.
- macOS: builds are ad-hoc signed; the keychain may ask again for access to the
  "TermClaw Safe Storage" item after an update.

## Headless mode

`termclawd` runs the full app without a window (sessions, schedules, MCP server, Web UI):

```bash
termclawd --web --web-port=47901
```

## Reporting problems

Please include the OS, the version you upgraded from, and the relevant part of the app log
(renderer errors are logged with a `[renderer]` prefix).

# termclaw-rs

The Rust workspace of TermClaw (Tauri 2 desktop app, headless daemon and stdio MCP bridge). The
frontend is `src/renderer` in the repository root; build and usage instructions are in the root
`README.md`.

| Crate | Purpose |
|---|---|
| `termclaw-core` | Store (`config.json`), secrets (`enc2:`, migration of Electron `enc:`), sessions/PTY, API dispatcher, Web UI server |
| `termclaw-modules` | Wires the feature crates into the core |
| `termclaw-app` | Tauri 2 desktop shell (window, tray, dialogs, notifications) |
| `termclawd` | Headless daemon: the full app without a window (`--web` for the Web UI) |
| `termclaw-mcp-stdio` | stdio bridge to the built-in MCP server |
| `termclaw-agent`, `termclaw-opencode` | Agent sessions (OpenCode, ACP) |
| `termclaw-coding-agents` | Coding agent adapters and the deploy runner |
| `termclaw-git`, `termclaw-docker`, `termclaw-monitor`, `termclaw-files`, `termclaw-hosts`, `termclaw-mcp`, `termclaw-schedules` | Feature modules |

```bash
cargo test --workspace
cargo clippy --workspace --all-targets
```

`BETA-NOTES.md` is the release-notes draft for upgrading from the Electron versions.

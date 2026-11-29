# Phase 0 Results (Go/No-Go Spike)

Status: **macOS done, Windows open.** Measured on macOS 26 (Darwin 25.6), debug build, Tauri 2 + WKWebView.

## How to run

```bash
cd termclaw-rs
cargo build -p termclaw-app
TERMCLAW_SPIKE_SELFTEST=1 ./target/debug/termclaw                                 # event transport
TERMCLAW_SPIKE_SELFTEST=1 TERMCLAW_DATA_TRANSPORT=channel ./target/debug/termclaw # Channel transport
cargo run -p termclaw-core --example enc_probe                                    # Keychain prompt; prints counts only
```

The self-test (`crates/termclaw-app/bridge/spike-selftest.js`) drives the unmodified renderer UI inside the
webview and prints PASS/FAIL lines to stderr. It briefly uses the clipboard and restores its text afterwards.

## macOS self-test (17/17 PASS on both transports)

| Check | Result |
|---|---|
| Renderer boots unmodified from the `getState` fixture | PASS |
| `+` button → `openSession` → PTY → xterm | PASS |
| write → PTY → vt100 → 8 ms coalescer → `session:data` | PASS |
| `serialize` snapshot | PASS |
| Resize reaches the PTY (`stty size` = xterm rows/cols) | PASS |
| UTF-8 multi-byte across chunks (`ä€🦀`) | PASS |
| Throughput 3 MB (debug build) | ~0.77 s, ~4 MB/s, ~80 IPC messages, same for both transports |
| Synthetic `ClipboardEvent` with `clipboardData` | constructor works (no defineProperty fallback needed) |
| `DataTransfer.files` keeps File identity | same object (WeakMap enough; key fallback kept as insurance) |
| Pasted file → quoted local path | PASS |
| Pasted image → `saveImage` as a raw binary body (`x-mime` header) | PASS |
| `copy` → system clipboard; native paste (Edit-menu path) types clipboard text | PASS |
| Native drag → logical position → `elementFromPoint` → dragenter/over/drop | PASS (drop highlight shown) |
| `closeSession` removes the terminal | PASS |

## Not covered by the self-test (check by hand)

- [ ] Real Cmd+V / Cmd+C keystrokes through the native Edit menu (the self-test calls the same bridge path directly).
- [ ] Real Finder drag onto a terminal and onto the Files view; confirm WKWebView fires no second, native DOM drop.
- [ ] Tray icon visible; Show/Quit work; closing the window hides it; Dock click (Reopen) shows it again.
- [ ] IME / dead keys / Option characters in xterm (WKWebView).
- [ ] Whether the Keychain prompt appears again for a second, differently built binary (not recorded yet).

## macOS `enc:` probe (real config.json)

| Key tried | credentials (2) | mcpLibrary.secrets (1) |
|---|---|---|
| "TermClaw Safe Storage" | 2/2 decrypted | FAILED |
| "Agent Terminal Manager Safe Storage" (pre-rename) | 0/2 | FAILED |

- The v10 reader (PBKDF2-SHA1 "saltysalt" ×1003, AES-128-CBC) works with the current key.
- The MCP blob matches no local key. Most likely cause: `exportJson` keeps `mcpLibrary[].secrets` (only
  `password|passwd|passphrase` keys are stripped), and a replace-import copies another machine's blobs.
  Electron's `secrets.js` already decrypts such a blob to `{}` without a warning, so this is not a port regression.
- **Rust reader rule:** never drop or overwrite an undecryptable blob. Keep it as is, log a warning naming
  the entry (not the value), and show the entry as "secrets need re-entry" in the UI. No fallback to the
  old-name key is needed.
- **Electron fix (uncommitted):** `exportJson` now drops `mcpLibrary[].secrets`; a replace-import keeps the local secrets by entry id.

## Windows (all open)

- [ ] Same self-test on WebView2 (both transports).
- [ ] ConPTY via portable-pty (resize, UTF-8, `cmd`/PowerShell).
- [ ] `enc_probe` against a real v0.5.2 `config.json` + `Local State` (DPAPI → AES-256-GCM `v10` format).

## Decisions (provisional until Windows runs)

- **session:data transport:** event (default). Channel showed no measurable gain; keep the switch until WebView2 is measured.
- **Drag-drop mode:** Tauri `dragDropEnabled: true` + DOM hit-test replay (works with the unmodified renderer).
- **VT crate:** vt100 0.18 for the headless mirror/serialize.
- **Windows `enc:` format:** open.
- **Paste:** custom Edit-menu Paste item → bridge reads text/files/image via arboard → synthetic paste event at `document.activeElement`.

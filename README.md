# TermClaw

Desktop app for Windows and macOS that keeps many AI coding agents running in parallel across projects and machines — in terminals (local, SSH, WSL, with tmux) or as structured agent sessions with a chat view (OpenCode, GitHub Copilot and other ACP agents). A built-in MCP server lets other agents (Claude Code, claude.ai, your own tools) see and drive the sessions, and orchestrators can coordinate them on their own.

![Terminals of a project as tabs](docs/screenshots/terminal-tabs.png)

## Features

- **Projects, tmux sessions and hosts** — local shell / PowerShell, SSH and WSL terminals (`shell-1`, `shell-2`, …); one persistent `tmux` session per terminal so agents keep running when the connection drops; auto-reconnect, keep-alive, port forwarding, X11 forwarding (on Windows through WSLg), and standalone local/SSH terminals under **Hosts**.
- **Uniform tool tabs, tiles and overview** — compact project header tool strip to open **Files**, **Git**, **Docker**, and **Monitor** as closable tabs (also shown in the sidebar tree while open, persisted across restarts); sessions as tabs or 2/3/4/grid tiles; an overview of every running session in every project; persistent alphabetical sorting of projects.
- **Status and notifications** — working (yellow) / waiting (green) from output pauses or the terminal bell, exact status for agent sessions; desktop notification when an agent is done or waits for you.
- **Agent sessions with a chat view** — OpenCode (server API) and any agent speaking the Agent Client Protocol (ACP): OpenCode, GitHub Copilot CLI or your own command. Streamed Markdown answers, collapsible reasoning blocks, chronological tool calls with inline diffs, execution plans/to-dos, permission and question cards, model and mode picker, slash commands, approval level, live token/context usage, and session compaction.
- **File explorer, viewer & opt-in editor** — embedded full-pane file browser per project (local, SSH, WSL) with syntax-highlighted viewing for code, YAML, JSON (with validation and pretty-print), images, SVG and VS Code-style Markdown preview (**Preview | Split | Source**); **opt-in editing** (files open read-only until you click **Edit**, with `Ctrl/⌘ + S` save, live Markdown split preview, and unsaved-changes protection); upload/download and drag & drop onto terminals.
- **Git & GitHub / GitLab / Bitbucket** — GitHub Desktop-style Git tab per project with multi-repo discovery, live clean/dirty status indicator, diffs, commit & amend, push/pull/fetch, branch create/rename/merge/delete, stashes, history, and PR/MR + CI check integration (`gh`/`glab` or web links).
- **Docker monitoring & management** — a lightweight Portainer per project: dashboard with containers, CPU, memory and disk, live stats, start / stop / restart / pause / kill / remove (single or bulk), live logs, container shell, read-only volume browsing in the File Explorer, and images/volumes cleanup with a live progress bar — over the project's own SSH / WSL connection, without opening a port.
- **Host monitoring** — a live system monitor for Linux machines (SSH, WSL, local Linux): CPU with per-core load, memory and swap, disk and network I/O, disk usage per mount point and running processes, with live charts.
- **Web interface & background mode** — optional built-in HTTP + SSE server (token-protected) to access the full TermClaw UI from any browser locally or remotely (LAN, Tailscale, reverse proxy), with Windows taskbar / macOS menu bar tray support and headless startup.
- **Windows machines over SSH** — sessions open a PowerShell through the Windows OpenSSH server, with setup help in the project editor.
- **MCP server** — tools to list, read, prompt and wait for sessions, open sessions, run commands and create projects; app tokens for local clients, OAuth sign-in (built-in with approval in the app, or authentik / Keycloak / Entra ID) for claude.ai.
- **Coding agents** — install Claude Code, Codex, OpenCode, Antigravity, Copilot, pi, Cursor and Qwen Code, and deploy MCP servers, skills (also from Git repositories) and APM packages to them, per project, on the project's machine.
- **Orchestrators** — OpenCode-based coordinators that react when watched sessions finish (e.g. developer + reviewer loops), with round limits, pause and stop.
- **Scheduled prompts** — send a prompt to a session or an orchestrator at set times (every night, on weekdays, any cron expression), with a check command that can skip a run and a history of the runs.
- **Developer hosts** — a directory of your Linux machines with reachability and session counts; projects reference a host, and standalone terminals can be opened directly from **Hosts**.
- Saved commands per project, drag & drop ordering of projects and sessions, keyboard shortcuts, audit log of every MCP and orchestrator action, JSON export / import.

## Install

Download the latest build from the GitHub **Releases** page of this repository:

- **Windows x64:** `TermClaw Setup <version>.exe` (installer) or `TermClaw <version>.exe` (portable). The builds are not code-signed; SmartScreen asks once (*More info → Run anyway*).
- **macOS Apple silicon:** `.dmg` or `.zip`. Not notarized: after copying the app to Applications run `xattr -dr com.apple.quarantine "/Applications/TermClaw.app"` once.

Requirements on the machines you connect to: `ssh` with key authentication (your `~/.ssh/config` and ssh-agent are used), `tmux` for persistent sessions, and the agents you want to run.

## Projects, sessions and views

![Tile view with two terminals and an agent session](docs/screenshots/tiles.png)

- **Left:** the project tree — projects with a status dot and their open tool tabs and sessions. `+` opens the project's default session (`shell-1`, `shell-2`, …), `▦` toggles tiles, `⚙` edits the project. Drag projects and sessions to reorder them, or toggle **Sort projects by name** (A→Z) in the `Projects` header (persisted). Right-click for more: rename, share with MCP, browse files, reconnect, close with or without killing the tmux session.
- **Right:** open tool tabs (**Files**, **Git**, **Docker**, **Monitor**) and the project's sessions as **tabs** or **tiles** (2 = side by side, 3 = three columns or one large + two small, 4 = 2×2, more = grid). Compact tool icons in the project header open or focus any enabled tool tab; every tool tab can be closed (`×`, middle-click, right-click, or `Ctrl/⌘ + Shift + W`) without disabling it in project settings. Clicking a tile header returns to the single view.
- **Overview:** all running sessions of all projects, grouped per project. Tiles shrink via the font size, so text stays sharp. Click a tile to open the session.
- **Status:** *working* (output within the last *n* seconds) and *waiting* (no output for longer than the threshold — default 5 s, per project — or a bell character). Agent sessions report their status exactly. Switching to *waiting* sends a desktop notification; clicking it opens the session.
- **Several hosts in one project:** tick further hosts from the host directory under *Further hosts* in the project editor (any project type). The **▾** menu next to **+** lists these hosts and the hosts assigned to saved terminals in the **Project hosts** submenu. Open one host or all listed hosts in separate tabs. **All SSH hosts** shows the full directory for local projects. **Start all terminals** runs the saved terminal configurations. Such a session is a terminal on that host, in the host's workspace folder, with the host's user and password; tmux and keep-alive follow the project. It is marked with the host's name, and dropped files and *Browse files* go to that host. Docker, Monitor, Git, port forwarding and agent sessions stay on the project's own connection.
- **Local shells:** the **▾** next to the **+** after the tabs opens a shell on this computer in any project, also next to SSH sessions: the project's own local shell (set under *Local shell* in the project editor: shell and directory) and the shells of this computer — Windows PowerShell, PowerShell 7, Command Prompt, Git Bash and each WSL distribution on Windows; your login shell on macOS and Linux. *Settings → Shells in the menu* chooses which of the shells found (on macOS and Linux everything in /etc/shells) are offered. These start in the home directory, without tmux or the project's default command, and are marked *local*.
- **Color schemes:** TermClaw (default), One Dark, Dracula, Tokyo Night, Nord, Gruvbox Dark, Solarized Dark / Light, GitHub Light and High contrast. The default for all terminals is set in *Settings*, a project can use its own (project editor, e.g. to tell production machines apart), and a single session can override both (session context menu → *Color scheme…*, previewed while you pick). *Settings → Increase contrast* adjusts text colors that are hard to read on their background, such as `ls`' blue on green.
- **Saved commands** per project appear as buttons above the terminal and run in the active session. **Start all terminals** in the **⋯** menu starts all terminals configured for the project.
- Sessions stay connected when you switch projects. Open sessions, view mode and tile layout are restored on restart; with tmux the app re-attaches to the sessions that kept running.

![Overview of all sessions](docs/screenshots/overview.png)

The project editor sets the connection (local, SSH, WSL, or a developer host), start directory, tmux, auto-reconnect, status threshold, the default session and its type (terminal, OpenCode, OpenCode via ACP, Copilot via ACP, custom ACP agent), the terminals for **Start all terminals**, saved commands, port forwards and the coding agent setup.

![Project editor](docs/screenshots/project-editor.png)

### Keyboard shortcuts

| Shortcut | Action |
|---|---|
| Ctrl/⌘ + Shift + T | new session |
| Ctrl/⌘ + 1…9 | switch project |
| Ctrl/⌘ + Tab | next session |
| Ctrl/⌘ + Shift + G | tile view |
| Ctrl/⌘ + Shift + O | overview |
| Ctrl/⌘ + Shift + W | close session |
| Ctrl/⌘ + Plus / Minus / 0 | larger / smaller / reset font of the terminal (also Ctrl/⌘ + mouse wheel and the session context menu; kept per session) |
| Ctrl + Shift + C / V | Copy / paste in terminals on Windows and Linux. Ctrl + Insert / Shift + Insert and Ctrl + V also work. On macOS use Cmd + C / V. Right-click for the menu. |
| Ctrl + C | Send interrupt to the terminal, even with text selected. |

## Connections

| Type | Command |
|---|---|
| Local | PowerShell (Windows) or `$SHELL -l` (macOS) in the start directory |
| SSH | `ssh -t [-p port] [-o ServerAliveInterval=30 -o ServerAliveCountMax=3] user@host '<script>'` — the script changes into the directory and attaches to (or creates) the tmux session `termclaw-<project>-<session>`, running the start command on creation. Without tmux: `cd <dir> && exec $SHELL -l`. |
| WSL | `wsl.exe -d <distribution> --cd <path> [-- bash -lc '<tmux script>']` |
| OpenCode server | `opencode serve` (locally directly, on SSH/WSL targets inside tmux), reached over its HTTP API; SSH targets via `ssh -L`. |
| ACP agent | the agent process (`opencode acp`, `copilot --acp`, …) with JSON-RPC over stdin/stdout — locally as a child process, on SSH/WSL through the same connection. |

Authentication uses SSH keys, ssh-agent and your own `~/.ssh/config` (host aliases work as hostnames). Keys are recommended; for machines without them a host (or an SSH project with its own connection) can store a password. It is encrypted (AES-256-GCM, key from the OS keychain / DPAPI), kept only on this computer and never exported. Terminals get it typed in once at ssh's password prompt; Docker, Monitor, Git, files and port forwards hand it to ssh through an `SSH_ASKPASS` helper (never on the command line), with one attempt per connection. Other password fields are stripped on save and import. Port forwarding per SSH project (local port → remote port) runs as a separate `ssh -N -L …` process while at least one session of the project is running.

### X11 forwarding

SSH projects can show remote X11 programs locally (project editor → *X11 forwarding*):

| Setting | Session command | Local X server |
|---|---|---|
| Through WSL (WSLg), Windows | `wsl.exe -d <distribution> --exec ssh -Y -t … user@host '<script>'` | WSLg, built into WSL 2 |
| Windows X server / On (macOS, Linux) | `ssh -Y -t …` with `DISPLAY` (default `localhost:0.0` on Windows) | VcXsrv, X410, XQuartz or the desktop's own |

WSLg's X server is only reachable from inside WSL, so the *Through WSL* setting runs the session with the ssh client of the chosen distribution: its `~/.ssh` keys, `~/.ssh/config` and `known_hosts` apply, not the Windows ones. File transfer, port forwarding and tmux cleanup keep using the Windows ssh client, so the host must accept the keys of both. The server needs `X11Forwarding yes` in `sshd_config` and `xauth` installed. With tmux, reattaching updates `DISPLAY` for new tmux windows; shells that were already open keep the old value (`export DISPLAY=…` or open a new window).

## Agent sessions

![Agent session with Markdown answer, tool calls, model, mode, approvals and token usage](docs/screenshots/agent-chat.png)

The **▾** next to the **+** after the tabs also starts a structured agent session with a chat view:

- **OpenCode (server API):** `opencode serve` over HTTP.
- **OpenCode via ACP** (`opencode acp`), **GitHub Copilot via ACP** (`copilot --acp`), or any other **ACP agent** you enter as a command in the project editor.

The chat shows streamed Markdown answers, collapsible **reasoning** blocks, and chronological tool calls with **inline file diffs** and **execution plans / to-dos**. The status bar has the **model** picker, the agent's own options (e.g. *mode*), the **approval level** (*Ask* for every tool call, *Auto-approve reads*, or *Auto-approve all*; auto-answers are logged in the chat), live **token & context usage** (plus cost when reported), and **Login** (opens a terminal with `opencode auth login` or `copilot login`). Slash commands: `/model`, `/compact`, `/new`, `/stop`, `/login`, `/help` plus the agent's own commands, with autocomplete. When the agent asks for permission or asks a structured question, an interactive card appears and the session counts as *waiting*. The conversation and model are restored after a restart (`session/load`).

ACP agents are implemented in `termclaw-rs/crates/termclaw-agent`; another built-in agent is one entry in its agent table. ACP sessions do not run in tmux, so a dropped SSH connection ends the agent process (Reconnect resumes the conversation).

## Files

![File browser](docs/screenshots/file-browser.png)

- **Drop files onto a terminal** (from the Explorer / Finder) to copy them to the project machine, into the directory the shell is in right now. Folders work too. If a name already exists you are asked before it is replaced. On a local terminal the file paths are typed in instead.
- **Paste images** (Ctrl/⌘ + V, the right-click menu or Edit → Paste with a screenshot or copied picture on the clipboard): the image is saved as a file and its path is typed into the terminal, so agents such as Claude Code or Copilot pick it up as an image. On a local terminal the path points to the app's temp folder (`termclaw-paste`, cleaned after a week); on SSH and WSL the image is uploaded to `/tmp` on the project machine first. The file is named after its content, so pasting the same picture again does not upload it again. A picture dragged out of a browser works the same way.
- **Paste copied files** (copy files in the Explorer / Finder, paste into a terminal): on a local terminal their paths are typed in. On SSH and WSL, images go to `/tmp` and their paths are typed in; other files are copied into the shell's directory, like a drop.
- **Paste text**: a program that asked for it (agents, modern shells) gets the text as one block. A program that takes a paste line by line would run every line, so TermClaw asks before it pastes several lines there (*Settings → Paste*). **Copy** removes the indentation that all selected lines share (agents indent their output); *Settings → Copy* turns on copy on select.
- **File explorer, viewer & editor:** click the **Files** icon in the project header (or *Browse files…* in a session context menu) to open the embedded **Files** tab in the project folder or the shell's current directory.
  - **Browse & transfer:** filter the file list, toggle dotfiles, double-click folders, select multiple entries (Ctrl / Shift) and click **Download**, or click **Upload…** / drag & drop files onto the list to upload; **New folder…** creates a folder.
  - **Built-in viewer:** click any file to view it read-only with syntax highlighting for YAML, JSON (with live validation and **Pretty** formatting), shell, and code, image and SVG preview, in-file search (`Find…`), word wrap, and VS Code-style Markdown preview (**Preview | Split | Source**).
  - **Opt-in file editing:** files are never automatically editable — click **Edit** in the viewer header (or right-click a file → *Edit file*) to edit local, SSH, or WSL text files with `Ctrl/⌘ + S` save, `Tab` indentation, live JSON validation, live Markdown **Split** preview while typing, and an unsaved-changes confirmation before discarding or switching files.

SSH and WSL transfers run over `ssh` / `wsl.exe` with the terminal's connection settings: files are streamed with `cat`, folders with `tar`; a file is written under a temporary name and renamed when complete. The shell's directory comes from the shell itself (OSC 7), from tmux (`pane_current_path`), or on Linux from the shell process marked with `TERMCLAW_SID`; otherwise the project folder is used.

## Monitor

Turn on **Monitor** in the project editor and the project gets a **Monitor** tab (sidebar and project header) for the machine behind the project — an SSH host, a WSL distribution or this computer when it runs Linux:

- **Cards** — CPU (user / system / iowait, per-core bars), memory with cache and swap, disk I/O and network I/O, each with a two-minute chart.
- **Basic information** — host name, system, kernel, architecture, CPU model, uptime, load average, number of processes.
- **Disk usage** — size, used and free per volume and mount point (pseudo file systems are hidden; *show all mounts* adds boot, snap and container mounts).
- **Disk I/O** — read / write throughput, IOPS and busy time per block device. **Network I/O** — throughput and totals per interface.
- **Programs** — the busiest processes with CPU, memory, threads and command line; sortable and filterable by command, user or PID.

How it works: one process on the machine prints a sample of `/proc` every 2 seconds over the project's connection (`ssh … sh -c`, `wsl.exe --exec bash`), and TermClaw computes the rates from consecutive samples. Nothing is installed on the machine and no port is opened; the process stops 15 seconds after you leave the tab.

## Git

Turn on **Git** in the project editor and click the **Git** icon in the project header to open the **Git** tab (closable, laid out like GitHub Desktop). The Git icon in the header and tab shows green when all repositories are clean and orange-red when uncommitted changes exist. TermClaw searches the configured folders on the project machine — SSH host, WSL distribution or this computer — for git repositories (one folder per line, empty = the start directory; default depth 3, hidden folders and `node_modules` are skipped).

- **Toolbar** — *Current repository* (all repositories found, with their branch and number of changes), *Current branch* (switch, create, rename, merge, delete; remote branches get a tracking branch), smart sync button (*Publish branch*, *Push* with commits ahead, *Pull* fast-forward, or *Fetch*, plus ▾ for direct fetch/pull/push), and **GitHub / GitLab / Bitbucket** actions (open repo/branch/commit in browser, create PR/MR, and view current branch PR/MR status & CI checks when `gh` or `glab` is installed).
- **Changes & Stashes** — changed files with checkboxes (stage/unstage individual files or commit all checked with summary and optional description, `Ctrl+Enter`), **Amend last commit**, and **Stashes** (stash changes, inspect diff, apply/pop/drop). Right-click a file to discard its changes (with confirmation), copy its path, or **Open in Files**.
- **History** — the last 300 commits with author, time, tags and branches; unpushed commits are marked ↑. Select a commit to inspect its message, files, and diffs; right-click to undo the last unpushed commit, revert a commit, copy its SHA, or open the commit on the web.

How it works: TermClaw runs the git command on the project machine — several commands in one script over one ssh connection, or git.exe directly for local projects on Windows — and refreshes the selected repository every 6 seconds while the tab is open. git never asks for passwords there, so push, pull and fetch need SSH keys or a credential helper that work without a prompt. Commits, pushes, discards and branch changes are written to the audit log.

## Windows machines over SSH

Windows 10 / 11 and Windows Server include an OpenSSH server. Choose **SSH** as the connection type and **Remote system: Windows**; sessions then open a PowerShell on the machine in a real terminal, so console programs and coding agents work. The start directory is a Windows path (`C:\Projects\app`) or `~\src` under the user's profile, and a start command runs in that PowerShell. Coding agents are installed and configured there with the Windows (PowerShell) installers, like for local Windows projects. tmux, Docker, Monitor, Git, the file browser and agent sessions need Linux or macOS and are not offered for these projects.

**ⓘ Windows SSH server setup** in the project editor shows the steps. In short, on the Windows machine in PowerShell as administrator:

```powershell
Add-WindowsCapability -Online -Name OpenSSH.Server~~~~0.0.1.0
Set-Service -Name sshd -StartupType 'Automatic'
Start-Service sshd
```

For key login, the public key of an administrator account goes into `C:\ProgramData\ssh\administrators_authorized_keys` (only Administrators and SYSTEM may access it), for other accounts into `~\.ssh\authorized_keys`. Projects of the former *PowerShell remoting (WinRM)* type are converted to SSH projects with Remote system Windows.

## Docker

![Docker tab](docs/screenshots/docker.png)

Turn on **Docker** in the project editor and the project gets a **Docker** tab (also in the sidebar and the project header):

- **Dashboard** — running / stopped containers, CPU of all containers (with history), memory used by containers and on the host, disk usage of the filesystem that holds Docker's data, split into images, volumes, containers and build cache, plus the host's load.
- **Containers** — state, image, compose project, published ports, live CPU (with sparkline), memory against the limit and network I/O, updated every 3 seconds. **■ / ▶ / ↻** stop, start and restart; **⋯** pauses / resumes, kills or removes; **Logs** opens a live log view (tail length, follow, timestamps, wrap, copy); **Shell** opens a terminal session in the project running `docker exec -it <container>` with bash, or sh when there is no bash.
- **Images** and **Volumes** — size, tags, which containers use them, mount points; **Browse** opens a Docker volume's contents read-only in the File Explorer (mounted with `:ro`, with full file preview and download); **✕** removes one.
- **Sorting** — click a column header (name, status, CPU, memory, network, size, containers, used by, created, …) to sort; click again to reverse. The choice is remembered per list.
- **Several at once** — tick the checkboxes (Shift+click selects a range, the header box selects everything shown) and use the bar above the list: start, stop, restart, pause, resume, kill or remove the selected containers, remove the selected images or volumes. Each item is tried; failures are listed with Docker's message (e.g. a volume still in use). Removing asks first and offers *force* (stop running containers / remove images stopped containers still reference) and, for containers, removing their anonymous volumes.
- **Cleanup & progress** — *Remove stopped…* for containers, *Remove unused…* for images (untagged only, or every image without a container) and volumes (anonymous only, or named ones too); displays a live progress bar while Docker runs and reports how much space was freed.

How it connects: TermClaw speaks the Docker Engine API through `docker system dial-stdio`, run on the project machine over the project's connection (`ssh … docker system dial-stdio`, `wsl.exe --exec docker system dial-stdio`, or locally) — the transport Docker itself uses for `DOCKER_HOST=ssh://`. Nothing listens on a local port (a forwarded Docker socket would give every local process root-equivalent access), and Docker contexts and rootless setups work as on the command line. The Docker CLI must be installed on the project machine and the user allowed to use the engine (e.g. member of the `docker` group); another CLI path can be set in the project editor. Polling only runs while the tab is visible; the connections close a minute after you leave it. Every action and cleanup is recorded in the audit log.

## MCP server

![MCP server page with OAuth sign-in and tokens](docs/screenshots/mcp-server.png)

Streamable HTTP at `http://127.0.0.1:47900/mcp` (bind address and port configurable, can be turned off). Every request needs `Authorization: Bearer <token>`: a token created in the app (full or read-only, stored as a hash, revocable and renewable) or an OAuth access token.

| Tool | Purpose |
|---|---|
| `list_projects`, `list_sessions` | projects and sessions with status and kind (agent or terminal) |
| `send_to_session` | send a prompt / text to a session (with Enter) |
| `read_output` | last N lines or output since a marker; agent sessions return messages |
| `wait_until_idle` | blocks until the session is waiting (with timeout) |
| `wait_for_any_idle` | blocks until one of several sessions is done |
| `open_session` | open a session (default configuration, optionally an agent) |
| `run_command` | run a saved command |
| `list_hosts`, `find_free_host` | host directory, find a free host |
| `create_directory` | create a directory in a host's workspace folder |
| `create_project` | create a project on a host and open a session with a start command |

Resources: `session://<project>/<name>/status`, subscribable. The server instructions tell clients to prefer agent sessions for delegating work and terminals for shell commands. Permissions on the MCP page enable actions with side effects individually; by default only sessions shared with MCP are visible, and orchestrator sessions are never a target. All MCP, orchestrator and external requests go to the **Audit log** and `audit.log`.

Connect Claude Code:

```bash
claude mcp add --transport http termclaw http://127.0.0.1:47900/mcp --header "Authorization: Bearer <token>"
```

Clients that only speak stdio use the bridge binary `termclaw-mcp-stdio` that ships next to the app (`TERMCLAW_MCP_TOKEN=<token> termclaw-mcp-stdio [url]`).

### OAuth sign-in (claude.ai and other web clients)

![Approval of a claude.ai sign-in in the app](docs/screenshots/oauth-approval.png)

claude.ai connectors sign in with OAuth 2.1 and cannot send a fixed `Authorization` header. Turn on **Allow OAuth sign-in** on the MCP page, set the **Public URL** (the HTTPS URL of `/mcp` behind your reverse proxy or tunnel, e.g. `https://termclaw.example.com/mcp`) and pick the authorization server:

- **Built-in:** the app is its own authorization server (RFC 9728 / RFC 8414 metadata, Client ID Metadata Documents and Dynamic Client Registration, PKCE S256, rotating refresh tokens). When a client signs in, the app shows who wants access and where it returns to; you approve with read-only or full access, or deny. Approved sign-ins are listed and can be revoked. In claude.ai choose *Use Claude's published identity*.
- **External identity provider** (authentik, Keycloak, Entra ID, …): the provider signs users in, the app validates its JWT access tokens (JWKS signature, issuer, expiry, `aud`/`azp` among the allowed client ids) and maps a group claim to access (required group, group with full access). **Test provider** checks discovery and keys. Providers without automatic client registration (e.g. authentik): create an OAuth2/OpenID application with redirect URI `https://claude.ai/api/mcp/auth_callback` and enter its client id under *Advanced settings* in claude.ai.

In claude.ai: **Customize → Connectors → Add custom connector** with the public URL. claude.ai connects from Anthropic's servers (`160.79.104.0/21`), so the public URL (and an external provider) must be reachable from the internet. The proxy must pass `/mcp`, `/oauth/` and `/.well-known/oauth-*`; [docs/nginx.conf](docs/nginx.conf) has examples for a dedicated host name and for a path prefix.

## Coding agents: install, MCP servers, skills and APM

![Agents menu of a project](docs/screenshots/agents-menu.png)

**Agents ▾** in the project header installs coding agents and deploys MCP servers, skills and APM packages to them. Supported agents: Claude Code, Codex CLI, OpenCode, Antigravity CLI (agy), GitHub Copilot CLI, pi, Cursor CLI and Qwen Code.

- **Install** types the agent's official install command into the active terminal (PowerShell variant for local Windows projects, shell variant for macOS/Linux, SSH and WSL), so you see the output and can answer prompts.
- **Library** (sidebar): MCP servers (stdio command or HTTP URL; env vars and headers are encrypted with the OS keychain), your skills folder (`<name>/SKILL.md` + files), Git sources for skills and APM packages.
- **Project editor → Coding agents:** pick MCP servers, skills and APM packages for the project, the target agents (all installed, or a selection) and the scope (project folder or home directory).
- **Deploy MCP & skills (update)** detects the installed agents on the project's machine and writes each agent's own config format (e.g. `.mcp.json` and `.claude/skills` for Claude Code, `opencode.json` for OpenCode, `~/.codex/config.toml` for Codex). Your own entries are never changed; deselected servers and skills are removed on the next deploy. What was deployed is recorded in `.termclaw/deployed.json`.

![Library with MCP servers, skills and APM packages](docs/screenshots/library.png)

**Skills from Git:** Git sources (https or ssh URL, or GitHub shorthand `owner/repo[/path][#ref]`, optional branch/tag and sub-folder) are downloaded with your local git into the skills folder. Every folder with a `SKILL.md` becomes a skill and is deployed like your own; the target machines need no Git access. **Agents ▾ → Update skills from Git and deploy** does both in one step. Name conflicts are marked and not deployed.

**APM packages** ([Agent Package Manager](https://github.com/microsoft/apm)): references such as `microsoft/apm-sample-package`, `owner/repo/path#v1.2`, `plugin@marketplace` or a Git URL. Two ways to use one: **Download skills** fetches the package with the app and adds its skills to the library; or select the package in a project, and Deploy installs it with APM on the project machine (uninstalls deselected packages, `--target` set to the agents found). **Agents ▾** also checks for and installs package updates, lists installed packages and installs or updates APM itself.

Codex and Copilot read MCP servers only from the home directory; use the user scope for them. Every agent is one adapter in `termclaw-rs/crates/termclaw-coding-agents` on a shared interface; the runner does one read and one write pass over PowerShell or `sh`.

## Orchestrators

Under **Orchestrators** you create coordinators, each with a name, system prompt (templates *Developer + reviewer*, *Watch*), model, maximum rounds and the watched sessions. On start the app launches its own `opencode serve`, registers the app's MCP server with a token limited to those sessions, and creates an OpenCode session with the system prompt. When a watched session finishes, the event and its latest output go to the orchestrator as a message (queued if it is busy). Brakes: maximum rounds, pause, interrupt, stop. A session can only belong to one orchestrator.

## Scheduled prompts

Under **Scheduled** you set up prompts that are sent on their own: a name, where it goes (a session of a project or an orchestrator), the prompt and the times — every hour, every day, Monday to Friday, chosen weekdays, or a cron expression (`minute hour day month weekday`, local time). Examples: a nightly "update the dependencies and run the tests" to an agent session, a weekly "triage the open issues" to an orchestrator.

- **If it is busy:** wait until the target is idle (up to a number of minutes), skip the run, or send anyway.
- **Not running:** fail, or start it first — a session opens with the terminal of that name from the project's *Start all terminals* list (else the default session), an orchestrator is started. The prompt is sent once the session waits for input.
- **Only if:** a command on the project's machine that runs before each time; the prompt is only sent when it ends with exit code 0 (e.g. `test -n "$(git -C ~/app status --porcelain)"`).
- A terminal gets the prompt typed in with Enter (several lines as one paste when the program supports it), agent sessions and orchestrators get it as a message. For an orchestrator it counts as a new task, so its round counter starts again.
- **Run now** sends the prompt right away; **History** shows the last 20 runs (sent, skipped, failed) with the reason. Failed runs send a desktop notification, and every run is in the audit log.

Schedules run while the app is open; times that pass while it is closed are skipped. A renamed session keeps its schedules.

## Web interface & background mode

TermClaw can run in the background on one computer and serve its full UI — live terminals, File Explorer & editor, Git, Docker, Monitor and agent sessions — to any web browser locally or remotely.

- **Quick toggle in the UI:** click the **globe icon** in the bottom-left utility bar (or go to **Settings → Web interface & background mode**) to enable the Web UI and background tray immediately — no restart required.
- **Local or remote access:** bind to `127.0.0.1` (default, this computer only — also great for browser automation) or `0.0.0.0` (reachable over LAN, Tailscale or a reverse proxy), on port `47901` by default.
- **Token-protected sign-in:** every API call and SSE event stream requires the machine-local access token (never exported in `config.json`, rotatable at any time). Use **Copy URL** or **Open in browser** for 1-click sign-in (`/?token=…` sets an `HttpOnly` cookie and strips the token from the URL), or sign in via the built-in login form.
- **Background tray & headless mode:** when **Background mode** is enabled, closing the window keeps TermClaw running in the Windows taskbar notification area or macOS menu bar (with *Show TermClaw*, *Open Web UI*, *Copy Web UI URL* and *Quit*). Enable **Start hidden** — or launch with `--headless --web` (plus optional `--web-port=<port>` / `--web-bind=<addr>`, or env vars `TERMCLAW_WEB=1`, `TERMCLAW_HEADLESS=1`, `TERMCLAW_WEB_PORT`, `TERMCLAW_WEB_BIND`) — to start directly in the background without opening a desktop window.

## Developer hosts

Under **Hosts** you register your development machines once (name, hostname, port, user, workspace folder, tags). Projects reference a host, and the **+** button next to **Hosts** opens standalone local or SSH terminals directly without creating a project. The app checks reachability every 30 s and counts sessions per host; *Check SSH* also counts the tmux sessions there. MCP clients can find a free host and create projects on it.

## Data

`config.json`, `audit.log` and orchestrator working folders live in the app data folder (Settings → Open data folder). Export / import as JSON via Settings or the File menu; tokens and OAuth grants are not exported.

## Development

TermClaw is written in Rust (Tauri 2) in [`termclaw-rs/`](termclaw-rs/); the renderer in `src/renderer` is bundled with esbuild and embedded into the app. You need Node.js 22+, a Rust toolchain (stable) and, on Windows, the WebView2 runtime.

```bash
npm install
npm start
```

`npm start` bundles the renderer and runs the desktop app (`cargo run -p termclaw-app`). `termclawd` is the same app without a window (`termclawd --web --web-port=47901`).

On Windows, `build-win.bat` does all steps: `build-win.bat` builds the NSIS installer and the portable exe, `build-win.bat dir` only the exe, `build-win.bat test` runs the Rust unit tests first. On a Mac, `./build-mac.sh` builds the .app, dmg and zip (`./build-mac.sh dir`, `./build-mac.sh test`). The output goes to `release/`. `npm run dist:win` / `npm run dist:mac` call these scripts (macOS packages must be built on a Mac).

Tests (renderer tests with `node --test`, then `cargo test --workspace`):

```bash
npm test
```

```bash
npm run e2e
```

The E2E script builds `termclawd` and drives its Web UI through Playwright (`npm run test:e2e:packaged` smoke-tests a built binary). Environment variables enable additional parts: `TERMCLAW_E2E_SSH=user@host:port` (SSH target with key login and tmux), `TERMCLAW_E2E_WSL=Ubuntu`, `TERMCLAW_E2E_OPENCODE=1` (agent sessions and orchestrators; needs a working OpenCode model, choose one with `TERMCLAW_E2E_OPENCODE_MODEL=provider/model`), `TERMCLAW_E2E_COPILOT=1`, `TERMCLAW_E2E_APM=1`, `TERMCLAW_E2E_DOCKER=1` (Docker tab against the Docker engine in the WSL distribution; needs the `alpine` image there).

Screenshots for this README are taken from the real app with a demo setup:

```bash
npm run build:renderer && (cd termclaw-rs && cargo build -p termclawd) && node scripts/screenshots/take.js
```

The app icon is drawn in `build/icon.svg`. After changing it, export a 1024×1024 PNG and regenerate the app icons in `termclaw-rs/crates/termclaw-app/icons` with:

```bash
cd termclaw-rs/crates/termclaw-app && cargo tauri icon ../../../build/icon.png
```

Stack: Rust, Tauri 2, tokio, portable-pty, xterm.js, OpenCode (server API), Agent Client Protocol.

### Versions and releases

The release number is in [`version.txt`](version.txt). Every build copies it into `package.json` and `termclaw-rs/Cargo.toml`, so the app, the exe file version and the file names use it. To publish a release, edit `version.txt` (e.g. `0.3.0`) and run:

```powershell
.\release.ps1
```

The script checks that you are on an up-to-date `main` with no other uncommitted changes and that the tag does not exist yet, writes the version into `package.json`, runs the unit tests, commits, asks for confirmation, pushes `main` and the tag `v<version>`. `-DryRun` only shows what it would do.

The tag starts `.github/workflows/release.yml`: it checks that the tag is on `main` and matches `version.txt`, builds the Windows x64 installer and portable exe and the macOS Apple silicon dmg and zip, starts each packaged app once, and creates the GitHub release. `.github/workflows/build.yml` (manual start) runs the full test suite on Windows and macOS.

## License

MIT — see [LICENSE](LICENSE).

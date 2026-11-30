//! Port of connect.js: builds the process command line for a session (local shell, WSL or ssh, optionally
//! wrapped in tmux) and for background commands on a project's machine.
use crate::util::{self, get, s, truthy};
use serde_json::{json, Map, Value};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};

pub const IS_WIN: bool = cfg!(windows);
pub const SSH_BIN: &str = if IS_WIN { "ssh.exe" } else { "ssh" };

/// A process to start: `{ file, args, cwd, postStart, tmuxName, passwordFill, env }`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Spec {
    pub file: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Text typed into the terminal once the shell is up.
    pub post_start: String,
    pub tmux_name: Option<String>,
    /// A stored password is typed at ssh's password prompt.
    pub password_fill: bool,
    /// Extra environment on top of this process' own.
    pub env: Option<Vec<(String, String)>>,
}

impl Spec {
    pub fn new(file: impl Into<String>, args: Vec<String>) -> Spec {
        Spec { file: file.into(), args, ..Default::default() }
    }
    pub fn with_env(mut self, env: Option<Vec<(String, String)>>) -> Spec {
        self.env = env;
        self
    }
    /// A `std::process::Command` with args, env and cwd (no window on Windows).
    pub fn command(&self) -> std::process::Command {
        let mut c = std::process::Command::new(&self.file);
        c.args(&self.args);
        if let Some(env) = &self.env {
            c.envs(env.iter().map(|(k, v)| (k, v)));
        }
        if let Some(d) = &self.cwd {
            c.current_dir(d);
        }
        crate::proc::no_window(&mut c);
        c
    }
    /// Same as [`Spec::command`] for tokio.
    pub fn tokio_command(&self) -> tokio::process::Command {
        let mut c = tokio::process::Command::from(self.command());
        c.kill_on_drop(true);
        c
    }
}

/// POSIX single-quote escaping for remote / WSL shells.
pub fn shq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "'\\''"))
}

/// PowerShell single-quote escaping.
pub fn psq(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn slug(s: &str, keep: &str) -> String {
    let mut out = String::new();
    let mut dash = false;
    for c in s.to_lowercase().chars() {
        if c.is_ascii_lowercase() || c.is_ascii_digit() || keep.contains(c) {
            out.push(c);
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    out.trim_matches('-').to_string()
}

/// Prefix for all tmux sessions belonging to a project (`termclaw-<slug>-`).
pub fn tmux_prefix(project: &Value) -> String {
    let f = |v: &str| Some(slug(v, "_-")).filter(|x| !x.is_empty()).unwrap_or_else(|| "x".into());
    format!("termclaw-{}-", f(&util::js_string(get(project, "name")).replace("null", "")))
}

/// tmux session names may not contain '.' or ':'.
pub fn tmux_name(project: &Value, session_name: &str) -> String {
    let f = |v: &str| Some(slug(v, "_-")).filter(|x| !x.is_empty()).unwrap_or_else(|| "x".into());
    format!("{}{}", tmux_prefix(project), f(session_name))
}

/// Lists active tmux sessions as tab-separated lines:
/// name \t windows \t attached \t created \t activity \t command \t path
pub const TMUX_LIST_SCRIPT: &str = "PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin\"; if ! command -v tmux >/dev/null 2>&1; then printf '__NO_TMUX__\\n'; exit 0; fi; tmux list-sessions -F '#{session_name}\t#{session_windows}\t#{session_attached}\t#{session_created}\t#{session_activity}\t#{pane_current_command}\t#{pane_current_path}' 2>/dev/null || true";

/// Parses the output of [`TMUX_LIST_SCRIPT`] into `(tmux_available, sessions)`.
pub fn parse_tmux_list(output: &str, project: Option<&Value>) -> (bool, Vec<Value>) {
    let lines: Vec<&str> = output.lines().map(|l| l.trim_end_matches('\r')).filter(|l| !l.trim().is_empty()).collect();
    if lines.iter().any(|l| l.trim() == "__NO_TMUX__") {
        return (false, vec![]);
    }
    let prefix = project.filter(|p| !s(p, "name").is_empty()).map(tmux_prefix).unwrap_or_default();
    let legacy_prefix = prefix.strip_prefix("termclaw-").map(|r| format!("atm-{r}")).unwrap_or_default();
    let mut sessions = vec![];
    for line in lines {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() < 3 || parts[0].is_empty() {
            continue;
        }
        let name = parts[0];
        let termclaw = name.starts_with("termclaw-") || name.starts_with("atm-");
        let opencode = termclaw && name.ends_with("-oc");
        let (belongs_to_project, session_name) = if !prefix.is_empty() && !opencode {
            if let Some(rest) = name.strip_prefix(&prefix) {
                (true, Some(rest).filter(|r| !r.is_empty()))
            } else if !legacy_prefix.is_empty() {
                if let Some(rest) = name.strip_prefix(&legacy_prefix) {
                    (true, Some(rest).filter(|r| !r.is_empty()))
                } else {
                    (false, None)
                }
            } else {
                (false, None)
            }
        } else {
            (false, None)
        };
        sessions.push(json!({
            "name": name,
            "windows": parts.get(1).and_then(|v| v.parse::<u64>().ok()).unwrap_or(1),
            "attached": parts.get(2).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0),
            "createdAt": parts.get(3).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) * 1000,
            "activityAt": parts.get(4).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0) * 1000,
            "command": parts.get(5).copied().unwrap_or(""),
            "path": parts.get(6).copied().unwrap_or(""),
            "termclaw": termclaw,
            "opencode": opencode,
            "belongsToProject": belongs_to_project,
            "sessionName": session_name,
        }));
    }
    (true, sessions)
}

/// Directory for use inside a POSIX shell: keep a leading ~ unquoted so it expands.
pub fn posix_dir(dir: &str) -> String {
    if dir.is_empty() {
        return String::new();
    }
    if dir == "~" {
        return "~".into();
    }
    if let Some(rest) = dir.strip_prefix("~/") {
        return format!("~/{}", shq(rest));
    }
    shq(dir)
}

pub const LOGIN_SHELL: &str = "{ s=${SHELL:-}; [ -x \"$s\" ] || { s=$(getent passwd \"$(id -un)\" 2>/dev/null | cut -d: -f7); [ -x \"$s\" ] || s=/bin/sh; echo \"[termclaw] \\$SHELL (${SHELL:-unset}) not found, starting $s\" >&2; }; exec \"$s\" -l; }";

/// Shell script that attaches to (or creates) a named tmux session, running `command` on creation.
pub fn tmux_script(name: &str, dir: &str, command: &str) -> String {
    let d = posix_dir(dir);
    let cd_part = if d.is_empty() { String::new() } else { format!("cd {d} 2>/dev/null; ") };
    let mut create = format!("tmux new-session -d -s {}{}", shq(name), if d.is_empty() { String::new() } else { format!(" -c {d}") });
    if !command.is_empty() {
        create += &format!(" && tmux send-keys -t {} {} Enter", shq(name), shq(command));
    }
    let take_over = match name.strip_prefix("termclaw-") {
        Some(rest) => {
            let legacy = format!("atm-{rest}");
            format!(
                "if tmux has-session -t {} 2>/dev/null; then tmux has-session -t {} 2>/dev/null && tmux rename-session -t {} {}; tmux rename-session -t {} {}; fi; ",
                shq(&format!("={legacy}")),
                shq(&format!("={name}")),
                shq(&format!("={name}")),
                shq(&format!("{name}-replaced")),
                shq(&format!("={legacy}")),
                shq(name)
            )
        }
        None => String::new(),
    };
    format!(
        "{cd_part}if command -v tmux >/dev/null 2>&1; then {take_over}tmux has-session -t {eq} 2>/dev/null || {{ {create}; }}; tmux set-option -t {eqc} mouse on >/dev/null 2>&1; exec tmux attach-session -t {eq}; else echo '[termclaw] tmux not found, starting plain shell'; {cmd}{LOGIN_SHELL}; fi",
        eq = shq(&format!("={name}")),
        eqc = shq(&format!("={name}:")),
        cmd = if command.is_empty() { String::new() } else { format!("{command}; ") },
    )
}

/// sid: marker in the shell's environment, so file transfers can find its current directory.
pub fn plain_script(dir: &str, sid: &str) -> String {
    let d = posix_dir(dir);
    format!(
        "{}{}{LOGIN_SHELL}",
        if sid.is_empty() { String::new() } else { format!("export TERMCLAW_SID={}; ", shq(sid)) },
        if d.is_empty() { String::new() } else { format!("cd {d} && ") }
    )
}

/// Connection data: `{ hostname, user, port }`.
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub hostname: String,
    pub user: String,
    pub port: Value,
}

/// A project either references a dev host or has inline host/user/port.
pub fn resolve_target(project: &Value, host: Option<&Value>) -> Target {
    let port = |v: &Value| if truthy(get(v, "port")) { get(v, "port").clone() } else { json!(22) };
    match host {
        Some(h) => Target {
            hostname: s(h, "hostname").into(),
            user: Some(s(project, "hostUser")).filter(|x| !x.is_empty()).unwrap_or(s(h, "user")).into(),
            port: port(h),
        },
        None => Target { hostname: s(project, "host").into(), user: s(project, "user").into(), port: port(project) },
    }
}

/// A terminal session on another dev host than the project's connection (session.hostId).
pub fn host_session_project(project: &Value, host: &Value) -> Value {
    let x11 = if s(project, "type") == "ssh" { get(project, "x11").clone() } else { json!("off") };
    util::spread(
        project,
        &json!({"id": "", "type": "ssh", "hostId": get(host, "id"), "hostUser": "", "host": "", "user": "", "directory": "", "remoteOs": "posix", "x11": x11}),
    )
}

/// Session name for a session on a dev host.
pub fn host_session_name(host: &Value) -> String {
    let n = [s(host, "name"), s(host, "hostname")].into_iter().find(|x| !x.is_empty()).unwrap_or("host");
    Some(slug(n, "_.-")).filter(|x| !x.is_empty()).unwrap_or_else(|| "host".into())
}

pub fn ssh_base_args(project: &Value, target: &Target) -> Vec<String> {
    let mut a = vec![];
    let port = util::js_number(&target.port).unwrap_or(0.0);
    if truthy(&target.port) && port != 22.0 {
        a.extend(["-p".into(), util::js_string(&target.port)]);
    }
    if truthy(get(project, "keepAlive")) {
        let iv = util::js_string(util::or(get(project, "keepAliveInterval"), &json!(30)));
        let cm = util::js_string(util::or(get(project, "keepAliveCountMax"), &json!(3)));
        a.extend(["-o".into(), format!("ServerAliveInterval={iv}"), "-o".into(), format!("ServerAliveCountMax={cm}")]);
    }
    a
}

type Lookup = Arc<dyn Fn(&Value, Option<&Value>) -> String + Send + Sync>;
struct Askpass {
    file: String,
    lookup: Option<Lookup>,
}
static ASKPASS: RwLock<Askpass> = RwLock::new(Askpass { file: String::new(), lookup: None });

/// Registers the askpass helper script and the password lookup (main.js `setAskpass`).
pub fn set_askpass(file: Option<String>, lookup: Option<Lookup>) {
    let mut a = ASKPASS.write().unwrap();
    if let Some(f) = file {
        a.file = f;
    }
    if lookup.is_some() {
        a.lookup = lookup;
    }
}

pub fn ssh_password(project: &Value, host: Option<&Value>) -> String {
    let a = ASKPASS.read().unwrap();
    if a.file.is_empty() {
        return String::new();
    }
    let f = a.lookup.clone();
    drop(a);
    f.map(|f| f(project, host)).unwrap_or_default()
}

/// Options for an ssh process without a terminal.
pub fn batch_opts(project: &Value, host: Option<&Value>) -> Vec<String> {
    let v: &[&str] = if ssh_password(project, host).is_empty() {
        &["-o", "BatchMode=yes"]
    } else {
        &["-o", "BatchMode=no", "-o", "NumberOfPasswordPrompts=1"]
    };
    v.iter().map(|x| x.to_string()).collect()
}

/// Extra environment for that ssh process, or None.
pub fn auth_env(project: &Value, host: Option<&Value>) -> Option<Vec<(String, String)>> {
    let pw = ssh_password(project, host);
    if pw.is_empty() {
        return None;
    }
    let file = ASKPASS.read().unwrap().file.clone();
    Some(vec![("SSH_ASKPASS".into(), file), ("SSH_ASKPASS_REQUIRE".into(), "force".into()), ("TERMCLAW_SSH_PASSWORD".into(), pw)])
}

pub fn ssh_dest(target: &Target) -> Result<String, String> {
    if target.hostname.is_empty() {
        return Err("No host configured for this project".into());
    }
    Ok(if target.user.is_empty() { target.hostname.clone() } else { format!("{}@{}", target.user, target.hostname) })
}

/// X11 forwarding: "off", "wsl" or "display".
pub fn x11_mode(project: &Value) -> &'static str {
    match s(project, "x11") {
        "wsl" if !IS_WIN => "display",
        "wsl" => "wsl",
        "display" => "display",
        _ => "off",
    }
}

/// SSH to a Windows machine (OpenSSH server).
pub fn windows_target(project: &Value) -> bool {
    s(project, "type") == "ssh" && s(project, "remoteOs") == "windows"
}

pub fn windows_session_command(dir: &str, sid: &str, command: &str) -> String {
    let mut lines = vec![];
    if !sid.is_empty() {
        lines.push(format!("$env:TERMCLAW_SID = {}", psq(sid)));
    }
    if !dir.is_empty() {
        let target = if dir == "~" {
            "$HOME".to_string()
        } else if let Some(rest) = dir.strip_prefix("~/").or_else(|| dir.strip_prefix("~\\")) {
            if rest.is_empty() { "$HOME".into() } else { format!("(Join-Path $HOME {})", psq(rest)) }
        } else {
            psq(dir)
        };
        lines.push(format!("Set-Location -LiteralPath {target} -ErrorAction Continue"));
    }
    if !command.is_empty() {
        lines.push(command.into());
    }
    let text = if lines.is_empty() { " ".to_string() } else { lines.join("\n") };
    let utf16: Vec<u8> = text.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
    use base64::Engine;
    format!("powershell.exe -NoLogo -NoExit -EncodedCommand {}", base64::engine::general_purpose::STANDARD.encode(utf16))
}

pub fn windows_only_terminal(what: &str) -> String {
    format!("{what} is not available for Windows machines (it needs a Linux or macOS shell on the machine).")
}

pub fn project_dir(project: &Value, host: Option<&Value>) -> String {
    if !s(project, "directory").is_empty() {
        return s(project, "directory").into();
    }
    host.map(|h| s(h, "workspace").to_string()).unwrap_or_default()
}

pub fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_else(|| PathBuf::from("/"))
}

/// `dir.replace(/^~(?=$|[\\/])/, home)`.
pub fn expand_home(dir: &str) -> PathBuf {
    if dir == "~" {
        return home();
    }
    if let Some(rest) = dir.strip_prefix("~/").or_else(|| if IS_WIN { dir.strip_prefix("~\\") } else { None }) {
        return home().join(rest);
    }
    PathBuf::from(dir)
}

fn env_shell(dflt: &str) -> String {
    std::env::var("SHELL").ok().filter(|x| !x.is_empty()).unwrap_or_else(|| dflt.into())
}

fn git_bash_candidates() -> Vec<PathBuf> {
    ["ProgramFiles", "ProgramW6432", "ProgramFiles(x86)", "LOCALAPPDATA"]
        .iter()
        .filter_map(|v| {
            let base = std::env::var(v).ok()?;
            let p = PathBuf::from(base);
            let p = if *v == "LOCALAPPDATA" { p.join("Programs").join("Git") } else { p.join("Git") };
            Some(p.join("bin").join("bash.exe"))
        })
        .collect()
}

pub fn find_git_bash() -> Option<PathBuf> {
    git_bash_candidates().into_iter().find(|p| p.is_file())
}

pub fn local_shell_label(id: &str) -> String {
    match id {
        "" => String::new(),
        "powershell" => "Windows PowerShell".into(),
        "pwsh" => "PowerShell 7".into(),
        "cmd" => "Command Prompt".into(),
        "gitbash" => "Git Bash".into(),
        "wsl" => "WSL (default distribution)".into(),
        _ if id.starts_with("wsl:") => format!("WSL: {}", &id[4..]),
        _ => id.rsplit('/').next().unwrap_or(id).into(),
    }
}

/// Short session name for a local shell.
pub fn local_shell_name(id: &str) -> String {
    if let Some(d) = id.strip_prefix("wsl:") {
        let mut out = String::new();
        let mut dash = false;
        for c in d.to_lowercase().chars() {
            if c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_' || c == '-' {
                out.push(c);
                dash = false;
            } else if !dash {
                out.push('-');
                dash = true;
            }
        }
        return format!("wsl-{out}");
    }
    match id {
        "powershell" | "pwsh" | "cmd" | "wsl" => id.into(),
        "gitbash" => "bash".into(),
        _ => id.rsplit('/').next().unwrap_or(id).into(),
    }
}

static SHELL_CACHE: std::sync::Mutex<Option<(i64, Value)>> = std::sync::Mutex::new(None);

/// Shells available on this computer: `[{id, label, menu}]`, cached for a minute.
pub fn detect_local_shells() -> Value {
    if let Some((at, list)) = SHELL_CACHE.lock().unwrap().clone() {
        if util::now_ms() - at < 60000 {
            return list;
        }
    }
    let mut ids: Vec<String> = vec![];
    if IS_WIN {
        let run = |f: &str, a: &[&str]| crate::proc::run_bytes(&Spec::new(f, a.iter().map(|x| x.to_string()).collect()), 8000).filter(|o| o.0 == 0).map(|o| o.1);
        ids.push("powershell".into());
        if run("where.exe", &["pwsh.exe"]).is_some() {
            ids.push("pwsh".into());
        }
        ids.push("cmd".into());
        if find_git_bash().is_some() {
            ids.push("gitbash".into());
        }
        if let Some(out) = run("wsl.exe", &["-l", "-q"]) {
            let u16s: Vec<u16> = out.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
            for l in String::from_utf16_lossy(&u16s).replace('\0', "").lines() {
                let l = l.trim();
                if !l.is_empty() && !l.starts_with("docker-desktop") {
                    ids.push(format!("wsl:{l}"));
                }
            }
        }
    } else {
        let shells: Vec<String> = std::fs::read_to_string("/etc/shells")
            .unwrap_or_default()
            .lines()
            .map(|l| l.trim().to_string())
            .filter(|l| l.starts_with('/'))
            .collect();
        let mut seen = std::collections::HashSet::new();
        let env = std::env::var("SHELL").ok().filter(|x| !x.is_empty());
        for sh in env.into_iter().chain(shells) {
            let base = sh.rsplit('/').next().unwrap_or(&sh).to_string();
            if seen.contains(&base) || !std::path::Path::new(&sh).exists() {
                continue;
            }
            seen.insert(base);
            ids.push(sh);
        }
    }
    let env = std::env::var("SHELL").unwrap_or_default();
    let login = ids.iter().find(|i| **i == env).or(ids.first()).cloned().unwrap_or_default();
    let list = Value::Array(ids.iter().map(|id| json!({"id": id, "label": local_shell_label(id), "menu": IS_WIN || *id == login})).collect());
    *SHELL_CACHE.lock().unwrap() = Some((util::now_ms(), list.clone()));
    list
}

/// Spawn spec for a local shell (no tmux). dir empty = home directory.
pub fn build_local_shell(shell: &Value, command: &str) -> Result<Spec, String> {
    let id = s(shell, "id");
    let dir = s(shell, "dir").trim().to_string();
    let base = Spec { cwd: Some(if dir.is_empty() { home() } else { expand_home(&dir) }), post_start: command.into(), ..Default::default() };
    if id == "wsl" || id.starts_with("wsl:") {
        if !IS_WIN {
            return Err("WSL shells are only available on Windows".into());
        }
        let mut args = vec![];
        if let Some(d) = id.strip_prefix("wsl:") {
            args.extend(["-d".to_string(), d.to_string()]);
        }
        args.extend(["--cd".to_string(), if dir.is_empty() { "~".into() } else { dir.clone() }]);
        return Ok(Spec { cwd: Some(home()), file: "wsl.exe".into(), args, ..base });
    }
    if IS_WIN {
        return match id {
            "powershell" | "" => Ok(Spec { file: "powershell.exe".into(), args: vec!["-NoLogo".into()], ..base }),
            "pwsh" => Ok(Spec { file: "pwsh.exe".into(), args: vec!["-NoLogo".into()], ..base }),
            "cmd" => Ok(Spec { file: "cmd.exe".into(), args: vec![], ..base }),
            "gitbash" => {
                let bash = find_git_bash().ok_or("Git Bash not found (looked for Git\\bin\\bash.exe in the program folders)")?;
                Ok(Spec {
                    file: bash.to_string_lossy().into(),
                    args: vec!["--login".into(), "-i".into()],
                    env: Some(vec![("CHERE_INVOKING".into(), "1".into())]),
                    ..base
                })
            }
            _ => Err(format!("Unknown local shell: {id}")),
        };
    }
    let file = if id.starts_with('/') { id.to_string() } else { env_shell("/bin/sh") };
    Ok(Spec { args: vec!["-l".into()], env: Some(vec![("SHELL".into(), file.clone())]), file, ..base })
}

/// Spawn spec for a terminal session.
pub fn build_spawn(project: &Value, host: Option<&Value>, session: &Value) -> Result<Spec, String> {
    let command = s(session, "command").to_string();
    if let Some(sh) = session.get("shell").filter(|v| v.is_object() && v.get("id").is_some()) {
        return build_local_shell(sh, &command);
    }
    let use_tmux = truthy(get(project, "tmux"));
    let custom_tmux = s(session, "tmuxName");
    let name = if !custom_tmux.is_empty() { custom_tmux.to_string() } else { tmux_name(project, s(session, "name")) };
    let dir = project_dir(project, host);
    let ptype = s(project, "type");

    if ptype == "ssh" {
        let target = resolve_target(project, host);
        let win = windows_target(project);
        let tmux_on = use_tmux && !win;
        let sid = s(session, "id");
        let script = if win {
            windows_session_command(&dir, sid, &command)
        } else if tmux_on {
            tmux_script(&name, &dir, &command)
        } else {
            plain_script(&dir, sid)
        };
        let mut ssh_args = vec!["-t".to_string()];
        ssh_args.extend(ssh_base_args(project, &target));
        ssh_args.push(ssh_dest(&target)?);
        ssh_args.push(script);
        let mut spec = Spec {
            file: SSH_BIN.into(),
            args: ssh_args.clone(),
            cwd: Some(home()),
            post_start: if !tmux_on && !win && !command.is_empty() { command.clone() } else { String::new() },
            tmux_name: if tmux_on { Some(name) } else { None },
            password_fill: !ssh_password(project, host).is_empty(),
            env: None,
        };
        match x11_mode(project) {
            "wsl" => {
                spec.file = "wsl.exe".into();
                let mut a = vec![];
                if !s(project, "wslDistro").is_empty() {
                    a.extend(["-d".to_string(), s(project, "wslDistro").to_string()]);
                }
                a.extend(["--exec".into(), "ssh".into(), "-Y".into()]);
                a.extend(ssh_args);
                spec.args = a;
            }
            "display" => {
                let mut a = vec!["-Y".to_string()];
                a.extend(ssh_args);
                spec.args = a;
                let display = Some(s(project, "x11Display").to_string())
                    .filter(|x| !x.is_empty())
                    .or_else(|| std::env::var("DISPLAY").ok().filter(|x| !x.is_empty()))
                    .unwrap_or_else(|| if IS_WIN { "localhost:0.0".into() } else { String::new() });
                if !display.is_empty() {
                    spec.env = Some(vec![("DISPLAY".into(), display)]);
                }
            }
            _ => {}
        }
        return Ok(spec);
    }

    if ptype == "wsl" {
        let mut args = vec![];
        if !s(project, "wslDistro").is_empty() {
            args.extend(["-d".to_string(), s(project, "wslDistro").into()]);
        }
        if !dir.is_empty() {
            args.extend(["--cd".to_string(), dir.clone()]);
        }
        if use_tmux {
            args.extend(["--".into(), "bash".into(), "-lc".into(), tmux_script(&name, "", &command)]);
        }
        return Ok(Spec {
            file: "wsl.exe".into(),
            args,
            cwd: Some(home()),
            post_start: if !use_tmux { command } else { String::new() },
            tmux_name: if use_tmux { Some(name) } else { None },
            ..Default::default()
        });
    }

    let cwd = if dir.is_empty() { home() } else { expand_home(&dir) };
    if IS_WIN {
        return Ok(Spec { file: "powershell.exe".into(), args: vec!["-NoLogo".into()], cwd: Some(cwd), post_start: command, ..Default::default() });
    }
    let shell = env_shell("/bin/zsh");
    if use_tmux {
        let script = tmux_script(&name, &cwd.to_string_lossy(), &command);
        return Ok(Spec { file: shell, args: vec!["-lc".into(), script], cwd: Some(cwd), tmux_name: Some(name), ..Default::default() });
    }
    Ok(Spec { file: shell, args: vec!["-l".into()], cwd: Some(cwd), post_start: command, ..Default::default() })
}

/// Command that lists active tmux sessions on the target, or None if tmux is unsupported there.
pub fn build_tmux_list(project: &Value, host: Option<&Value>) -> Result<Option<Spec>, String> {
    if windows_target(project) {
        return Ok(None);
    }
    let ptype = s(project, "type");
    if (ptype.is_empty() || ptype == "local") && host.is_none() && IS_WIN {
        return Ok(None);
    }
    build_remote_exec(project, host, TMUX_LIST_SCRIPT).map(Some)
}

/// Command that kills a tmux session on the target.
pub fn build_tmux_kill(project: &Value, host: Option<&Value>, name: &str) -> Result<Option<Spec>, String> {
    if windows_target(project) {
        return Ok(None);
    }
    let script = format!("PATH=\"$PATH:/opt/homebrew/bin:/usr/local/bin\"; tmux kill-session -t {} 2>/dev/null; true", shq(&format!("={name}")));
    match s(project, "type") {
        "ssh" => {
            let t = resolve_target(project, host);
            let mut a = batch_opts(project, host);
            a.extend(ssh_base_args(project, &t));
            a.push(ssh_dest(&t)?);
            a.push(script);
            Ok(Some(Spec::new("ssh", a).with_env(auth_env(project, host))))
        }
        "wsl" => Ok(Some(Spec::new("wsl.exe", wsl_exec(project, &script)))),
        _ if !IS_WIN => Ok(Some(Spec::new(env_shell("/bin/sh"), vec!["-lc".into(), script]))),
        _ => Ok(None),
    }
}

fn wsl_exec(project: &Value, script: &str) -> Vec<String> {
    let mut a = vec![];
    if !s(project, "wslDistro").is_empty() {
        a.extend(["-d".to_string(), s(project, "wslDistro").into()]);
    }
    a.extend(["--exec".into(), "bash".into(), "-lc".into(), script.into()]);
    a
}

/// Arguments for a background ssh process that only does port forwarding.
pub fn build_forward_args(project: &Value, host: Option<&Value>) -> Result<Vec<String>, String> {
    let t = resolve_target(project, host);
    let mut a: Vec<String> = vec!["-N".into(), "-o".into(), "ExitOnForwardFailure=yes".into()];
    a.extend(batch_opts(project, host));
    a.extend(ssh_base_args(project, &t));
    for f in get(project, "forwards").as_array().into_iter().flatten() {
        if !truthy(get(f, "local")) || !truthy(get(f, "remote")) {
            continue;
        }
        let n = |k: &str| util::js_string(&util::num(util::js_number(get(f, k)).unwrap_or(f64::NAN)));
        let rh = Some(s(f, "remoteHost")).filter(|x| !x.is_empty()).unwrap_or("localhost");
        a.extend(["-L".into(), format!("127.0.0.1:{}:{}:{}", n("local"), rh, n("remote"))]);
    }
    a.push(ssh_dest(&t)?);
    Ok(a)
}

/// Run one command on the target and capture its output.
pub fn build_remote_exec(project: &Value, host: Option<&Value>, script: &str) -> Result<Spec, String> {
    if windows_target(project) {
        return Err(windows_only_terminal("This feature"));
    }
    let ptype = s(project, "type");
    if ptype == "ssh" || (ptype.is_empty() && host.is_some()) {
        let t = resolve_target(project, host);
        let mut a = batch_opts(project, host);
        a.extend(["-o".into(), "ConnectTimeout=8".into()]);
        a.extend(ssh_base_args(project, &t));
        a.push(ssh_dest(&t)?);
        a.push(script.into());
        return Ok(Spec::new("ssh", a).with_env(auth_env(project, host)));
    }
    if ptype == "wsl" {
        return Ok(Spec::new("wsl.exe", wsl_exec(project, script)));
    }
    if IS_WIN {
        return Ok(Spec::new("powershell.exe", vec!["-NoProfile".into(), "-Command".into(), script.into()]));
    }
    Ok(Spec::new(env_shell("/bin/sh"), vec!["-lc".into(), script.into()]))
}

/// Value form of a spec (for debugging / the MCP API).
pub fn spec_json(s: &Spec) -> Value {
    let mut m = Map::new();
    m.insert("file".into(), json!(s.file));
    m.insert("args".into(), json!(s.args));
    Value::Object(m)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_quoting() {
        assert_eq!(shq("it's"), "'it'\\''s'");
        assert_eq!(tmux_name(&json!({"name": "My.Proj"}), "Main Shell"), "termclaw-my-proj-main-shell");
        assert_eq!(tmux_name(&json!({}), "..."), "termclaw-x-x");
        assert_eq!(posix_dir("~/a b"), "~/'a b'");
        assert_eq!(host_session_name(&json!({"hostname": "Dev.Box 1"})), "dev.box-1");
        assert_eq!(local_shell_name("wsl:Ubuntu 22.04"), "wsl-ubuntu-22-04");
        assert_eq!(local_shell_name("/bin/zsh"), "zsh");
    }

    #[test]
    fn ssh_spawn() {
        let p = json!({"type": "ssh", "name": "p", "host": "h", "user": "u", "port": 2222, "directory": "~/w", "keepAlive": true});
        let s = build_spawn(&p, None, &json!({"id": "s1", "name": "a", "command": "ls"})).unwrap();
        assert_eq!(s.file, SSH_BIN);
        assert_eq!(&s.args[..8], &["-t", "-p", "2222", "-o", "ServerAliveInterval=30", "-o", "ServerAliveCountMax=3", "u@h"]);
        assert!(s.args[8].starts_with("export TERMCLAW_SID='s1'; cd ~/'w' && "));
        assert_eq!(s.post_start, "ls");
        let h = json!({"id": "h1", "hostname": "box", "user": "hu", "workspace": "/ws"});
        let t = resolve_target(&json!({"hostUser": "other"}), Some(&h));
        assert_eq!((t.hostname.as_str(), t.user.as_str(), t.port.clone()), ("box", "other", json!(22)));
        assert!(build_spawn(&json!({"type": "ssh"}), None, &json!({})).unwrap_err().contains("No host"));
    }

    #[test]
    fn forwards_and_exec() {
        let p = json!({"type": "ssh", "host": "h", "forwards": [{"local": "8080", "remote": 80}, {"local": 1}]});
        let a = build_forward_args(&p, None).unwrap();
        assert!(a.contains(&"127.0.0.1:8080:localhost:80".to_string()));
        assert_eq!(a.last().unwrap(), "h");
        let e = build_remote_exec(&p, None, "echo hi").unwrap();
        assert!(e.args.contains(&"ConnectTimeout=8".to_string()));
        assert!(build_remote_exec(&json!({"type": "ssh", "remoteOs": "windows"}), None, "x").is_err());
    }

    #[test]
    fn windows_command_encodes_utf16() {
        let c = windows_session_command("~/x", "", "");
        let b64 = c.rsplit(' ').next().unwrap();
        use base64::Engine;
        let raw = base64::engine::general_purpose::STANDARD.decode(b64).unwrap();
        let u: Vec<u16> = raw.chunks(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
        assert_eq!(String::from_utf16(&u).unwrap(), "Set-Location -LiteralPath (Join-Path $HOME 'x') -ErrorAction Continue");
    }

    #[test]
    fn tmux_list_parsing_and_custom_attach() {
        let p = json!({ "name": "My Proj", "type": "ssh", "host": "h", "tmux": true });
        assert_eq!(tmux_prefix(&p), "termclaw-my-proj-");

        let (avail, none) = parse_tmux_list("__NO_TMUX__\n", Some(&p));
        assert!(!avail);
        assert!(none.is_empty());

        let sample = [
            "termclaw-my-proj-shell-1\t2\t0\t1700000000\t1700000500\tzsh\t/home/me/proj",
            "atm-my-proj-old\t1\t0\t1700000000\t1700000400\tbash\t/tmp",
            "termclaw-my-proj-agent-oc\t1\t0\t1700000000\t1700000300\topencode\t/home/me/proj",
            "manual-dev\t3\t1\t1700000000\t1700000600\tvim\t/srv/app",
        ]
        .join("\n");
        let (avail, list) = parse_tmux_list(&sample, Some(&p));
        assert!(avail);
        assert_eq!(list.len(), 4);
        assert_eq!(list[0]["name"], json!("termclaw-my-proj-shell-1"));
        assert_eq!(list[0]["belongsToProject"], json!(true));
        assert_eq!(list[0]["sessionName"], json!("shell-1"));
        assert_eq!(list[0]["windows"], json!(2));
        assert_eq!(list[0]["attached"], json!(0));
        assert_eq!(list[0]["command"], json!("zsh"));
        assert_eq!(list[0]["path"], json!("/home/me/proj"));
        // Legacy atm- prefix matches the project too
        assert_eq!(list[1]["belongsToProject"], json!(true));
        assert_eq!(list[1]["sessionName"], json!("old"));
        // OpenCode background server tmux session is tagged separately
        assert_eq!(list[2]["opencode"], json!(true));
        assert_eq!(list[2]["belongsToProject"], json!(false));
        // Non-termclaw session
        assert_eq!(list[3]["termclaw"], json!(false));
        assert_eq!(list[3]["belongsToProject"], json!(false));
        assert_eq!(list[3]["attached"], json!(1));

        // build_tmux_list returns None on remote Windows
        assert!(build_tmux_list(&json!({ "type": "ssh", "remoteOs": "windows", "host": "w" }), None).unwrap().is_none());
        let spec = build_tmux_list(&p, None).unwrap().unwrap();
        assert_eq!(spec.file, "ssh");

        // build_spawn honors explicit custom tmuxName override
        let sp = build_spawn(&p, None, &json!({ "id": "s1", "name": "manual-dev", "tmuxName": "manual-dev" })).unwrap();
        assert_eq!(sp.tmux_name.as_deref(), Some("manual-dev"));
        assert!(sp.args.last().unwrap().contains("attach-session -t '=manual-dev'"));
    }
}

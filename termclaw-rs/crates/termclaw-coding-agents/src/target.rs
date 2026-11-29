//! Port of coding-agents/target.js: execution target for agent setup. Runs a script on the project's
//! machine and builds file paths. "posix" = sh/bash on Linux/macOS (local, SSH or WSL), "powershell" = a
//! local Windows project or a Windows machine over SSH (OpenSSH server).
//! Scripts are passed via stdin, so there are no quoting or command-line length issues.
use base64::Engine;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termclaw_core::connect::{self, Spec, IS_WIN, SSH_BIN};
use termclaw_core::util::{self, s};

/// POSIX double-quote escaping (keeps the string literal inside "...").
pub fn dq(text: &str) -> String {
    let mut o = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '"' | '\\' | '$' | '`') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

/// PowerShell single-quote escaping.
pub fn psq(text: &str) -> String {
    connect::psq(text)
}

const BASH_OR_SH: &str = "command -v bash >/dev/null 2>&1 && exec bash -s || exec sh -s";
/// PowerShell bootstrap: read the real script from stdin and run it as one block.
const PS_BOOTSTRAP: &str = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; $s=[Console]::In.ReadToEnd(); Invoke-Expression $s";

/// Shell flavour of a target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Posix,
    PowerShell,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Posix => "posix",
            Kind::PowerShell => "powershell",
        }
    }
}

/// Base of a [`Loc`]: the user's home or the project folder.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Base {
    Home,
    Project,
}

impl Base {
    pub fn as_str(self) -> &'static str {
        match self {
            Base::Home => "home",
            Base::Project => "project",
        }
    }
}

/// A location `{base: 'home' | 'project', rel: 'a/b/c'}`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Loc {
    pub base: Base,
    pub rel: String,
}

impl Loc {
    pub fn home(rel: impl Into<String>) -> Loc {
        Loc { base: Base::Home, rel: rel.into() }
    }
    pub fn project(rel: impl Into<String>) -> Loc {
        Loc { base: Base::Project, rel: rel.into() }
    }
    /// `base:rel`, used as a map key.
    pub fn key(&self) -> String {
        format!("{}:{}", self.base.as_str(), self.rel)
    }
    /// The same base with a sub path appended (`rel/sub`).
    pub fn join(&self, sub: &str) -> Loc {
        Loc { base: self.base, rel: format!("{}/{}", self.rel, sub) }
    }
}

/// Result of [`Target::run`]: exit code (-1 when killed or not started), stdout, stderr.
#[derive(Clone, Debug, Default)]
pub struct RunOutput {
    pub code: i32,
    pub out: String,
    pub err: String,
}

/// Replaces a leading `~` (followed by end or one of `seps`) with `home`.
fn expand_tilde(dir: &str, home: &str, seps: &[char]) -> String {
    if let Some(rest) = dir.strip_prefix('~') {
        if rest.is_empty() || rest.starts_with(seps) {
            return format!("{home}{rest}");
        }
    }
    dir.to_string()
}

/// The execution target of a project (target.js `Target`).
#[derive(Clone, Debug)]
pub struct Target {
    pub project: Value,
    pub host: Option<Value>,
    pub remote_windows: bool,
    pub kind: Kind,
    pub dir: String,
}

impl Target {
    pub fn new(project: &Value, host: Option<&Value>) -> Target {
        let remote_windows = connect::windows_target(project);
        let local = s(project, "type") == "local";
        let kind = if (local && IS_WIN) || remote_windows { Kind::PowerShell } else { Kind::Posix };
        let dir = connect::project_dir(project, host);
        let home = connect::home().to_string_lossy().into_owned();
        // On a remote Windows machine ~ stays: it is resolved to $HOME there (see path_expr).
        let dir = if remote_windows {
            if dir.is_empty() { "~".into() } else { dir }
        } else if kind == Kind::PowerShell {
            if dir.is_empty() { home } else { expand_tilde(&dir, &home, &['\\', '/']) }
        } else if local {
            if dir.is_empty() { home } else { expand_tilde(&dir, &home, &['/']) }
        } else if dir.is_empty() {
            "~".into()
        } else {
            dir
        };
        Target { project: project.clone(), host: host.cloned(), remote_windows, kind, dir }
    }

    fn ssh_spec(&self, remote_cmd: String) -> Result<Spec, String> {
        let p = &self.project;
        let host = self.host.as_ref();
        let t = connect::resolve_target(p, host);
        let mut args = connect::batch_opts(p, host);
        args.extend(["-o".to_string(), "ConnectTimeout=10".to_string()]);
        args.extend(connect::ssh_base_args(&util::spread(p, &json!({"keepAlive": false})), &t));
        args.push(connect::ssh_dest(&t)?);
        args.push(remote_cmd);
        Ok(Spec::new(SSH_BIN, args).with_env(connect::auth_env(p, host)))
    }

    /// The process that reads the script from stdin.
    pub fn spawn_spec(&self) -> Result<Spec, String> {
        let p = &self.project;
        if self.kind == Kind::PowerShell {
            let utf16: Vec<u8> = PS_BOOTSTRAP.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
            let enc = base64::engine::general_purpose::STANDARD.encode(utf16);
            let args: Vec<String> =
                ["-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-EncodedCommand", &enc].iter().map(|x| x.to_string()).collect();
            if !self.remote_windows {
                return Ok(Spec::new("powershell.exe", args));
            }
            // Windows OpenSSH runs the command through cmd.exe or PowerShell; the encoded form needs no quoting.
            let mut all = vec!["powershell.exe".to_string()];
            all.extend(args);
            return self.ssh_spec(all.join(" "));
        }
        match s(p, "type") {
            "ssh" => self.ssh_spec(BASH_OR_SH.into()),
            "wsl" => {
                let mut args = vec![];
                if !s(p, "wslDistro").is_empty() {
                    args.extend(["-d".to_string(), s(p, "wslDistro").to_string()]);
                }
                args.extend(["--", "sh", "-c", BASH_OR_SH].iter().map(|x| x.to_string()));
                Ok(Spec::new("wsl.exe", args))
            }
            _ => Ok(Spec::new("/bin/sh", vec!["-c".into(), BASH_OR_SH.into()])),
        }
    }

    /// Runs a script (timeout in ms; the JS default is 120000).
    pub async fn run(&self, script: &str, timeout_ms: u64) -> RunOutput {
        let spec = match self.spawn_spec() {
            Ok(s) => s,
            Err(e) => return RunOutput { code: -1, out: String::new(), err: e },
        };
        let input = if self.kind == Kind::PowerShell { script.to_string() } else { script.replace("\r\n", "\n") };
        let c = capture(spec.tokio_command(), Some(input.into_bytes()), timeout_ms, false).await;
        if let Some(e) = c.spawn_error {
            return RunOutput { code: -1, out: String::new(), err: e };
        }
        let mut err = c.err;
        if c.timed_out {
            err.push_str("\n[timeout]");
        }
        RunOutput { code: c.code.unwrap_or(-1), out: c.out, err }
    }

    /// A shell expression for the path of a location.
    pub fn path_expr(&self, loc: &Loc) -> String {
        let rel = loc.rel.trim_start_matches('/');
        if self.kind == Kind::PowerShell {
            let project_base = if self.dir == "~" {
                "$HOME".to_string()
            } else if let Some(rest) = self.dir.strip_prefix("~/").or_else(|| self.dir.strip_prefix("~\\")) {
                if rest.is_empty() { "$HOME".to_string() } else { format!("(Join-Path $HOME {})", psq(rest)) }
            } else {
                psq(&self.dir)
            };
            let base = if loc.base == Base::Home { "$HOME".to_string() } else { project_base };
            return format!("(Join-Path {base} {})", psq(&rel.replace('/', "\\")));
        }
        if loc.base == Base::Home {
            return format!("\"$HOME/{}\"", dq(rel));
        }
        let d = &self.dir;
        if d == "~" {
            return format!("\"$HOME/{}\"", dq(rel));
        }
        if let Some(rest) = d.strip_prefix("~/") {
            return format!("\"$HOME/{}/{}\"", dq(rest.strip_suffix('/').unwrap_or(rest)), dq(rel));
        }
        format!("\"{}/{}\"", dq(d.strip_suffix('/').unwrap_or(d)), dq(rel))
    }

    /// Human-readable path for reports.
    pub fn display_path(&self, loc: &Loc) -> String {
        let ps = self.kind == Kind::PowerShell;
        let rel = if ps { loc.rel.replace('/', "\\") } else { loc.rel.clone() };
        if loc.base == Base::Home {
            return format!("{}{}", if ps { "%USERPROFILE%\\" } else { "~/" }, rel);
        }
        let sep = if ps { "\\" } else { "/" };
        let d = self.dir.strip_suffix(['\\', '/']).unwrap_or(&self.dir);
        format!("{d}{sep}{rel}")
    }

    /// Preamble that makes user-installed CLIs (npm, nvm, bun, native installers) findable.
    pub fn preamble(&self) -> String {
        if self.kind == Kind::PowerShell {
            return [
                "$ErrorActionPreference = 'Continue'",
                "$ProgressPreference = 'SilentlyContinue'",
                "$extra = @((Join-Path $HOME '.local\\bin'), (Join-Path $env:APPDATA 'npm'), (Join-Path $HOME '.bun\\bin'), (Join-Path $HOME '.opencode\\bin'))",
                "foreach ($d in $extra) { if ((Test-Path $d) -and -not (($env:Path -split ';') -contains $d)) { $env:Path = $d + ';' + $env:Path } }",
            ]
            .join("\n");
        }
        [
            "export PATH=\"$HOME/.local/bin:$HOME/.npm-global/bin:$HOME/.bun/bin:$HOME/.opencode/bin:$HOME/.cargo/bin:/opt/homebrew/bin:/usr/local/bin:$PATH\"",
            "for d in \"$HOME\"/.nvm/versions/node/*/bin; do [ -d \"$d\" ] && PATH=\"$d:$PATH\"; done",
            "export PATH",
        ]
        .join("\n")
    }

    // ---- script snippets ----

    /// Prints `@@V <first output line>` and `@@RC <exit code>`, or `@@NONE`. On WSL, Windows binaries
    /// reachable through /mnt/c are not Linux installs and count as missing.
    pub fn detect_snippet(&self, key: &str, bin: &str, version_args: &str) -> String {
        if self.kind == Kind::PowerShell {
            return format!(
                "Write-Output '@@TERMCLAW detect {key}'\n\
                 $c = Get-Command {} -ErrorAction SilentlyContinue | Select-Object -First 1\n\
                 if ($c) {{ $global:LASTEXITCODE = 0; try {{ $o = @(& $c.Source {version_args} 2>&1); $rc = $LASTEXITCODE; $v = ($o | Select-Object -First 1) -as [string] }} catch {{ $v = $_.Exception.Message; $rc = 1 }}; Write-Output ('@@V ' + $v); Write-Output ('@@RC ' + $rc) }} else {{ Write-Output '@@NONE' }}",
                psq(bin)
            );
        }
        format!(
            "echo '@@TERMCLAW detect {key}'\n\
             p=$(command -v {bin} 2>/dev/null)\n\
             case \"$p\" in ''|/mnt/[a-z]/*) echo '@@NONE' ;; *) v=$({bin} {version_args} 2>&1 </dev/null); rc=$?; echo \"@@V $(printf '%s\\n' \"$v\" | head -n 1)\"; echo \"@@RC $rc\" ;; esac"
        )
    }

    pub fn read_snippet(&self, key: &str, loc: &Loc) -> String {
        let p = self.path_expr(loc);
        if self.kind == Kind::PowerShell {
            return format!(
                "Write-Output '@@TERMCLAW file {key}'\n$p = {p}\n\
                 if (Test-Path -LiteralPath $p -PathType Leaf) {{ Write-Output ('@@B ' + [Convert]::ToBase64String([IO.File]::ReadAllBytes($p))) }} else {{ Write-Output '@@NONE' }}"
            );
        }
        format!("echo '@@TERMCLAW file {key}'\nif [ -f {p} ]; then printf '@@B '; base64 < {p} | tr -d '\\n\\r'; echo; else echo '@@NONE'; fi")
    }

    /// Writes a text file.
    pub fn write_snippet(&self, loc: &Loc, content: &str) -> String {
        self.write_snippet_b64(loc, &base64::engine::general_purpose::STANDARD.encode(content.as_bytes()))
    }

    /// Writes a file given as base64 (binary files).
    pub fn write_snippet_b64(&self, loc: &Loc, b64: &str) -> String {
        let p = self.path_expr(loc);
        if self.kind == Kind::PowerShell {
            return format!(
                "$p = {p}\nNew-Item -ItemType Directory -Force -Path (Split-Path -Parent $p) | Out-Null\n\
                 [IO.File]::WriteAllBytes($p, [Convert]::FromBase64String('{b64}'))"
            );
        }
        // Write through a temp file so a failed decode never truncates the original.
        // `set -e` ignores failures inside an && chain, so end the script explicitly when the chain fails.
        format!(
            "{{ mkdir -p \"$(dirname {p})\" && printf '%s' '{b64}' | base64 -d > {p}.termclaw-tmp && mv {p}.termclaw-tmp {p}; }} || {{ echo \"write failed: {p}\" >&2; exit 1; }}"
        )
    }

    pub fn remove_dir_snippet(&self, loc: &Loc) -> String {
        let p = self.path_expr(loc);
        if self.kind == Kind::PowerShell {
            return format!("$p = {p}\nif (Test-Path -LiteralPath $p) {{ Remove-Item -LiteralPath $p -Recurse -Force }}");
        }
        format!("rm -rf {p}")
    }

    /// Stop at the first failing statement (used around file writes, so a failed write never reports success).
    pub fn strict(&self, on: bool) -> String {
        match (self.kind, on) {
            (Kind::PowerShell, true) => "$ErrorActionPreference = 'Stop'".into(),
            (Kind::PowerShell, false) => "$ErrorActionPreference = 'Continue'".into(),
            (Kind::Posix, true) => "set -e".into(),
            (Kind::Posix, false) => "set +e".into(),
        }
    }

    pub fn echo(&self, text: &str) -> String {
        if self.kind == Kind::PowerShell {
            format!("Write-Output {}", psq(text))
        } else {
            format!("echo '{}'", text.replace('\'', "'\\''"))
        }
    }

    /// Runs cmd (optionally in a directory) and prints its output and exit status as a marker line.
    /// The command gets no input: the script itself arrives on stdin and must not be read by it.
    pub fn command_snippet(&self, key: &str, cmd: &str, cwd: Option<&Loc>) -> String {
        if self.kind == Kind::PowerShell {
            let cd = cwd.map(|l| format!("Push-Location -LiteralPath {}; ", self.path_expr(l))).unwrap_or_default();
            let back = if cwd.is_some() { " Pop-Location;" } else { "" };
            return format!(
                "Write-Output '@@TERMCLAW cmd {key}'\n$global:LASTEXITCODE = 0\n$env:NO_COLOR = '1'\ntry {{ {cd}{cmd} 2>&1 | ForEach-Object {{ \"$_\" }};{back} }} catch {{ Write-Output $_.Exception.Message; $global:LASTEXITCODE = 1 }}\nWrite-Output ('@@EXIT ' + $LASTEXITCODE)"
            );
        }
        let cd = cwd.map(|l| format!("cd {} && ", self.path_expr(l))).unwrap_or_default();
        format!("echo '@@TERMCLAW cmd {key}'\n( {cd}NO_COLOR=1 {cmd} ) </dev/null 2>&1; echo \"@@EXIT $?\"")
    }
}

// ---------- parsing script output ----------

/// A detected CLI: `{installed:false}`, `{installed, working:true, version}` or
/// `{installed, working:false, version:'', problem}`.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Detect {
    pub installed: bool,
    /// True unless found but broken (also true when not installed, like JS `det.working !== false`).
    pub working: bool,
    pub version: String,
    pub problem: String,
}

impl Detect {
    pub fn missing() -> Detect {
        Detect { installed: false, working: true, ..Default::default() }
    }
    pub fn to_json(&self) -> Value {
        if !self.installed {
            json!({"installed": false})
        } else if self.working {
            json!({"installed": true, "working": true, "version": self.version})
        } else {
            json!({"installed": true, "working": false, "version": "", "problem": self.problem})
        }
    }
}

/// Output of a command section: exit 0 (or `True` from PowerShell) and the printed lines.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CmdResult {
    pub ok: bool,
    pub output: String,
}

/// Parsed `@@TERMCLAW <type> <key>` sections.
#[derive(Clone, Debug, Default)]
pub struct Sections {
    pub detect: HashMap<String, Detect>,
    /// File contents (None = file missing).
    pub file: HashMap<String, Option<String>>,
    pub cmd: HashMap<String, CmdResult>,
}

fn b64_lenient(text: &str) -> Vec<u8> {
    use base64::engine::{general_purpose::GeneralPurpose, general_purpose::GeneralPurposeConfig, DecodePaddingMode};
    let eng = GeneralPurpose::new(
        &base64::alphabet::STANDARD,
        GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent).with_decode_allow_trailing_bits(true),
    );
    let clean: String = text.chars().filter(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=')).collect();
    eng.decode(clean.trim_end_matches('=')).unwrap_or_default()
}

/// Parse "@@TERMCLAW <type> <key>" sections from script output.
pub fn parse_sections(out: &str) -> Sections {
    // (type, key) -> lines; a repeated key replaces the earlier section
    let mut sections: Vec<(String, String, Vec<String>)> = vec![];
    let mut cur: Option<usize> = None;
    for raw in out.split('\n') {
        let line = raw.strip_suffix('\r').unwrap_or(raw);
        if let Some(rest) = line.strip_prefix("@@TERMCLAW ") {
            let mut it = rest.splitn(2, ' ');
            let (ty, key) = (it.next().unwrap_or(""), it.next().unwrap_or(""));
            if matches!(ty, "detect" | "file" | "cmd") && !key.is_empty() && !key.chars().any(char::is_whitespace) {
                sections.retain(|(t, k, _)| !(t == ty && k == key));
                sections.push((ty.into(), key.into(), vec![]));
                cur = Some(sections.len() - 1);
                continue;
            }
        }
        if let Some(i) = cur {
            sections[i].2.push(line.to_string());
        }
    }
    let mut res = Sections::default();
    for (ty, key, lines) in sections {
        match ty.as_str() {
            "detect" => {
                let v = lines.iter().find(|l| l.starts_with("@@V "));
                let rc = lines.iter().find(|l| l.starts_with("@@RC "));
                let d = match v {
                    None => Detect::missing(),
                    Some(v) if rc.is_some_and(|rc| rc[5..].trim() != "0") => {
                        Detect { installed: true, working: false, version: String::new(), problem: v[4..].trim().chars().take(200).collect() }
                    }
                    Some(v) => Detect { installed: true, working: true, version: v[4..].trim().to_string(), problem: String::new() },
                };
                res.detect.insert(key, d);
            }
            "file" => {
                let b = lines.iter().find(|l| l.starts_with("@@B "));
                res.file.insert(key, b.map(|b| String::from_utf8_lossy(&b64_lenient(b[4..].trim())).into_owned()));
            }
            _ => {
                let e = lines.iter().find(|l| l.starts_with("@@EXIT "));
                let status = e.map(|e| e[7..].trim()).unwrap_or("");
                let ok = status == "0" || status == "True";
                let output = lines.iter().filter(|l| !l.starts_with("@@EXIT ")).cloned().collect::<Vec<_>>().join("\n").trim().to_string();
                res.cmd.insert(key, CmdResult { ok, output });
            }
        }
    }
    res
}

// ---------- process capture ----------

pub(crate) struct Captured {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
    pub timed_out: bool,
    pub spawn_error: Option<String>,
}

/// Runs a command with optional stdin and a timeout (0 = none), keeping the output read so far when it
/// times out or is killed.
/// With `merged`, stderr is collected into `out` too (in arrival order).
pub(crate) async fn capture(mut cmd: tokio::process::Command, stdin: Option<Vec<u8>>, timeout_ms: u64, merged: bool) -> Captured {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return Captured { code: None, out: String::new(), err: String::new(), timed_out: false, spawn_error: Some(e.to_string()) },
    };
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        tokio::spawn(async move {
            let _ = pipe.write_all(&data).await;
            let _ = pipe.shutdown().await;
        });
    }
    let out = Arc::new(Mutex::new(Vec::<u8>::new()));
    let err = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut readers = vec![];
    if let Some(mut r) = child.stdout.take() {
        let b = out.clone();
        readers.push(tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                b.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        }));
    }
    if let Some(mut r) = child.stderr.take() {
        let b = if merged { out.clone() } else { err.clone() };
        readers.push(tokio::spawn(async move {
            let mut buf = [0u8; 8192];
            while let Ok(n) = r.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                b.lock().unwrap().extend_from_slice(&buf[..n]);
            }
        }));
    }
    let mut timed_out = false;
    let mut code = None;
    let mut spawn_error = None;
    let waited = if timeout_ms > 0 {
        tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await.ok()
    } else {
        Some(child.wait().await)
    };
    match waited {
        Some(Ok(st)) => code = st.code(),
        Some(Err(e)) => spawn_error = Some(e.to_string()),
        None => {
            timed_out = true;
            let _ = child.kill().await;
        }
    }
    for r in readers {
        let _ = tokio::time::timeout(Duration::from_secs(5), r).await;
    }
    let text = |b: &Arc<Mutex<Vec<u8>>>| String::from_utf8_lossy(&b.lock().unwrap()).into_owned();
    Captured { code, out: text(&out), err: text(&err), timed_out, spawn_error }
}

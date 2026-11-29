//! Port of files.js: file access for a project's machine — list directories, read/write text files,
//! upload and download files and folders. SSH and WSL go through `ssh` / `wsl.exe` with the data on
//! stdin/stdout (cat for files, tar for folders); local projects use the file system directly; Docker
//! volumes are browsed read-only through a tiny container.
use base64::Engine;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering as AtOrd};
use std::time::{Duration, Instant, UNIX_EPOCH};
use termclaw_core::connect::{self, build_remote_exec, posix_dir, project_dir, shq, windows_only_terminal, windows_target, Spec};
use termclaw_core::util::{self, get, s};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const IS_WIN: bool = cfg!(windows);

fn local_tar() -> String {
    if IS_WIN {
        let root = std::env::var("SystemRoot").ok().filter(|x| !x.is_empty()).unwrap_or_else(|| "C:\\Windows".into());
        Path::new(&root).join("System32").join("tar.exe").to_string_lossy().into_owned()
    } else {
        "tar".into()
    }
}

pub const MAX_TEXT_BYTES: u64 = 512 * 1024;
pub const MAX_IMAGE_BYTES: u64 = 5 * 1024 * 1024;

/// Progress callback: (bytes done, bytes total).
pub type Progress<'a> = Option<&'a (dyn Fn(u64, u64) + Send + Sync)>;

// ---------------------------------------------------------------------------------------------
// scripts

/// Lists a directory as "type\tsize\tmtime\tname\0" entries after the resolved path line.
/// GNU find (Linux), else stat -c (busybox), else BSD stat (macOS).
pub fn list_script(dir: &str) -> String {
    let body = r#"cd {DIR} || exit 3; pwd -P; printf '\0'
if find . -maxdepth 0 -printf '' >/dev/null 2>&1; then
  find . -mindepth 1 -maxdepth 1 -printf '%Y\t%s\t%T@\t%f\0' 2>/dev/null
elif stat -c '%F' . >/dev/null 2>&1; then
  for f in .[!.]* ..?* *; do [ -e "$f" ] || [ -L "$f" ] || continue; if [ -d "$f" ]; then t=d; else t=f; fi; printf '%s\t%s\t%s\t%s\0' "$t" "$(stat -c %s "$f")" "$(stat -c %Y "$f")" "$f"; done
else
  for f in .[!.]* ..?* *; do [ -e "$f" ] || [ -L "$f" ] || continue; if [ -d "$f" ]; then t=d; else t=f; fi; printf '%s\t%s\t%s\t%s\0' "$t" "$(stat -f %z "$f")" "$(stat -f %m "$f")" "$f"; done
fi"#;
    body.replacen("{DIR}", dir, 1)
}

/// Working directory of the session's shell, found by the TERMCLAW_SID marker in its environment (Linux /proc):
/// the newest shell process carrying the marker (so a nested shell wins).
pub fn cwd_script(sid: &str) -> String {
    let body = r#"bn=0; best=
for f in /proc/[0-9]*/environ; do
  grep -qzs {PAT} "$f" 2>/dev/null || continue
  p=${f%/environ}; n=${p#/proc/}
  case "$(cat "$p/comm" 2>/dev/null)" in bash|zsh|sh|fish|dash|ksh|mksh|ash) [ "$n" -gt "$bn" ] && { bn=$n; best=$p; } ;; esac
done
[ -n "$best" ] && readlink "$best/cwd""#;
    body.replacen("{PAT}", &shq(&format!("^TERMCLAW_SID={sid}$")), 1)
}

pub fn read_script(file_path: &str, limit: u64) -> String {
    format!(
        r#"f={}; [ -f "$f" ] || {{ echo "Not a readable file" >&2; exit 3; }}; wc -c < "$f" | tr -d ' \t\r\n'; printf '\n'; head -c {limit} "$f" | base64"#,
        shq(file_path)
    )
}

// ---------------------------------------------------------------------------------------------
// helpers

/// `Number(x) || 0` for a text field.
fn js_num_text(t: &str) -> f64 {
    let t = t.trim();
    if t.is_empty() {
        return 0.0;
    }
    match t.parse::<f64>() {
        Ok(f) if !f.is_nan() => f,
        _ => 0.0,
    }
}

/// JS `Math.round`.
fn js_round(f: f64) -> f64 {
    (f + 0.5).floor()
}

/// `localeCompare(b, undefined, { sensitivity: 'base' })` approximation: case- and accent-insensitive,
/// punctuation before digits before letters.
pub fn locale_base_cmp(a: &str, b: &str) -> Ordering {
    let key = |c: char| -> (u8, char) {
        let l = c.to_lowercase().next().unwrap_or(c);
        let l = strip_accent(l);
        let class = if l.is_alphabetic() {
            2
        } else if l.is_numeric() {
            1
        } else {
            0
        };
        (class, l)
    };
    let mut ai = a.chars().map(key);
    let mut bi = b.chars().map(key);
    loop {
        match (ai.next(), bi.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let o = x.cmp(&y);
                if o != Ordering::Equal {
                    return o;
                }
            }
        }
    }
}

fn strip_accent(c: char) -> char {
    match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' => 'a',
        'ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' => 'i',
        'ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
        'ù' | 'ú' | 'û' | 'ü' => 'u',
        'ý' | 'ÿ' => 'y',
        c => c,
    }
}

/// Folders first, then by name.
pub fn sort_entries(list: &mut [Value]) {
    list.sort_by(|a, b| {
        let (ta, tb) = (s(a, "type"), s(b, "type"));
        let t = if ta == tb {
            Ordering::Equal
        } else if ta == "dir" {
            Ordering::Less
        } else {
            Ordering::Greater
        };
        t.then_with(|| locale_base_cmp(s(a, "name"), s(b, "name")))
    });
}

/// Parses the output of [`list_script`].
pub fn parse_list(out: &str) -> Value {
    let mut parts = out.split('\0');
    let dir = parts.next().unwrap_or("").trim().to_string();
    let mut entries = vec![];
    for rec in parts {
        if rec.is_empty() {
            continue;
        }
        let rec = rec.strip_prefix('\n').unwrap_or(rec);
        let f: Vec<&str> = rec.split('\t').collect();
        let t = f.first().copied().unwrap_or("");
        let size = f.get(1).map(|x| js_num_text(x)).unwrap_or(0.0);
        let mtime = f.get(2).map(|x| js_round(js_num_text(x) * 1000.0)).unwrap_or(0.0);
        let name = if f.len() > 3 { f[3..].join("\t") } else { String::new() };
        if name.is_empty() || name == "." || name == ".." {
            continue;
        }
        entries.push(json!({
            "name": name,
            "type": if t == "d" { "dir" } else { "file" },
            "size": util::num(if size.is_finite() { size } else { 0.0 }),
            "mtime": util::num(if mtime.is_finite() { mtime } else { 0.0 }),
        }));
    }
    sort_entries(&mut entries);
    json!({ "path": dir, "entries": entries })
}

pub fn image_mime(p: &str) -> &'static str {
    let ext = Path::new(p).extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
    // path.extname("dir/.png") is "" (dot files have no extension)
    let base = Path::new(p).file_name().map(|b| b.to_string_lossy().into_owned()).unwrap_or_default();
    if base.starts_with('.') && base[1..].find('.').is_none() {
        return "";
    }
    match ext.as_str() {
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "bmp" => "image/bmp",
        "ico" => "image/x-icon",
        _ => "",
    }
}

fn is_binary(buf: &[u8]) -> bool {
    buf.iter().take(8192).any(|b| *b == 0)
}

pub fn build_read_result(file_path: &str, buf: &[u8], total: u64, limit: u64) -> Value {
    let mime = image_mime(file_path);
    let truncated = total > limit;
    if !mime.is_empty() {
        let data_url = if truncated {
            String::new()
        } else {
            format!("data:{mime};base64,{}", base64::engine::general_purpose::STANDARD.encode(buf))
        };
        return json!({"path": file_path, "size": total, "truncated": truncated, "binary": true, "mime": mime, "content": "", "dataUrl": data_url});
    }
    if is_binary(buf) {
        return json!({"path": file_path, "size": total, "truncated": false, "binary": true, "mime": "", "content": "", "dataUrl": ""});
    }
    json!({"path": file_path, "size": total, "truncated": truncated, "binary": false, "mime": "", "content": String::from_utf8_lossy(buf), "dataUrl": ""})
}

/// Parses "size\n<base64>" from [`read_script`].
fn parse_read_output(out: &str) -> (u64, Vec<u8>) {
    let (first, rest) = match out.find('\n') {
        Some(i) => (&out[..i], &out[i + 1..]),
        None => (out, ""),
    };
    let size = js_num_text(first);
    let size = if size.is_finite() && size > 0.0 { size as u64 } else { 0 };
    let b64: String = rest.chars().filter(|c| !c.is_whitespace()).collect();
    let buf = if b64.is_empty() {
        vec![]
    } else {
        base64::engine::general_purpose::STANDARD
            .decode(&b64)
            .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(b64.trim_end_matches('=')))
            .unwrap_or_default()
    };
    (size, buf)
}

fn posix_join(dir: &str, name: &str) -> String {
    if dir.ends_with('/') {
        format!("{dir}{name}")
    } else {
        format!("{dir}/{name}")
    }
}

pub fn valid_name(n: &str) -> bool {
    !n.is_empty() && n != "." && n != ".." && !n.contains('/') && !n.contains('\0')
}

fn valid_name_v(n: &Value) -> Option<&str> {
    n.as_str().filter(|x| valid_name(x))
}

/// The last three meaningful lines of an ssh error output.
pub fn clean_err(text: &str) -> String {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with("**") && !l.starts_with("Warning: Permanently added"))
        .collect();
    let tail = &lines[lines.len().saturating_sub(3)..];
    tail.join(" ").chars().take(400).collect()
}

/// Node-style error text for a file system error (`ENOENT: no such file or directory, stat '/x'`).
fn node_err(e: &std::io::Error, syscall: &str, p: &Path) -> String {
    use std::io::ErrorKind::*;
    let (code, msg) = match e.kind() {
        NotFound => ("ENOENT", "no such file or directory"),
        PermissionDenied => ("EACCES", "permission denied"),
        AlreadyExists => ("EEXIST", "file already exists"),
        _ => return format!("{e}, {syscall} '{}'", p.display()),
    };
    format!("{code}: {msg}, {syscall} '{}'", p.display())
}

fn path_basename(p: &str) -> String {
    Path::new(p).file_name().map(|b| b.to_string_lossy().into_owned()).unwrap_or_default()
}

fn path_dirname(p: &str) -> PathBuf {
    match Path::new(p).parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        Some(_) => PathBuf::from("."),
        None => PathBuf::from(p),
    }
}

/// `path.resolve(p)`: absolute against the working directory, lexically normalized.
fn resolve_path(p: &Path) -> PathBuf {
    let abs = if p.is_absolute() { p.to_path_buf() } else { std::env::current_dir().unwrap_or_default().join(p) };
    let mut out = PathBuf::new();
    for c in abs.components() {
        match c {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

fn local_size(p: &Path) -> Result<u64, String> {
    let st = std::fs::metadata(p).map_err(|e| node_err(&e, "stat", p))?;
    if !st.is_dir() {
        return Ok(st.len());
    }
    let mut total = 0;
    if let Ok(rd) = std::fs::read_dir(p) {
        for e in rd.flatten() {
            total += local_size(&e.path()).unwrap_or(0);
        }
    }
    Ok(total)
}

/// `fs.cpSync(src, dst, { recursive: true })`: copies files and folders (merging into existing folders,
/// overwriting files); symlinks are copied as links.
fn cp_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    let lst = std::fs::symlink_metadata(src).map_err(|e| node_err(&e, "lstat", src))?;
    if lst.file_type().is_symlink() {
        #[cfg(unix)]
        {
            let target = std::fs::read_link(src).map_err(|e| node_err(&e, "readlink", src))?;
            let _ = std::fs::remove_file(dst);
            return std::os::unix::fs::symlink(&target, dst).map_err(|e| node_err(&e, "symlink", dst));
        }
    }
    let st = std::fs::metadata(src).map_err(|e| node_err(&e, "stat", src))?;
    if st.is_dir() {
        if !dst.is_dir() {
            std::fs::create_dir_all(dst).map_err(|e| node_err(&e, "mkdir", dst))?;
        }
        for e in std::fs::read_dir(src).map_err(|e| node_err(&e, "opendir", src))? {
            let e = e.map_err(|e| e.to_string())?;
            cp_recursive(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst).map(|_| ()).map_err(|e| node_err(&e, "copyfile", src))
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

// ---------------------------------------------------------------------------------------------
// process runner (= RemoteFiles.run / DockerVolumeFiles._runInVol)

pub enum Input {
    /// No stdin (closed).
    Null,
    Bytes(Vec<u8>),
    /// Streamed; each chunk counts for progress and resets the inactivity timeout.
    Reader(Box<dyn AsyncRead + Unpin + Send>),
}

type Sink<'a> = Option<&'a mut (dyn AsyncWrite + Unpin + Send)>;

/// Runs a process. With a sink, stdout is streamed into it (counted by `on_bytes`), else collected and
/// returned as text. The timeout restarts on each streamed chunk (0 = none).
async fn exec(spec: &Spec, input: Input, sink: Sink<'_>, on_bytes: &(dyn Fn(u64) + Send + Sync), timeout_ms: u64) -> Result<String, String> {
    let mut cmd = spec.tokio_command();
    cmd.stdin(if matches!(input, Input::Null) { Stdio::null() } else { Stdio::piped() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            format!("{} not found", spec.file)
        } else {
            e.to_string()
        }
    })?;
    let start = Instant::now();
    let last = AtomicU64::new(0);
    let touch = || last.store(start.elapsed().as_millis() as u64, AtOrd::Relaxed);
    let touch = &touch;
    let stdin = child.stdin.take();
    let mut stdout = child.stdout.take().ok_or("no stdout")?;
    let mut stderr = child.stderr.take().ok_or("no stderr")?;

    let feed = async move {
        match input {
            Input::Null => {}
            Input::Bytes(b) => {
                if let Some(mut w) = stdin {
                    let _ = w.write_all(&b).await;
                    let _ = w.shutdown().await;
                }
            }
            Input::Reader(mut r) => {
                let mut w = stdin;
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = r.read(&mut buf).await.map_err(|e| e.to_string())?;
                    if n == 0 {
                        break;
                    }
                    touch();
                    on_bytes(n as u64);
                    let Some(p) = w.as_mut() else { break };
                    if p.write_all(&buf[..n]).await.is_err() {
                        w = None;
                        break;
                    }
                }
                if let Some(mut p) = w {
                    let _ = p.shutdown().await;
                }
            }
        }
        Ok::<(), String>(())
    };
    let drain_out = async move {
        let mut sink = sink;
        let mut buf = vec![0u8; 64 * 1024];
        let mut out = vec![];
        loop {
            let n = stdout.read(&mut buf).await.map_err(|e| e.to_string())?;
            if n == 0 {
                break;
            }
            match sink.as_mut() {
                Some(w) => {
                    touch();
                    on_bytes(n as u64);
                    w.write_all(&buf[..n]).await.map_err(|e| e.to_string())?;
                }
                None => out.extend_from_slice(&buf[..n]),
            }
        }
        Ok::<Vec<u8>, String>(out)
    };
    let drain_err = async move {
        let mut b = vec![];
        let _ = stderr.read_to_end(&mut b).await;
        Ok::<String, String>(String::from_utf8_lossy(&b).into_owned())
    };
    let io = async { tokio::try_join!(feed, drain_out, drain_err) };
    let watchdog = async {
        loop {
            let deadline = last.load(AtOrd::Relaxed) + timeout_ms;
            let now = start.elapsed().as_millis() as u64;
            if now >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(deadline - now)).await;
        }
    };
    let res = if timeout_ms > 0 {
        tokio::select! {
            r = io => Some(r),
            _ = watchdog => None,
        }
    } else {
        Some(io.await)
    };
    let (out, err) = match res {
        None => {
            let _ = child.kill().await;
            return Err("timed out".into());
        }
        Some(Err(e)) => {
            let _ = child.kill().await;
            return Err(e);
        }
        Some(Ok((_, out, err))) => (out, err),
    };
    let status = child.wait().await.map_err(|e| e.to_string())?;
    if status.code() == Some(0) {
        return Ok(String::from_utf8_lossy(&out).into_owned());
    }
    let c = clean_err(&err);
    if !c.is_empty() {
        return Err(c);
    }
    Err(format!("exit code {}", status.code().map(|c| c.to_string()).unwrap_or_else(|| "null".into())))
}

fn no_bytes(_: u64) {}

/// Streams a remote `tar -cf - <name>` into a local `tar -xf - -C <local_dir>`.
async fn fetch_dir(spec: &Spec, name: &str, local_dir: &str, tick: &(dyn Fn(u64) + Send + Sync)) -> Result<(), String> {
    let mut tar = Spec::new(local_tar(), vec!["-xf".into(), "-".into(), "-C".into(), local_dir.into()])
        .tokio_command()
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("{name}: {e}"))?;
    let mut tin = tar.stdin.take().ok_or("no stdin")?;
    let terr = tar.stderr.take();
    let err_task = tokio::spawn(async move {
        let mut b = vec![];
        if let Some(mut e) = terr {
            let _ = e.read_to_end(&mut b).await;
        }
        String::from_utf8_lossy(&b).into_owned()
    });
    if let Err(e) = exec(spec, Input::Null, Some(&mut tin), tick, 120_000).await {
        let _ = tar.kill().await;
        return Err(e);
    }
    let _ = tin.shutdown().await;
    drop(tin);
    let st = tar.wait().await.map_err(|e| e.to_string())?;
    let tar_err = err_task.await.unwrap_or_default();
    if !st.success() {
        let t = tar_err.trim();
        return Err(format!("{name}: {}", if t.is_empty() { "tar failed" } else { t }));
    }
    Ok(())
}

/// Streams a remote `cat` into `<local_dir>/<name>` (via a temporary name).
async fn fetch_file(spec: &Spec, name: &str, local_dir: &str, tick: &(dyn Fn(u64) + Send + Sync)) -> Result<(), String> {
    let target = Path::new(local_dir).join(name);
    let tmp = PathBuf::from(format!("{}.termclaw-part", target.to_string_lossy()));
    let res = async {
        let mut file = tokio::fs::File::create(&tmp).await.map_err(|e| node_err(&e, "open", &tmp))?;
        exec(spec, Input::Null, Some(&mut file), tick, 120_000).await?;
        file.flush().await.map_err(|e| e.to_string())?;
        drop(file);
        std::fs::rename(&tmp, &target).map_err(|e| node_err(&e, "rename", &tmp))
    }
    .await;
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("{name}: {e}"));
    }
    Ok(())
}

fn download_total(items: &[Value]) -> u64 {
    items
        .iter()
        .filter(|i| s(i, "type") == "file")
        .map(|i| util::js_number(get(i, "size")).filter(|f| f.is_finite() && *f > 0.0).unwrap_or(0.0) as u64)
        .sum()
}

/// Download tick: `onProgress(done, max(total, done))`.
fn download_ticker<'a>(total: u64, done: &'a AtomicU64, on_progress: Progress<'a>) -> impl Fn(u64) + Send + Sync + 'a {
    move |n| {
        let d = done.fetch_add(n, AtOrd::Relaxed) + n;
        if let Some(p) = on_progress {
            p(d, total.max(d));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// remote (ssh / wsl)

pub struct RemoteFiles {
    pub project: Value,
    pub host: Option<Value>,
    pub label: String,
}

impl RemoteFiles {
    pub fn new(project: Value, host: Option<Value>) -> RemoteFiles {
        let label = if s(&project, "type") == "wsl" {
            format!("WSL {}", s(&project, "wslDistro")).trim().to_string()
        } else {
            match &host {
                Some(h) => util::js_string(get(h, "name")),
                None => s(&project, "host").to_string(),
            }
        };
        RemoteFiles { project, host, label }
    }

    fn spec(&self, script: &str) -> Result<Spec, String> {
        build_remote_exec(&self.project, self.host.as_ref(), script)
    }

    /// Runs a POSIX script on the target.
    pub async fn run(&self, script: &str, input: Input, sink: Sink<'_>, on_bytes: &(dyn Fn(u64) + Send + Sync), timeout_ms: u64) -> Result<String, String> {
        let spec = self.spec(script)?;
        exec(&spec, input, sink, on_bytes, timeout_ms).await
    }

    async fn run_text(&self, script: &str) -> Result<String, String> {
        self.run(script, Input::Bytes(vec![]), None, &no_bytes, 30_000).await
    }

    fn base_dir(&self) -> String {
        let d = posix_dir(&project_dir(&self.project, self.host.as_ref()));
        if d.is_empty() {
            "~".into()
        } else {
            d
        }
    }

    pub async fn home(&self) -> Result<String, String> {
        Ok(self.run_text(&format!("cd {} 2>/dev/null || cd; pwd -P", self.base_dir())).await?.trim().to_string())
    }

    pub async fn list(&self, dir: &str) -> Result<Value, String> {
        let d = if dir.is_empty() { self.base_dir() } else { posix_dir(dir) };
        Ok(parse_list(&self.run_text(&list_script(&d)).await?))
    }

    pub async fn read(&self, file_path: &str, max_bytes: Option<u64>) -> Result<Value, String> {
        if file_path.is_empty() {
            return Err("File path is missing".into());
        }
        let mime = image_mime(file_path);
        let limit = max_bytes.filter(|m| *m > 0).unwrap_or(if mime.is_empty() { MAX_TEXT_BYTES } else { MAX_IMAGE_BYTES });
        let out = self.run(&read_script(file_path, limit), Input::Bytes(vec![]), None, &no_bytes, 30_000).await?;
        let (size, buf) = parse_read_output(&out);
        Ok(build_read_result(file_path, &buf, size, limit))
    }

    /// Current directory of a terminal session: reported cwd, tmux pane path, else the shell found by its marker.
    pub async fn session_cwd(&self, session: &Value) -> Result<String, String> {
        if util::truthy(get(session, "cwd")) {
            return Ok(util::js_string(get(session, "cwd"))); // reported by the shell itself (OSC 7)
        }
        let tmux = s(session, "tmuxName");
        if !tmux.is_empty() {
            // "=name:" = active pane of exactly that session ("=name" alone does not resolve to a pane)
            let script = format!("tmux display-message -p -t {} '#{{pane_current_path}}' 2>/dev/null", shq(&format!("={tmux}:")));
            let r = self.run_text(&script).await.unwrap_or_default();
            if !r.trim().is_empty() {
                return Ok(r.trim().to_string());
            }
        }
        let id = match get(session, "id") {
            Value::Null => "undefined".to_string(),
            v => util::js_string(v),
        };
        let r = self.run_text(&cwd_script(&id)).await.unwrap_or_default();
        if !r.trim().is_empty() {
            return Ok(r.trim().to_string());
        }
        self.home().await
    }

    pub async fn exists(&self, dir: &str, names: &[Value]) -> Result<Value, String> {
        let checks: Vec<String> = names
            .iter()
            .filter_map(valid_name_v)
            .map(|n| format!("[ -e {} ] && printf '%s\\0' {}", shq(&posix_join(dir, n)), shq(n)))
            .collect();
        if checks.is_empty() {
            return Ok(json!([]));
        }
        let out = self.run_text(&format!("{}; true", checks.join("; "))).await?;
        Ok(json!(out.split('\0').filter(|x| !x.is_empty()).collect::<Vec<_>>()))
    }

    pub async fn mkdir(&self, dir: &str, name: &Value) -> Result<(), String> {
        let name = valid_name_v(name).ok_or("Invalid folder name")?;
        self.run_text(&format!("mkdir -- {}", shq(&posix_join(dir, name)))).await?;
        Ok(())
    }

    pub async fn write(&self, file_path: &str, content: &str) -> Result<Value, String> {
        let buf = content.as_bytes().to_vec();
        let len = buf.len();
        let tmp = shq(&format!("{file_path}.termclaw-edit"));
        let fp = shq(file_path);
        let script = format!("cat > {tmp} && ( [ -e {fp} ] && cat {tmp} > {fp} && rm -f {tmp} || mv -f {tmp} {fp} ) || {{ rm -f {tmp}; exit 1; }}");
        let reader: Box<dyn AsyncRead + Unpin + Send> = Box::new(std::io::Cursor::new(buf));
        self.run(&script, Input::Reader(reader), None, &no_bytes, 60_000).await?;
        Ok(json!({"path": file_path, "size": len}))
    }

    /// Uploads local files/folders into dir.
    pub async fn upload(&self, local_paths: &[String], dir: &str, on_progress: Progress<'_>) -> Result<Value, String> {
        let mut total = 0;
        for p in local_paths {
            total += local_size(Path::new(p))?;
        }
        let done = AtomicU64::new(0);
        // tar adds headers, so done is capped at total
        let tick = |n: u64| {
            let d = done.fetch_add(n, AtOrd::Relaxed) + n;
            if let Some(p) = on_progress {
                p(d.min(total), total);
            }
        };
        for lp in local_paths {
            let name = path_basename(lp);
            if !valid_name(&name) {
                return Err(format!("Invalid file name {name}"));
            }
            let dest = posix_join(dir, &name);
            let is_dir = std::fs::metadata(lp).map_err(|e| node_err(&e, "stat", Path::new(lp)))?.is_dir();
            if is_dir {
                let parent = path_dirname(lp);
                let mut tar = Spec::new(local_tar(), vec!["-cf".into(), "-".into(), "-C".into(), parent.to_string_lossy().into_owned(), name.clone()])
                    .tokio_command()
                    .stdin(Stdio::null())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("{name}: {e}"))?;
                let tout = tar.stdout.take().ok_or("no stdout")?;
                let terr = tar.stderr.take();
                let err_task = tokio::spawn(async move {
                    let mut b = vec![];
                    if let Some(mut e) = terr {
                        let _ = e.read_to_end(&mut b).await;
                    }
                    String::from_utf8_lossy(&b).into_owned()
                });
                let script = format!("mkdir -p {} && tar -xf - --no-same-owner -C {}", shq(dir), shq(dir));
                let r = self.run(&script, Input::Reader(Box::new(tout)), None, &tick, 120_000).await;
                if let Err(e) = r {
                    let _ = tar.kill().await;
                    let te = tokio::time::timeout(Duration::from_secs(2), err_task).await.ok().and_then(|r| r.ok()).unwrap_or_default();
                    let te = te.trim();
                    return Err(format!("{name}: {}", if te.is_empty() { e.as_str() } else { te }));
                }
                let _ = tar.wait().await;
            } else {
                // Write to a temporary name first so an aborted transfer leaves no half file behind.
                let tmp = shq(&format!("{dest}.termclaw-part"));
                let file = tokio::fs::File::open(lp).await.map_err(|e| format!("{name}: {}", node_err(&e, "open", Path::new(lp))))?;
                let script = format!("cat > {tmp} && mv -f {tmp} {} || {{ rm -f {tmp}; exit 1; }}", shq(&dest));
                self.run(&script, Input::Reader(Box::new(file)), None, &tick, 120_000).await.map_err(|e| format!("{name}: {e}"))?;
            }
        }
        Ok(json!({"count": local_paths.len(), "bytes": total, "dir": dir}))
    }

    /// Downloads remote entries [{path, type, size}] into a local folder.
    pub async fn download(&self, items: &[Value], local_dir: &str, on_progress: Progress<'_>) -> Result<Value, String> {
        let total = download_total(items);
        let done = AtomicU64::new(0);
        let tick = download_ticker(total, &done, on_progress);
        let mut saved = vec![];
        for it in items {
            let p = s(it, "path");
            let name = p.rsplit('/').next().unwrap_or("").to_string();
            if !valid_name(&name) {
                return Err(format!("Invalid file name {name}"));
            }
            if s(it, "type") == "dir" {
                let parent = match p.rfind('/') {
                    Some(i) if i > 0 => &p[..i],
                    _ => "/",
                };
                let spec = self.spec(&format!("cd {} && tar -cf - {}", shq(parent), shq(&name)))?;
                fetch_dir(&spec, &name, local_dir, &tick).await?;
            } else {
                let spec = self.spec(&format!("cat {}", shq(p)))?;
                fetch_file(&spec, &name, local_dir, &tick).await?;
            }
            saved.push(Path::new(local_dir).join(&name).to_string_lossy().into_owned());
        }
        Ok(json!({"saved": saved, "bytes": done.load(AtOrd::Relaxed)}))
    }
}

// ---------------------------------------------------------------------------------------------
// local

/// Same interface for a project on this computer.
pub struct LocalFiles {
    pub project: Value,
    pub host: Option<Value>,
    pub label: String,
}

fn mtime_ms(st: &std::fs::Metadata) -> f64 {
    st.modified().ok().and_then(|t| t.duration_since(UNIX_EPOCH).ok()).map(|d| d.as_secs_f64() * 1000.0).unwrap_or(0.0)
}

impl LocalFiles {
    pub fn new(project: Value, host: Option<Value>) -> LocalFiles {
        LocalFiles { project, host, label: "this computer".into() }
    }

    fn resolve(p: &str) -> PathBuf {
        resolve_path(&connect::expand_home(p))
    }

    pub fn home(&self) -> String {
        let d = project_dir(&self.project, self.host.as_ref());
        let d = if d.is_empty() { connect::home().to_string_lossy().into_owned() } else { d };
        Self::resolve(&d).to_string_lossy().into_owned()
    }

    pub fn list(&self, dir: &str) -> Result<Value, String> {
        let d = if dir.is_empty() { PathBuf::from(self.home()) } else { Self::resolve(dir) };
        let mut entries = vec![];
        for e in std::fs::read_dir(&d).map_err(|e| node_err(&e, "scandir", &d))? {
            let Ok(e) = e else { continue };
            let Ok(st) = std::fs::metadata(e.path()) else { continue };
            entries.push(json!({
                "name": e.file_name().to_string_lossy(),
                "type": if st.is_dir() { "dir" } else { "file" },
                "size": if st.is_dir() { 0 } else { st.len() },
                "mtime": util::num(mtime_ms(&st)),
            }));
        }
        sort_entries(&mut entries);
        Ok(json!({"path": d.to_string_lossy(), "entries": entries}))
    }

    pub fn read(&self, file_path: &str, max_bytes: Option<u64>) -> Result<Value, String> {
        if file_path.is_empty() {
            return Err("File path is missing".into());
        }
        let p = Self::resolve(file_path);
        let st = std::fs::metadata(&p).map_err(|e| node_err(&e, "stat", &p))?;
        if !st.is_file() {
            return Err("Not a regular file".into());
        }
        let ps = p.to_string_lossy().into_owned();
        let mime = image_mime(&ps);
        let limit = max_bytes.filter(|m| *m > 0).unwrap_or(if mime.is_empty() { MAX_TEXT_BYTES } else { MAX_IMAGE_BYTES });
        let to_read = st.len().min(limit);
        let mut buf = Vec::with_capacity(to_read as usize);
        if to_read > 0 {
            use std::io::Read;
            let f = std::fs::File::open(&p).map_err(|e| node_err(&e, "open", &p))?;
            f.take(to_read).read_to_end(&mut buf).map_err(|e| node_err(&e, "read", &p))?;
        }
        Ok(build_read_result(&ps, &buf, st.len(), limit))
    }

    pub fn exists(&self, dir: &str, names: &[Value]) -> Value {
        json!(names.iter().filter_map(valid_name_v).filter(|n| Path::new(dir).join(n).exists()).collect::<Vec<_>>())
    }

    pub fn mkdir(&self, dir: &str, name: &Value) -> Result<(), String> {
        let name = valid_name_v(name).filter(|n| !n.contains('\\')).ok_or("Invalid folder name")?;
        let p = Path::new(dir).join(name);
        std::fs::create_dir(&p).map_err(|e| node_err(&e, "mkdir", &p))
    }

    pub fn write(&self, file_path: &str, content: &str) -> Result<Value, String> {
        let p = Self::resolve(file_path);
        std::fs::write(&p, content).map_err(|e| node_err(&e, "open", &p))?;
        Ok(json!({"path": p.to_string_lossy(), "size": content.len()}))
    }

    pub fn upload(&self, local_paths: &[String], dir: &Value) -> Result<Value, String> {
        let d = util::js_string(dir);
        for lp in local_paths {
            cp_recursive(Path::new(lp), &Path::new(&d).join(path_basename(lp)))?;
        }
        Ok(json!({"count": local_paths.len(), "dir": dir}))
    }

    pub fn download(&self, items: &[Value], local_dir: &str) -> Result<Value, String> {
        let mut saved = vec![];
        for it in items {
            let p = s(it, "path");
            let to = Path::new(local_dir).join(path_basename(p));
            cp_recursive(Path::new(p), &to)?;
            saved.push(to.to_string_lossy().into_owned());
        }
        Ok(json!({"saved": saved}))
    }
}

// ---------------------------------------------------------------------------------------------
// docker volumes

pub fn valid_volume_name(name: &str) -> bool {
    let mut c = name.chars();
    matches!(c.next(), Some(f) if f.is_ascii_alphanumeric()) && c.all(|x| x.is_ascii_alphanumeric() || "_.-".contains(x))
}

/// `path.posix.normalize`.
fn posix_normalize(p: &str) -> String {
    if p.is_empty() {
        return ".".into();
    }
    let abs = p.starts_with('/');
    let trailing = p.ends_with('/');
    let mut out: Vec<&str> = vec![];
    for seg in p.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                if out.last().is_some_and(|l| *l != "..") {
                    out.pop();
                } else if !abs {
                    out.push("..");
                }
            }
            x => out.push(x),
        }
    }
    let mut r = out.join("/");
    if r.is_empty() && !abs {
        r = ".".into();
    }
    if !r.is_empty() && trailing {
        r.push('/');
    }
    if abs {
        format!("/{r}")
    } else {
        r
    }
}

/// Maps a virtual path inside a Docker volume ("/", "/sub/file") to "/vol" or "/vol/sub/file", preventing escape.
pub fn volume_inner_path(rel: &str) -> String {
    let norm = posix_normalize(&format!("/{}", rel.replace('\\', "/")));
    let clean = norm.trim_start_matches('/');
    if clean.is_empty() {
        "/vol".into()
    } else {
        format!("/vol/{clean}")
    }
}

pub fn volume_virt_path(abs: &str) -> String {
    let s = abs.trim_end_matches('/');
    if s.is_empty() || s == "/vol" {
        return "/".into();
    }
    match s.strip_prefix("/vol/") {
        Some(_) => s[4..].to_string(),
        None => "/".into(),
    }
}

/// `path.posix.basename` / `dirname`.
fn posix_basename(p: &str) -> String {
    p.trim_end_matches('/').rsplit('/').next().unwrap_or("").to_string()
}
fn posix_dirname(p: &str) -> String {
    let t = p.trim_end_matches('/');
    match t.rfind('/') {
        Some(0) => "/".into(),
        Some(i) => t[..i].to_string(),
        None => if p.starts_with('/') { "/".into() } else { ".".into() },
    }
}

/// Read-only browser for a Docker volume on the project's machine (local macOS/Linux, SSH, or WSL).
/// Mounts the volume read-only (-v <vol>:/vol:ro) inside a tiny POSIX shell image (busybox or alpine).
pub struct DockerVolumeFiles {
    pub project: Value,
    pub host: Option<Value>,
    pub volume_name: String,
    pub read_only: bool,
    pub label: String,
}

const READ_ONLY: &str = "Docker volumes are read-only";

impl DockerVolumeFiles {
    pub fn new(project: Value, host: Option<Value>, volume_name: &str) -> Result<DockerVolumeFiles, String> {
        if !valid_volume_name(volume_name) {
            return Err("Invalid Docker volume name".into());
        }
        Ok(DockerVolumeFiles { project, host, volume_name: volume_name.into(), read_only: true, label: format!("volume {volume_name}") })
    }

    fn spec(&self, inner_script: &str) -> Result<Spec, String> {
        let cmd = s(get(&self.project, "docker"), "command");
        let cmd = if cmd.is_empty() { "docker" } else { cmd };
        let mut cli: Vec<&str> = cmd.split_whitespace().collect();
        if cli.is_empty() {
            cli.push("");
        }
        let cli_str = cli.iter().map(|x| shq(x)).collect::<Vec<_>>().join(" ");
        let wrap = format!(
            "img=\"\"\nfor c in busybox alpine; do\n  if {cli_str} image inspect \"$c\" >/dev/null 2>&1; then img=\"$c\"; break; fi\ndone\n[ -n \"$img\" ] || img=alpine\nexec {cli_str} run --rm -i --entrypoint sh -v {} \"$img\" -c {}",
            shq(&format!("{}:/vol:ro", self.volume_name)),
            shq(inner_script)
        );
        let t = s(&self.project, "type");
        if t == "ssh" || t == "wsl" {
            build_remote_exec(&self.project, self.host.as_ref(), &wrap)
        } else if IS_WIN {
            Err("Browsing local Windows Docker volumes is not supported directly; use a WSL or Linux SSH project.".into())
        } else {
            let env = if cfg!(target_os = "macos") {
                Some(vec![("PATH".to_string(), format!("{}:/usr/local/bin:/opt/homebrew/bin", std::env::var("PATH").unwrap_or_default()))])
            } else {
                None
            };
            Ok(Spec::new("/bin/sh", vec!["-c".into(), wrap]).with_env(env))
        }
    }

    async fn run_in_vol(&self, inner: &str, timeout_ms: u64) -> Result<String, String> {
        exec(&self.spec(inner)?, Input::Null, None, &no_bytes, timeout_ms).await
    }

    pub fn home(&self) -> String {
        "/".into()
    }

    pub async fn list(&self, dir: &str) -> Result<Value, String> {
        let inner = volume_inner_path(dir);
        let parsed = parse_list(&self.run_in_vol(&list_script(&shq(&inner)), 60_000).await?);
        Ok(json!({"path": volume_virt_path(s(&parsed, "path")), "entries": parsed["entries"]}))
    }

    pub async fn read(&self, file_path: &str, max_bytes: Option<u64>) -> Result<Value, String> {
        if file_path.is_empty() {
            return Err("File path is missing".into());
        }
        let inner = volume_inner_path(file_path);
        let virt = volume_virt_path(&inner);
        let mime = image_mime(&virt);
        let limit = max_bytes.filter(|m| *m > 0).unwrap_or(if mime.is_empty() { MAX_TEXT_BYTES } else { MAX_IMAGE_BYTES });
        let out = self.run_in_vol(&read_script(&inner, limit), 60_000).await?;
        let (size, buf) = parse_read_output(&out);
        Ok(build_read_result(&virt, &buf, size, limit))
    }

    pub async fn download(&self, items: &[Value], local_dir: &str, on_progress: Progress<'_>) -> Result<Value, String> {
        let total = download_total(items);
        let done = AtomicU64::new(0);
        let tick = download_ticker(total, &done, on_progress);
        let mut saved = vec![];
        for it in items {
            let inner = volume_inner_path(s(it, "path"));
            let name = posix_basename(&inner);
            if !valid_name(&name) || inner == "/vol" {
                return Err(format!("Invalid file name {name}"));
            }
            if s(it, "type") == "dir" {
                let spec = self.spec(&format!("cd {} && tar -cf - {}", shq(&posix_dirname(&inner)), shq(&name)))?;
                fetch_dir(&spec, &name, local_dir, &tick).await?;
            } else {
                let spec = self.spec(&format!("cat {}", shq(&inner)))?;
                fetch_file(&spec, &name, local_dir, &tick).await?;
            }
            saved.push(Path::new(local_dir).join(&name).to_string_lossy().into_owned());
        }
        Ok(json!({"saved": saved, "bytes": done.load(AtOrd::Relaxed)}))
    }
}

// ---------------------------------------------------------------------------------------------
// common interface

pub enum Files {
    Local(LocalFiles),
    Remote(RemoteFiles),
    Volume(DockerVolumeFiles),
}

pub fn files_for(project: &Value, host: Option<&Value>) -> Result<Files, String> {
    if windows_target(project) {
        return Err(windows_only_terminal("The file browser"));
    }
    let t = s(project, "type");
    Ok(if t == "ssh" || t == "wsl" {
        Files::Remote(RemoteFiles::new(project.clone(), host.cloned()))
    } else {
        Files::Local(LocalFiles::new(project.clone(), host.cloned()))
    })
}

pub fn docker_volume_files_for(project: &Value, host: Option<&Value>, volume_name: &str) -> Result<Files, String> {
    if windows_target(project) {
        return Err(windows_only_terminal("The Docker volume browser"));
    }
    Ok(Files::Volume(DockerVolumeFiles::new(project.clone(), host.cloned(), volume_name)?))
}

/// A text argument that must be a non-empty string.
fn path_arg(v: &Value) -> Result<String, String> {
    match v {
        Value::String(x) if !x.is_empty() => Ok(x.clone()),
        _ => Err("File path is missing".into()),
    }
}

impl Files {
    pub fn label(&self) -> &str {
        match self {
            Files::Local(f) => &f.label,
            Files::Remote(f) => &f.label,
            Files::Volume(f) => &f.label,
        }
    }

    pub fn is_local(&self) -> bool {
        matches!(self, Files::Local(_))
    }

    pub fn read_only(&self) -> bool {
        matches!(self, Files::Volume(_))
    }

    pub async fn home(&self) -> Result<String, String> {
        match self {
            Files::Local(f) => Ok(f.home()),
            Files::Remote(f) => f.home().await,
            Files::Volume(f) => Ok(f.home()),
        }
    }

    pub async fn list(self, dir: &str) -> Result<Value, String> {
        match self {
            Files::Local(f) => {
                let dir = dir.to_string();
                blocking(move || f.list(&dir)).await
            }
            Files::Remote(f) => f.list(dir).await,
            Files::Volume(f) => f.list(dir).await,
        }
    }

    pub async fn read(self, file_path: &Value, max_bytes: Option<u64>) -> Result<Value, String> {
        let p = path_arg(file_path)?;
        match self {
            Files::Local(f) => blocking(move || f.read(&p, max_bytes)).await,
            Files::Remote(f) => f.read(&p, max_bytes).await,
            Files::Volume(f) => f.read(&p, max_bytes).await,
        }
    }

    pub async fn write(self, file_path: &Value, content: &Value) -> Result<Value, String> {
        if let Files::Volume(_) = self {
            return Err(READ_ONLY.into());
        }
        let p = path_arg(file_path)?;
        let Value::String(content) = content else { return Err("File content must be text".into()) };
        match self {
            Files::Local(f) => {
                let content = content.clone();
                blocking(move || f.write(&p, &content)).await
            }
            Files::Remote(f) => f.write(&p, content).await,
            Files::Volume(_) => Err(READ_ONLY.into()),
        }
    }

    pub async fn session_cwd(&self, session: &Value) -> Result<String, String> {
        match self {
            Files::Remote(f) => f.session_cwd(session).await,
            other => other.home().await,
        }
    }

    pub async fn exists(&self, dir: &str, names: &[Value]) -> Result<Value, String> {
        match self {
            Files::Local(f) => Ok(f.exists(dir, names)),
            Files::Remote(f) => f.exists(dir, names).await,
            Files::Volume(_) => Ok(json!([])),
        }
    }

    pub async fn mkdir(&self, dir: &str, name: &Value) -> Result<(), String> {
        match self {
            Files::Local(f) => f.mkdir(dir, name),
            Files::Remote(f) => f.mkdir(dir, name).await,
            Files::Volume(_) => Err(READ_ONLY.into()),
        }
    }

    pub async fn upload(self, local_paths: Vec<String>, dir: Value, on_progress: Progress<'_>) -> Result<Value, String> {
        match self {
            Files::Local(f) => blocking(move || f.upload(&local_paths, &dir)).await,
            Files::Remote(f) => f.upload(&local_paths, &util::js_string(&dir), on_progress).await,
            Files::Volume(_) => Err(READ_ONLY.into()),
        }
    }

    pub async fn download(self, items: Vec<Value>, local_dir: String, on_progress: Progress<'_>) -> Result<Value, String> {
        match self {
            Files::Local(f) => blocking(move || f.download(&items, &local_dir)).await,
            Files::Remote(f) => f.download(&items, &local_dir, on_progress).await,
            Files::Volume(f) => f.download(&items, &local_dir, on_progress).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn directory_listing_output_is_parsed() {
        let out = "/home/bob/proj\n\0f\t12\t1700000000.5\tz file.txt\0d\t4096\t1700000001\tsrc\0f\t3\t1700000002\ta\tb\0d\t0\t0\t.\0";
        let r = parse_list(out);
        assert_eq!(r["path"], "/home/bob/proj");
        let names: Vec<(String, String)> =
            r["entries"].as_array().unwrap().iter().map(|e| (s(e, "type").to_string(), s(e, "name").to_string())).collect();
        assert_eq!(
            names,
            vec![("dir".into(), "src".into()), ("file".into(), "a\tb".into()), ("file".into(), "z file.txt".into())]
        );
        assert_eq!(r["entries"][2]["mtime"].as_f64(), Some(1700000000500.0));
        assert_eq!(r["entries"][2]["size"].as_f64(), Some(12.0));
    }

    #[test]
    fn scripts_quote_paths_and_session_ids() {
        assert!(list_script("'/tmp/a b'").starts_with("cd '/tmp/a b' || exit 3; pwd -P"));
        assert!(cwd_script("abc-1").contains("'^TERMCLAW_SID=abc-1$'"));
        let script = read_script("/tmp/a b/c'd.yml", 1024);
        assert!(script.starts_with(r"f='/tmp/a b/c'\''d.yml';"), "{script}");
        assert!(script.ends_with(r#"head -c 1024 "$f" | base64"#));
        assert!(list_script("x").contains(r"printf '%Y\t%s\t%T@\t%f\0'"));
    }

    #[test]
    fn read_output_and_errors() {
        let (size, buf) = parse_read_output("5\naGVs\nbG8=\n");
        assert_eq!((size, buf.as_slice()), (5, b"hello".as_slice()));
        assert_eq!(clean_err("Warning: Permanently added 'x'\n** note\n a \n\nb\nc\nd\n"), "b c d");
        assert_eq!(image_mime("/x/Pic.PNG"), "image/png");
        assert_eq!(image_mime("/x/.png"), "");
    }

    #[test]
    fn sort_is_case_insensitive_with_folders_first() {
        let mut v = vec![json!({"name": "b", "type": "file"}), json!({"name": "A", "type": "file"}), json!({"name": "z", "type": "dir"})];
        sort_entries(&mut v);
        let names: Vec<&str> = v.iter().map(|e| s(e, "name")).collect();
        assert_eq!(names, vec!["z", "A", "b"]);
    }

    #[test]
    fn docker_volume_validation_and_paths() {
        assert!(valid_volume_name("pg_data-1.0"));
        assert!(!valid_volume_name("bad/name"));
        assert!(!valid_volume_name("bad:name"));
        assert!(!valid_volume_name("-leading"));
        assert_eq!(volume_inner_path(""), "/vol");
        assert_eq!(volume_inner_path("/"), "/vol");
        assert_eq!(volume_inner_path("/sub/file.yml"), "/vol/sub/file.yml");
        assert_eq!(volume_inner_path("/../../etc/passwd"), "/vol/etc/passwd");
        assert_eq!(volume_inner_path("a\\..\\..\\b"), "/vol/b");
        assert_eq!(volume_virt_path("/vol"), "/");
        assert_eq!(volume_virt_path("/vol/sub/file.yml"), "/sub/file.yml");
        assert_eq!(volume_virt_path("/etc"), "/");
        assert_eq!(posix_basename("/vol/sub/"), "sub");
        assert_eq!(posix_dirname("/vol/sub/"), "/vol");
        assert_eq!(posix_dirname("/vol"), "/");
    }

    #[tokio::test]
    async fn docker_volume_is_read_only() {
        let vf = docker_volume_files_for(&json!({"type": "local"}), None, "app_data").unwrap();
        assert!(vf.read_only());
        assert!(matches!(&vf, Files::Volume(v) if v.read_only));
        assert!(vf.mkdir("/", &json!("dir")).await.unwrap_err().contains("read-only"));
        assert_eq!(vf.exists("/", &[json!("a")]).await.unwrap(), json!([]));
        let vf = docker_volume_files_for(&json!({"type": "local"}), None, "app_data").unwrap();
        assert!(vf.write(&json!("/a.txt"), &json!("hi")).await.unwrap_err().contains("read-only"));
        let vf = docker_volume_files_for(&json!({"type": "local"}), None, "app_data").unwrap();
        assert!(vf.upload(vec!["/tmp/x".into()], json!("/"), None).await.unwrap_err().contains("read-only"));
        assert_eq!(docker_volume_files_for(&json!({"type": "local"}), None, "bad/x").err().unwrap(), "Invalid Docker volume name");
    }

    #[test]
    fn windows_targets_are_rejected() {
        let p = json!({"type": "ssh", "remoteOs": "windows", "host": "w"});
        assert!(files_for(&p, None).err().unwrap().starts_with("The file browser is not available for Windows machines"));
        assert!(docker_volume_files_for(&p, None, "v").err().unwrap().starts_with("The Docker volume browser is not available"));
    }

    #[test]
    fn remote_labels() {
        let f = RemoteFiles::new(json!({"type": "wsl", "wslDistro": "Ubuntu"}), None);
        assert_eq!(f.label, "WSL Ubuntu");
        let f = RemoteFiles::new(json!({"type": "ssh", "host": "dev1"}), None);
        assert_eq!(f.label, "dev1");
        let f = RemoteFiles::new(json!({"type": "ssh"}), Some(json!({"name": "Box"})));
        assert_eq!(f.label, "Box");
    }

    /// The process runner with a plain local shell: collected output, streamed stdin/stdout, errors, timeout.
    #[cfg(unix)]
    #[tokio::test]
    async fn exec_runner_streams_and_reports_errors() {
        let sh = |script: &str| Spec::new("/bin/sh", vec!["-c".into(), script.into()]);
        assert_eq!(exec(&sh("echo hi"), Input::Null, None, &no_bytes, 5000).await.unwrap(), "hi\n");
        let counted = AtomicU64::new(0);
        let count = |n: u64| {
            counted.fetch_add(n, AtOrd::Relaxed);
        };
        let r: Box<dyn AsyncRead + Unpin + Send> = Box::new(std::io::Cursor::new(b"abc".to_vec()));
        assert_eq!(exec(&sh("cat"), Input::Reader(r), None, &count, 5000).await.unwrap(), "abc");
        assert_eq!(counted.load(AtOrd::Relaxed), 3);
        let mut sink: Vec<u8> = vec![];
        exec(&sh("printf xyz"), Input::Null, Some(&mut sink), &no_bytes, 5000).await.unwrap();
        assert_eq!(sink, b"xyz");
        assert_eq!(exec(&sh("echo boom >&2; exit 2"), Input::Null, None, &no_bytes, 5000).await.unwrap_err(), "boom");
        assert_eq!(exec(&sh("exit 4"), Input::Null, None, &no_bytes, 5000).await.unwrap_err(), "exit code 4");
        assert_eq!(exec(&sh("sleep 5"), Input::Null, None, &no_bytes, 200).await.unwrap_err(), "timed out");
        assert_eq!(exec(&Spec::new("/nonexistent-termclaw", vec![]), Input::Null, None, &no_bytes, 0).await.unwrap_err(), "/nonexistent-termclaw not found");
    }

    /// fetch_dir / fetch_file against a local "remote" (sh -c), like a download over ssh.
    #[cfg(unix)]
    #[tokio::test]
    async fn fetch_file_and_dir_through_tar() {
        let root = tempfile::tempdir().unwrap();
        let src = root.path().join("src");
        std::fs::create_dir_all(src.join("folder")).unwrap();
        std::fs::write(src.join("folder").join("b.txt"), "B").unwrap();
        std::fs::write(src.join("a.txt"), "A").unwrap();
        let dl = root.path().join("dl");
        std::fs::create_dir(&dl).unwrap();
        let dls = dl.to_string_lossy().into_owned();
        let sh = |script: String| Spec::new("/bin/sh", vec!["-c".into(), script]);
        let srcs = src.to_string_lossy().into_owned();
        fetch_dir(&sh(format!("cd {} && tar -cf - folder", shq(&srcs))), "folder", &dls, &no_bytes).await.unwrap();
        fetch_file(&sh(format!("cat {}", shq(&format!("{srcs}/a.txt")))), "a.txt", &dls, &no_bytes).await.unwrap();
        assert_eq!(std::fs::read_to_string(dl.join("folder").join("b.txt")).unwrap(), "B");
        assert_eq!(std::fs::read_to_string(dl.join("a.txt")).unwrap(), "A");
        let e = fetch_file(&sh("echo nope >&2; exit 1".into()), "x.txt", &dls, &no_bytes).await.unwrap_err();
        assert_eq!(e, "x.txt: nope");
        assert!(!dl.join("x.txt.termclaw-part").exists());
    }
}

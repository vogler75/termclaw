//! Port of hosts.js: developer host directory, reachability checks, session counts and free-host selection.
use futures::future::join_all;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termclaw_core::{
    connect::{build_remote_exec, posix_dir, Spec},
    core::Core,
    sessions,
    util::{self, get, s, truthy},
};
use tokio::io::AsyncReadExt;
use tokio::task::AbortHandle;

pub const CHECK_INTERVAL: Duration = Duration::from_secs(30);
pub const FIRST_CHECK: Duration = Duration::from_millis(1500);

/// `{reachable, ms, error, checkedAt, remoteTmux, sshOk, sshError}` per host id.
#[derive(Default)]
pub struct HostMonitor {
    state: Mutex<HashMap<String, Map<String, Value>>>,
    timer: Mutex<Option<AbortHandle>>,
}

fn mon(core: &Core) -> Arc<HostMonitor> {
    core.ext(HostMonitor::default)
}

// ---------------------------------------------------------------------------------------------
// tcpCheck / runCapture

#[derive(Clone, Debug, PartialEq)]
pub struct TcpResult {
    pub ok: bool,
    pub ms: i64,
    /// Node-style error code (`ECONNREFUSED`, `ENOTFOUND`, ...) or `timeout`.
    pub error: Option<String>,
}

/// Node's `e.code` for a socket error.
fn node_code(e: &std::io::Error) -> String {
    use std::io::ErrorKind as K;
    let code = match e.kind() {
        K::ConnectionRefused => "ECONNREFUSED",
        K::ConnectionReset => "ECONNRESET",
        K::ConnectionAborted => "ECONNABORTED",
        K::TimedOut => "ETIMEDOUT",
        K::HostUnreachable => "EHOSTUNREACH",
        K::NetworkUnreachable => "ENETUNREACH",
        K::NetworkDown => "ENETDOWN",
        K::AddrNotAvailable => "EADDRNOTAVAIL",
        K::PermissionDenied => "EACCES",
        _ => return e.to_string(),
    };
    code.into()
}

/// `Number(port) || 22`.
fn port_or_22(port: &Value) -> f64 {
    util::js_number(port).filter(|n| *n != 0.0 && !n.is_nan()).unwrap_or(22.0)
}

async fn connect_any(hostname: &str, port: u16) -> Result<(), String> {
    let host = if hostname.is_empty() { "localhost" } else { hostname };
    let addrs: Vec<_> = match tokio::net::lookup_host((host, port)).await {
        Ok(a) => a.collect(),
        Err(e) => {
            let m = e.to_string().to_lowercase();
            return Err(if m.contains("temporary failure") || m.contains("try again") { "EAI_AGAIN" } else { "ENOTFOUND" }.into());
        }
    };
    let mut last = "ENOTFOUND".to_string();
    for a in addrs {
        match tokio::net::TcpStream::connect(a).await {
            Ok(_) => return Ok(()),
            Err(e) => last = node_code(&e),
        }
    }
    Err(last)
}

/// TCP connect check (`tcpCheck`): `{ok, ms, error}`.
pub async fn tcp_check(hostname: &str, port: &Value, timeout_ms: u64) -> TcpResult {
    let start = Instant::now();
    let p = port_or_22(port);
    let res = if p.fract() != 0.0 || !(0.0..=65535.0).contains(&p) {
        Err("ERR_SOCKET_BAD_PORT".to_string())
    } else {
        match tokio::time::timeout(Duration::from_millis(timeout_ms), connect_any(hostname, p as u16)).await {
            Ok(r) => r,
            Err(_) => Err("timeout".into()),
        }
    };
    TcpResult { ok: res.is_ok(), ms: start.elapsed().as_millis() as i64, error: res.err() }
}

/// `{code, out}` of a captured process; `code` is None when it was killed (timeout).
#[derive(Clone, Debug, PartialEq)]
pub struct Capture {
    pub code: Option<i32>,
    /// stdout and stderr together, in arrival order.
    pub out: String,
}

fn spawn_error(file: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("spawn {file} ENOENT")
    } else {
        e.to_string()
    }
}

/// `runCapture(file, args, timeout, env)`: runs a process, capturing stdout + stderr.
pub async fn run_capture(spec: &Spec, timeout_ms: u64) -> Capture {
    let mut c = spec.tokio_command();
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(ch) => ch,
        Err(e) => return Capture { code: Some(-1), out: spawn_error(&spec.file, &e) },
    };
    let buf = Arc::new(Mutex::new(Vec::<u8>::new()));
    let mut readers = vec![];
    fn reader<R: tokio::io::AsyncRead + Unpin + Send + 'static>(mut r: R, buf: Arc<Mutex<Vec<u8>>>) -> tokio::task::JoinHandle<()> {
        tokio::spawn(async move {
            let mut chunk = [0u8; 8192];
            while let Ok(n) = r.read(&mut chunk).await {
                if n == 0 {
                    break;
                }
                buf.lock().unwrap().extend_from_slice(&chunk[..n]);
            }
        })
    }
    if let Some(o) = child.stdout.take() {
        readers.push(reader(o, buf.clone()));
    }
    if let Some(e) = child.stderr.take() {
        readers.push(reader(e, buf.clone()));
    }
    let code = match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await {
        Ok(Ok(st)) => st.code(),
        Ok(Err(e)) => return Capture { code: Some(-1), out: e.to_string() },
        Err(_) => {
            let _ = child.start_kill();
            let _ = child.wait().await;
            None
        }
    };
    for r in readers {
        let _ = tokio::time::timeout(Duration::from_secs(1), r).await;
    }
    let out = String::from_utf8_lossy(&buf.lock().unwrap()).into_owned();
    Capture { code, out }
}

/// `parseInt(text, 10)`.
pub fn parse_int(text: &str) -> Option<i64> {
    let t = text.trim_start();
    let (neg, rest) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    let n: i64 = digits.parse().ok()?;
    Some(if neg { -n } else { n })
}

fn js_slice_chars(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

// ---------------------------------------------------------------------------------------------
// HostMonitor

/// One session as `appSessionCount` sees it.
pub struct SessionView {
    pub project_id: String,
    /// The session's own dev host ('' = its project's connection).
    pub host_id: String,
    pub shell: bool,
    pub status: String,
}

/// A session counts for its own dev host when it has one, else for its project's host; local shells for none.
pub fn count_sessions(host_id: &str, host_projects: &HashSet<String>, list: &[SessionView]) -> usize {
    list.iter()
        .filter(|v| if !v.host_id.is_empty() { v.host_id == host_id } else { !v.shell && host_projects.contains(&v.project_id) })
        .filter(|v| v.status != "exited" && v.status != "disconnected")
        .count()
}

fn session_views(core: &Core) -> Vec<SessionView> {
    sessions::manager(core)
        .list(None)
        .iter()
        .map(|x| {
            let extra = x.persist_extra();
            SessionView {
                project_id: x.base().project_id.clone(),
                host_id: s(&extra, "hostId").to_string(),
                shell: truthy(get(&extra, "shell")),
                status: x.base().status(),
            }
        })
        .collect()
}

pub fn app_session_count(core: &Core, host_id: &str) -> usize {
    let projects: HashSet<String> =
        core.store().projects().iter().filter(|p| s(p, "hostId") == host_id).map(|p| s(p, "id").to_string()).collect();
    count_sessions(host_id, &projects, &session_views(core))
}

/// `hosts.snapshot()`: every host with its check state and `appSessions`.
pub fn snapshot(core: &Arc<Core>) -> Value {
    let (hosts, projects) = {
        let st = core.store();
        (st.hosts().clone(), st.projects().clone())
    };
    let views = session_views(core);
    let state = mon(core).state.lock().unwrap().clone();
    let list = hosts
        .iter()
        .map(|h| {
            let id = s(h, "id");
            let mut m = h.as_object().cloned().unwrap_or_default();
            if let Some(st) = state.get(id) {
                for (k, v) in st {
                    m.insert(k.clone(), v.clone());
                }
            }
            let hp: HashSet<String> = projects.iter().filter(|p| s(p, "hostId") == id).map(|p| s(p, "id").to_string()).collect();
            m.insert("appSessions".into(), json!(count_sessions(id, &hp, &views)));
            Value::Object(m)
        })
        .collect();
    Value::Array(list)
}

fn emit(core: &Arc<Core>) {
    core.send("hosts:status", snapshot(core));
}

/// Resolves aliases from ~/.ssh/config (HostName / Port) so reachability checks match what ssh does.
pub async fn resolve(host: &Value) -> (String, Value) {
    let mut args: Vec<String> = vec!["-G".into()];
    let port = get(host, "port");
    if truthy(port) && util::js_number(port) != Some(22.0) {
        args.extend(["-p".into(), util::js_string(port)]);
    }
    let hn = s(host, "hostname");
    let user = s(host, "user");
    args.push(if user.is_empty() { hn.to_string() } else { format!("{user}@{hn}") });
    let r = run_capture(&Spec::new("ssh", args), 5000).await;
    if r.code != Some(0) {
        return (hn.to_string(), port.clone());
    }
    let key = |k: &str| -> String {
        let pre = format!("{k} ");
        r.out.lines().find(|l| l.starts_with(&pre)).map(|l| l[pre.len()..].trim().to_string()).unwrap_or_default()
    };
    let h = Some(key("hostname")).filter(|x| !x.is_empty()).unwrap_or_else(|| hn.to_string());
    let p = util::js_number(&json!(key("port"))).filter(|n| *n != 0.0 && !n.is_nan()).map(util::num).unwrap_or_else(|| port.clone());
    (h, p)
}

fn set_state(core: &Arc<Core>, id: &str, f: impl FnOnce(&mut Map<String, Value>)) -> Value {
    let m = mon(core);
    let mut st = m.state.lock().unwrap();
    let e = st.entry(id.to_string()).or_default();
    f(e);
    Value::Object(e.clone())
}

/// `hosts.check(host)`: TCP reachability of the ssh port.
pub async fn check(core: &Arc<Core>, host: &Value) -> Value {
    let (hn, port) = (s(host, "hostname"), get(host, "port"));
    let mut r = tcp_check(hn, port, 3000).await;
    if !r.ok && r.error.as_deref() == Some("ENOTFOUND") {
        let (th, tp) = resolve(host).await;
        if th != hn || &tp != port {
            r = tcp_check(&th, &tp, 3000).await;
        }
    }
    let st = set_state(core, s(host, "id"), |e| {
        e.insert("reachable".into(), json!(r.ok));
        e.insert("ms".into(), json!(r.ms));
        e.insert("error".into(), r.error.clone().map_or(Value::Null, Value::String));
        e.insert("checkedAt".into(), json!(util::now_ms()));
    });
    emit(core);
    st
}

/// `checkRemoteSessions(host)`: counts tmux sessions on the host (key-based ssh or a stored password).
pub async fn check_remote_sessions(core: &Arc<Core>, host: &Value) -> Result<Value, String> {
    let spec = build_remote_exec(&json!({"type": "ssh", "keepAlive": false}), Some(host), "tmux ls 2>/dev/null | wc -l")?;
    let r = run_capture(&spec, 20000).await;
    let ok = r.code == Some(0);
    let n = r.out.split_whitespace().last().and_then(parse_int);
    let st = set_state(core, s(host, "id"), |e| {
        e.insert("remoteTmux".into(), if ok { n.map_or(Value::Null, |n| json!(n)) } else { Value::Null });
        e.insert("sshOk".into(), json!(ok));
        e.insert("sshError".into(), if ok { Value::Null } else { json!(js_slice_chars(r.out.trim(), 200)) });
    });
    emit(core);
    Ok(st)
}

pub async fn check_all(core: &Arc<Core>) {
    let hosts = core.store().hosts().clone();
    join_all(hosts.iter().map(|h| check(core, h))).await;
}

/// `findFree({tag})`: the reachable host with the fewest app + remote tmux sessions (then the fastest), or null.
pub async fn find_free(core: &Arc<Core>, tag: &str) -> Value {
    let mut hosts = core.store().hosts().clone();
    if !tag.is_empty() {
        hosts.retain(|h| get(h, "tags").as_array().is_some_and(|t| t.iter().any(|x| x.as_str() == Some(tag))));
    }
    join_all(hosts.iter().map(|h| check(core, h))).await;
    let reachable: Vec<&Value> = {
        let st = mon(core).state.lock().unwrap().clone();
        hosts.iter().filter(|h| st.get(s(h, "id")).is_some_and(|e| truthy(get(&Value::Object(e.clone()), "reachable")))).collect()
    };
    join_all(reachable.iter().map(|h| check_remote_sessions(core, h))).await;
    let ids: HashSet<&str> = hosts.iter().map(|h| s(h, "id")).collect();
    let mut list: Vec<Value> =
        snapshot(core).as_array().cloned().unwrap_or_default().into_iter().filter(|h| ids.contains(s(h, "id")) && truthy(get(h, "reachable"))).collect();
    let n = |h: &Value, k: &str| util::js_number(get(h, k)).filter(|x| !x.is_nan()).unwrap_or(0.0);
    list.sort_by(|a, b| {
        let load = |h: &Value| n(h, "appSessions") + n(h, "remoteTmux");
        load(a).total_cmp(&load(b)).then(n(a, "ms").total_cmp(&n(b, "ms")))
    });
    list.into_iter().next().unwrap_or(Value::Null)
}

/// Rejects absolute paths and `..` segments.
pub fn validate_rel_path(rel: &str) -> Result<(), String> {
    if rel.is_empty() || rel.split('/').any(|seg| seg == "..") || rel.starts_with('/') {
        return Err("Path must be relative to the workspace folder and must not contain ..".into());
    }
    Ok(())
}

/// `createDirectory(host, relPath)`: `mkdir -p` below the host's workspace → `{path, absolute}`.
pub async fn create_directory(host: &Value, rel: &str) -> Result<Value, String> {
    validate_rel_path(rel)?;
    let ws = Some(s(host, "workspace")).filter(|w| !w.is_empty()).unwrap_or("~");
    let ws = ws.strip_suffix('/').unwrap_or(ws);
    let full = format!("{ws}/{rel}");
    let d = posix_dir(&full);
    let spec = build_remote_exec(&json!({"type": "ssh", "keepAlive": false}), Some(host), &format!("mkdir -p {d} && cd {d} && pwd"))?;
    let r = run_capture(&spec, 20000).await;
    if r.code != Some(0) {
        return Err(format!("mkdir failed: {}", r.out.trim()));
    }
    let abs = r.out.trim().split('\n').next_back().unwrap_or("").to_string();
    Ok(json!({"path": full, "absolute": abs}))
}

/// Starts the periodic checks: first after 1.5 s, then every 30 s.
pub fn start(core: &Arc<Core>) {
    let weak = Arc::downgrade(core);
    let h = crate::spawn(async move {
        let begin = tokio::time::Instant::now();
        tokio::time::sleep(FIRST_CHECK).await;
        let Some(c) = weak.upgrade() else { return };
        crate::spawn(async move { check_all(&c).await });
        let mut iv = tokio::time::interval_at(begin + CHECK_INTERVAL, CHECK_INTERVAL);
        loop {
            iv.tick().await;
            let Some(c) = weak.upgrade() else { return };
            crate::spawn(async move { check_all(&c).await });
        }
    });
    if let Some(old) = mon(core).timer.lock().unwrap().replace(h) {
        old.abort();
    }
}

pub fn stop(core: &Core) {
    if let Some(h) = mon(core).timer.lock().unwrap().take() {
        h.abort();
    }
}

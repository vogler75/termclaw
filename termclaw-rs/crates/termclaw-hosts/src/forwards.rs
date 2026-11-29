//! Port of forwards.js: port forwarding per SSH project — one background `ssh -N -L ...` while the
//! project has running terminal sessions. Status pushed as `forwards:status` {projectId: {status, error, forwards}}.
use serde_json::{json, Map, Value};
use std::io::Read;
use std::process::{Child, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};
use termclaw_core::{
    connect::{auth_env, build_forward_args, Spec},
    core::Core,
    sessions,
    util::{get, s, truthy},
};

/// ssh gives no ready signal with -N; a forward still alive after this long counts as active.
pub const ACTIVE_AFTER: Duration = Duration::from_millis(2500);
const LOG_MAX: usize = 2000;

struct Entry {
    gen: u64,
    status: String,
    error: Value,
    forwards: Value,
    stopped: Arc<AtomicBool>,
    child: Option<Arc<Mutex<Child>>>,
}

#[derive(Default)]
pub struct ForwardManager {
    /// projectId → entry, in start order (the JS Map).
    procs: Mutex<Vec<(String, Entry)>>,
    /// Serializes sync / restart / stop sequences.
    ops: Mutex<()>,
    gen: AtomicU64,
}

fn mgr(core: &Core) -> Arc<ForwardManager> {
    core.ext(ForwardManager::default)
}

/// A project wants its forwards while it is an ssh project with complete forwards and a running terminal.
pub fn wants_forwards(project: &Value) -> bool {
    s(project, "type") == "ssh"
        && get(project, "forwards").as_array().is_some_and(|l| l.iter().any(|f| truthy(get(f, "local")) && truthy(get(f, "remote"))))
}

pub fn wanted(core: &Core, project: Option<&Value>) -> bool {
    let Some(p) = project.filter(|p| wants_forwards(p)) else { return false };
    sessions::manager(core).list(Some(s(p, "id"))).iter().any(|x| x.base().kind == "terminal" && x.is_running())
}

pub fn snapshot(core: &Core) -> Value {
    let mut out = Map::new();
    for (id, e) in mgr(core).procs.lock().unwrap().iter() {
        out.insert(id.clone(), json!({"status": e.status, "error": e.error, "forwards": e.forwards}));
    }
    Value::Object(out)
}

fn emit(core: &Core) {
    core.send("forwards:status", snapshot(core));
}

/// Updates the entry of `id` if it is still the one started as `gen`.
fn update(core: &Core, id: &str, gen: u64, f: impl FnOnce(&mut Entry) -> bool) {
    let changed = {
        let m = mgr(core);
        let mut procs = m.procs.lock().unwrap();
        match procs.iter_mut().find(|(pid, e)| pid == id && e.gen == gen) {
            Some((_, e)) if !e.stopped.load(Ordering::SeqCst) => f(e),
            _ => false,
        }
    };
    if changed {
        emit(core);
    }
}

pub fn sync_all(core: &Arc<Core>) {
    let m = mgr(core);
    let _g = m.ops.lock().unwrap();
    let ids: Vec<String> = core.store().projects().iter().map(|p| s(p, "id").to_string()).collect();
    for id in &ids {
        sync_locked(core, id);
    }
    let running: Vec<String> = m.procs.lock().unwrap().iter().map(|(id, _)| id.clone()).collect();
    for id in running {
        if core.store().get_project(&id).is_none() {
            stop_locked(core, &id);
        }
    }
}

pub fn sync(core: &Arc<Core>, project_id: &str) {
    let m = mgr(core);
    let _g = m.ops.lock().unwrap();
    sync_locked(core, project_id);
}

fn sync_locked(core: &Arc<Core>, project_id: &str) {
    let p = core.store().get_project(project_id).cloned();
    let want = wanted(core, p.as_ref());
    let cur = mgr(core).procs.lock().unwrap().iter().any(|(id, _)| id == project_id);
    match (want, cur, p) {
        (true, false, Some(p)) => start_locked(core, &p),
        (false, true, _) => stop_locked(core, project_id),
        _ => {}
    }
}

pub fn restart(core: &Arc<Core>, project_id: &str) {
    let m = mgr(core);
    let _g = m.ops.lock().unwrap();
    stop_locked(core, project_id);
    sync_locked(core, project_id);
}

/// Starts the forward process of a project (no-op when its ssh arguments cannot be built).
pub fn start(core: &Arc<Core>, project: &Value) {
    let m = mgr(core);
    let _g = m.ops.lock().unwrap();
    start_locked(core, project);
}

fn start_locked(core: &Arc<Core>, p: &Value) {
    let host = Some(s(p, "hostId")).filter(|h| !h.is_empty()).and_then(|h| core.store().get_host(h).cloned());
    let Ok(args) = build_forward_args(p, host.as_ref()) else { return };
    let id = s(p, "id").to_string();
    let m = mgr(core);
    let gen = m.gen.fetch_add(1, Ordering::SeqCst) + 1;
    let stopped = Arc::new(AtomicBool::new(false));
    let mut entry = Entry { gen, status: "starting".into(), error: Value::Null, forwards: get(p, "forwards").clone(), stopped: stopped.clone(), child: None };
    let spec = Spec::new("ssh", args).with_env(auth_env(p, host.as_ref()));
    let mut cmd = spec.command();
    cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped());
    match cmd.spawn() {
        Ok(mut child) => {
            let stderr = child.stderr.take();
            let child = Arc::new(Mutex::new(child));
            entry.child = Some(child.clone());
            watch(Arc::downgrade(core), id.clone(), gen, child, stderr, stopped);
        }
        Err(e) => {
            entry.status = "error".into();
            entry.error = json!(if e.kind() == std::io::ErrorKind::NotFound { "spawn ssh ENOENT".to_string() } else { e.to_string() });
        }
    }
    {
        let mut procs = m.procs.lock().unwrap();
        procs.retain(|(pid, _)| pid != &id);
        procs.push((id, entry));
    }
    emit(core);
}

/// Collects stderr (last 2000 chars), marks the forward active after [`ACTIVE_AFTER`] and reports its exit.
fn watch(core: Weak<Core>, id: String, gen: u64, child: Arc<Mutex<Child>>, stderr: Option<std::process::ChildStderr>, stopped: Arc<AtomicBool>) {
    let log = Arc::new(Mutex::new(Vec::<u8>::new()));
    let reader = stderr.map(|mut r| {
        let log = log.clone();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            while let Ok(n) = r.read(&mut buf) {
                if n == 0 {
                    break;
                }
                let mut l = log.lock().unwrap();
                l.extend_from_slice(&buf[..n]);
                let len = l.len();
                if len > LOG_MAX * 4 {
                    l.drain(..len - LOG_MAX * 4);
                }
            }
        })
    });
    std::thread::spawn(move || {
        let begin = Instant::now();
        let mut marked = false;
        let code = loop {
            if stopped.load(Ordering::SeqCst) {
                return;
            }
            match child.lock().unwrap().try_wait() {
                Ok(Some(st)) => break st.code(),
                Ok(None) => {}
                Err(_) => break None,
            }
            if !marked && begin.elapsed() >= ACTIVE_AFTER {
                marked = true;
                let Some(c) = core.upgrade() else { return };
                update(&c, &id, gen, |e| {
                    if e.status != "starting" {
                        return false;
                    }
                    e.status = "active".into();
                    true
                });
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        if let Some(r) = reader {
            let t = Instant::now();
            while !r.is_finished() && t.elapsed() < Duration::from_millis(500) {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        let Some(c) = core.upgrade() else { return };
        let text = String::from_utf8_lossy(&log.lock().unwrap()).into_owned();
        let skip = text.chars().count().saturating_sub(LOG_MAX);
        let text: String = text.chars().skip(skip).collect();
        let last = text.trim().split('\n').next_back().unwrap_or("").to_string();
        let code = code.map_or("null".to_string(), |c| c.to_string());
        update(&c, &id, gen, |e| {
            e.status = "error".into();
            e.error = json!(format!("ssh forward exited ({code}) {last}"));
            true
        });
    });
}

pub fn stop(core: &Arc<Core>, project_id: &str) {
    let m = mgr(core);
    let _g = m.ops.lock().unwrap();
    stop_locked(core, project_id);
}

fn stop_locked(core: &Core, project_id: &str) {
    let entry = {
        let m = mgr(core);
        let mut procs = m.procs.lock().unwrap();
        let Some(i) = procs.iter().position(|(id, _)| id == project_id) else { return };
        procs.remove(i).1
    };
    entry.stopped.store(true, Ordering::SeqCst);
    if let Some(ch) = entry.child {
        let mut ch = ch.lock().unwrap();
        let _ = ch.kill();
        let _ = ch.wait();
    }
    emit(core);
}

pub fn shutdown(core: &Core) {
    let m = mgr(core);
    let _g = m.ops.lock().unwrap();
    let ids: Vec<String> = m.procs.lock().unwrap().iter().map(|(id, _)| id.clone()).collect();
    for id in ids {
        stop_locked(core, &id);
    }
}

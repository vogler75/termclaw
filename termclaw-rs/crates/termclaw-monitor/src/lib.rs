//! Live system monitor of the machine a project points at (port of monitor.js): one long-running shell loop per
//! watched project prints /proc samples every SAMPLE_SEC seconds; the counters are turned into rates and pushed as
//! `monitor:update` {projectId, snap}.
pub mod parse;

use parse::{build_snapshot, parse_sample, MonState, Raw, MARK, SCRIPT};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use termclaw_core::{
    api::{self, Registry},
    connect::{build_remote_exec, shq, windows_target, Spec},
    core::Core,
    util,
};
use tokio::io::AsyncReadExt;
use tokio::task::AbortHandle;

const IDLE_STOP_MS: u64 = 15000;

pub fn monitor_spec(project: &Value, host: Option<&Value>) -> Result<Spec, String> {
    build_remote_exec(project, host, &format!("exec sh -c {}", shq(&SCRIPT)))
}

/// Why the monitor cannot run for this project (None when it can).
pub fn unsupported(project: &Value) -> Option<String> {
    unsupported_on(project, std::env::consts::OS)
}

pub fn unsupported_on(project: &Value, os: &str) -> Option<String> {
    if windows_target(project) {
        return Some("The monitor needs a Linux machine; this project connects to Windows.".into());
    }
    if util::s(project, "type") == "local" && os != "linux" {
        return Some(
            "The monitor needs a Linux machine: an SSH host, a WSL distribution or a project on this computer when it runs Linux.".into(),
        );
    }
    None
}

fn spawn_task<F: std::future::Future<Output = ()> + Send + 'static>(f: F) -> Option<AbortHandle> {
    tokio::runtime::Handle::try_current().ok().map(|h| h.spawn(f).abort_handle())
}

struct State {
    watchers: usize,
    /// Identity of the running loop (the JS `this.proc === proc` checks); 0 = none.
    proc_gen: u64,
    proc: Option<AbortHandle>,
    next_gen: u64,
    stop_timer: Option<AbortHandle>,
    prev: Option<Raw>,
    state: MonState,
    snap: Value,
}

impl State {
    fn stop(&mut self) {
        if let Some(t) = self.stop_timer.take() {
            t.abort();
        }
        self.proc_gen = 0;
        if let Some(p) = self.proc.take() {
            p.abort();
        }
    }
}

struct ProjectMonitor {
    project_id: String,
    st: Mutex<State>,
}

fn emit(core: &Core, project_id: &str, snap: Value) {
    core.send("monitor:update", json!({"projectId": project_id, "snap": snap}));
}

impl ProjectMonitor {
    fn new(project_id: &str) -> Arc<ProjectMonitor> {
        Arc::new(ProjectMonitor {
            project_id: project_id.into(),
            st: Mutex::new(State {
                watchers: 0,
                proc_gen: 0,
                proc: None,
                next_gen: 0,
                stop_timer: None,
                prev: None,
                state: MonState::default(),
                snap: json!({"ok": false, "error": null, "loading": true, "updatedAt": 0}),
            }),
        })
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn snap(&self) -> Value {
        self.lock().snap.clone()
    }

    fn watch(self: &Arc<Self>, core: &Arc<Core>) {
        let start = {
            let mut s = self.lock();
            s.watchers += 1;
            if let Some(t) = s.stop_timer.take() {
                t.abort();
            }
            s.proc.is_none()
        };
        if start {
            self.start(core);
        }
    }

    fn unwatch(self: &Arc<Self>) {
        let mut s = self.lock();
        s.watchers = s.watchers.saturating_sub(1);
        if s.watchers == 0 {
            if let Some(t) = s.stop_timer.take() {
                t.abort();
            }
            let me = Arc::downgrade(self);
            s.stop_timer = spawn_task(async move {
                tokio::time::sleep(Duration::from_millis(IDLE_STOP_MS)).await;
                if let Some(m) = me.upgrade() {
                    let mut s = m.lock();
                    s.stop_timer = None;
                    s.stop();
                }
            });
        }
    }

    fn start(self: &Arc<Self>, core: &Arc<Core>) {
        let (project, host) = {
            let store = core.store();
            let p = store.get_project(&self.project_id).cloned().unwrap_or(Value::Null);
            let h = util::get(&p, "hostId").as_str().filter(|x| !x.is_empty()).and_then(|id| store.get_host(id).cloned());
            (p, h)
        };
        if let Some(err) = unsupported(&project) {
            return self.fail(core, &err);
        }
        let spec = match monitor_spec(&project, host.as_ref()) {
            Ok(s) => s,
            Err(e) => return self.fail(core, &e),
        };
        let mut s = self.lock();
        s.prev = None;
        s.snap = util::spread(&s.snap, &json!({"loading": true, "error": null}));
        s.next_gen += 1;
        let gen = s.next_gen;
        s.proc_gen = gen;
        let me = Arc::downgrade(self);
        let wcore = Arc::downgrade(core);
        s.proc = spawn_task(run_loop(me, wcore, gen, spec));
    }

    fn is_current(&self, gen: u64) -> bool {
        self.lock().proc_gen == gen
    }

    fn sample(&self, core: &Core, gen: u64, text: &str) {
        let raw = parse_sample(text);
        if raw.cpu.is_empty() {
            return self.fail(core, "This machine does not look like Linux (no /proc/stat).");
        }
        let snap = {
            let mut s = self.lock();
            if s.proc_gen != gen {
                return;
            }
            if let Some(st) = &raw.static_ {
                s.state.static_ = Some(st.clone());
            }
            if let Some(m) = &raw.mounts {
                s.state.mounts = m.clone();
            }
            s.snap = build_snapshot(s.prev.as_ref(), &raw, &s.state);
            s.prev = Some(raw);
            s.snap.clone()
        };
        emit(core, &self.project_id, snap);
    }

    fn fail(&self, core: &Core, message: &str) {
        let snap = {
            let mut s = self.lock();
            s.snap = util::spread(&s.snap, &json!({"ok": false, "loading": false, "error": message, "updatedAt": util::now_ms()}));
            s.stop();
            s.snap.clone()
        };
        emit(core, &self.project_id, snap);
    }

    fn stop(&self) {
        self.lock().stop();
    }

    /// Reconnect after an error (or restart the loop) when the user asks for a refresh.
    fn refresh(self: &Arc<Self>, core: &Arc<Core>) -> Value {
        let restart = {
            let s = self.lock();
            s.watchers > 0 && s.proc.is_none()
        };
        if restart {
            self.start(core);
        }
        self.snap()
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}
fn rfind(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).rposition(|w| w == needle)
}

async fn run_loop(me: Weak<ProjectMonitor>, wcore: Weak<Core>, gen: u64, spec: Spec) {
    let mut cmd = spec.tokio_command();
    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::piped()).stderr(std::process::Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let msg = if e.kind() == std::io::ErrorKind::NotFound { format!("{} not found", spec.file) } else { e.to_string() };
            if let (Some(m), Some(c)) = (me.upgrade(), wcore.upgrade()) {
                if m.is_current(gen) {
                    m.fail(&c, &msg);
                }
            }
            return;
        }
    };
    let mut stdout = child.stdout.take().unwrap();
    let mut stderr = child.stderr.take().unwrap();
    let err_text = Arc::new(Mutex::new(String::new()));
    let et = err_text.clone();
    let err_task = tokio::spawn(async move {
        let mut b = [0u8; 4096];
        while let Ok(n) = stderr.read(&mut b).await {
            if n == 0 {
                break;
            }
            let mut t = et.lock().unwrap();
            t.push_str(&String::from_utf8_lossy(&b[..n]));
            let chars: Vec<char> = t.chars().collect();
            if chars.len() > 2000 {
                *t = chars[chars.len() - 2000..].iter().collect();
            }
        }
    });
    let end_mark = format!("{MARK}END\n").into_bytes();
    let begin_mark = format!("{MARK}BEGIN\n").into_bytes();
    let mut buf: Vec<u8> = vec![];
    let mut b = vec![0u8; 65536];
    loop {
        let n = match stdout.read(&mut b).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        buf.extend_from_slice(&b[..n]);
        while let Some(end) = find(&buf, &end_mark) {
            let chunk: Vec<u8> = buf[..end].to_vec();
            buf.drain(..end + end_mark.len());
            if let Some(begin) = rfind(&chunk, &begin_mark) {
                let text = String::from_utf8_lossy(&chunk[begin + begin_mark.len()..]).into_owned();
                let (Some(m), Some(c)) = (me.upgrade(), wcore.upgrade()) else { return };
                m.sample(&c, gen, &text);
            }
        }
        if buf.len() > 4_000_000 {
            buf.clear();
        }
    }
    let code = child.wait().await.ok().and_then(|s| s.code());
    let _ = err_task.await;
    let (Some(m), Some(c)) = (me.upgrade(), wcore.upgrade()) else { return };
    let watchers = {
        let mut s = m.lock();
        if s.proc_gen != gen {
            return;
        }
        s.proc_gen = 0;
        s.proc = None;
        s.watchers
    };
    if watchers > 0 {
        let t = err_text.lock().unwrap().trim().to_string();
        let last = t.split('\n').next_back().unwrap_or("").to_string();
        let msg = if last.is_empty() {
            format!("Connection closed (exit code {})", code.map(|c| c.to_string()).unwrap_or_else(|| "null".into()))
        } else {
            last
        };
        m.fail(&c, &msg);
    }
}

#[derive(Default)]
struct MonitorManager {
    projects: Mutex<HashMap<String, Arc<ProjectMonitor>>>,
}

impl MonitorManager {
    fn map(&self) -> std::sync::MutexGuard<'_, HashMap<String, Arc<ProjectMonitor>>> {
        self.projects.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, core: &Core, project_id: &str) -> Result<Arc<ProjectMonitor>, String> {
        let enabled = {
            let store = core.store();
            let p = store.get_project(project_id).ok_or("Unknown project")?;
            util::truthy(util::get(util::get(p, "monitor"), "enabled"))
        };
        if !enabled {
            return Err("The monitor is not enabled for this project".into());
        }
        Ok(self.map().entry(project_id.into()).or_insert_with(|| ProjectMonitor::new(project_id)).clone())
    }

    /// Project changed (monitor switched off, connection changed) or deleted.
    fn reset(&self, core: &Arc<Core>, project_id: &str, restart: bool) {
        let Some(m) = self.map().remove(project_id) else { return };
        m.stop();
        let watchers = m.lock().watchers;
        if restart && watchers > 0 {
            if let Ok(n) = self.get(core, project_id) {
                for _ in 0..watchers {
                    n.watch(core);
                }
            }
        }
    }

    fn shutdown(&self) {
        for m in self.map().values() {
            m.stop();
        }
    }
}

fn mgr(core: &Core) -> Arc<MonitorManager> {
    core.ext(MonitorManager::default)
}

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    reg.sync("monitorWatch", |c, a| {
        let m = mgr(c).get(c, &a.str(0))?;
        m.watch(c);
        Ok(m.snap())
    });
    reg.sync("monitorUnwatch", |c, a| {
        let m = mgr(c).map().get(&a.str(0)).cloned();
        if let Some(m) = m {
            m.unwatch();
        }
        api::ok()
    });
    reg.sync("monitorRefresh", |c, a| {
        let m = mgr(c).get(c, &a.str(0))?;
        Ok(m.refresh(c))
    });
    core.on("monitor:reset", |c, p| mgr(c).reset(c, &util::js_string(p), true));
    // A deleted project must not be re-created by the reset that follows.
    core.on("project:deleting", |c, p| mgr(c).reset(c, &util::js_string(p), false));
    core.on("shutdown", |c, _| mgr(c).shutdown());
}

#[cfg(test)]
mod tests;

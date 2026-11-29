//! Scheduled prompts (port of `src/main/schedules.js`): at the times of a cron expression a prompt
//! goes to a session (terminal or agent) or to an orchestrator. Runs while the app is open; times
//! that pass while it is closed are skipped.
use crate::cron::{describe_cron, next_run_expr, parse_cron};
use crate::spawn;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termclaw_coding_agents::target::{RunOutput, Target};
use termclaw_core::api::ApiResult;
use termclaw_core::core::Core;
use termclaw_core::sessions;
use termclaw_core::util::{self, get, js_number, now_ms, s, truthy};
use tokio::task::AbortHandle;

const RUNS_KEPT: usize = 20;
const BUSY: [&str; 3] = ["wait", "skip", "send"];
const STOPPED: [&str; 3] = ["disconnected", "error", "exited"];

/// A terminal takes every line break as Enter. A program that asked for bracketed paste (agents,
/// modern shells) gets several lines as one block; for any other the lines are joined.
pub fn terminal_text(bracketed_paste: bool, text: &str) -> String {
    if !text.contains(['\r', '\n']) {
        return text.to_string();
    }
    if bracketed_paste {
        return format!("\x1b[200~{}\x1b[201~", text.replace("\r\n", "\r").replace('\n', "\r"));
    }
    text.split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).trim())
        .filter(|l| !l.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

// ---------------------------------------------------------------------------------------------
// Ports (the session manager, the orchestrators and the precheck; replaced by fakes in tests)

/// What the schedules need to know about a session.
#[derive(Clone, Debug, Default)]
pub struct SessView {
    pub id: String,
    pub name: String,
    pub kind: String,
    pub status: String,
    pub error: String,
}

pub trait SessionPort: Send + Sync {
    fn list(&self, core: &Arc<Core>, project_id: &str) -> Vec<SessView>;
    fn open(&self, core: &Arc<Core>, project_id: &str, opts: &Value) -> Result<(), String>;
    fn reconnect(&self, core: &Arc<Core>, id: &str);
    /// Whether the program in a terminal session asked for bracketed paste.
    fn bracketed_paste(&self, core: &Arc<Core>, id: &str) -> bool;
    /// Sends a prompt followed by Enter.
    fn send(&self, core: &Arc<Core>, id: &str, text: String) -> BoxFuture<'static, ApiResult>;
}

pub trait OrchPort: Send + Sync {
    /// Name of an existing orchestrator (`orchestrators.get(id)`).
    fn name(&self, core: &Arc<Core>, id: &str) -> Option<String>;
    /// `orchestrators.describe(id)`.
    fn describe(&self, core: &Arc<Core>, id: &str) -> Option<Value>;
    fn start(&self, core: &Arc<Core>, id: &str) -> BoxFuture<'static, Result<Value, String>>;
    fn send(&self, core: &Arc<Core>, id: &str, text: String) -> BoxFuture<'static, Result<(), String>>;
}

/// `precheck(project, host, command)` → `{code, out, err}`.
pub type Precheck = Arc<dyn Fn(Value, Option<Value>, String) -> BoxFuture<'static, RunOutput> + Send + Sync>;

struct RealSessions;

fn bracketed_from_snapshot(sess: &sessions::SessionRef) -> bool {
    // The serialized screen ends with the input modes; the last of ?2004h / ?2004l wins.
    let snap = sess.serialize();
    match (snap.rfind("\x1b[?2004h"), snap.rfind("\x1b[?2004l")) {
        (Some(h), Some(l)) => h > l,
        (Some(_), None) => true,
        _ => false,
    }
}

impl SessionPort for RealSessions {
    fn list(&self, core: &Arc<Core>, project_id: &str) -> Vec<SessView> {
        sessions::manager(core)
            .list(Some(project_id))
            .iter()
            .map(|x| {
                let b = x.base();
                let st = b.state();
                let error = match &st.error {
                    Value::Null => String::new(),
                    v => util::js_string(v),
                };
                SessView { id: b.id.clone(), name: st.name.clone(), kind: b.kind.clone(), status: st.status.clone(), error }
            })
            .collect()
    }
    fn open(&self, core: &Arc<Core>, project_id: &str, opts: &Value) -> Result<(), String> {
        sessions::manager(core).open(core, project_id, opts).map(|_| ())
    }
    fn reconnect(&self, core: &Arc<Core>, id: &str) {
        sessions::manager(core).reconnect(core, id);
    }
    fn bracketed_paste(&self, core: &Arc<Core>, id: &str) -> bool {
        sessions::manager(core).get(id).is_some_and(|x| bracketed_from_snapshot(&x))
    }
    fn send(&self, core: &Arc<Core>, id: &str, text: String) -> BoxFuture<'static, ApiResult> {
        let sess = sessions::manager(core).get(id);
        Box::pin(async move {
            match sess {
                Some(x) => x.send(text, true).await,
                None => Err("the session was closed".into()),
            }
        })
    }
}

struct RealOrchestrators;

impl OrchPort for RealOrchestrators {
    fn name(&self, core: &Arc<Core>, id: &str) -> Option<String> {
        crate::orchestrators::get_orch(core, id).map(|o| util::js_string(get(&o, "name")))
    }
    fn describe(&self, core: &Arc<Core>, id: &str) -> Option<Value> {
        crate::orchestrators::describe(core, id)
    }
    fn start(&self, core: &Arc<Core>, id: &str) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(crate::orchestrators::start(core.clone(), id.to_string()))
    }
    fn send(&self, core: &Arc<Core>, id: &str, text: String) -> BoxFuture<'static, Result<(), String>> {
        let (core, id) = (core.clone(), id.to_string());
        Box::pin(async move { crate::orchestrators::send(core, id, text).await.map(|_| ()) })
    }
}

fn default_precheck() -> Precheck {
    Arc::new(|project, host, command| Box::pin(async move { Target::new(&project, host.as_ref()).run(&command, 120_000).await }))
}

// ---------------------------------------------------------------------------------------------
// Manager state

/// Options (tests replace them with [`configure`]).
#[derive(Clone)]
pub struct Config {
    pub sessions: Arc<dyn SessionPort>,
    pub orchestrators: Arc<dyn OrchPort>,
    pub precheck: Precheck,
    pub now: Arc<dyn Fn() -> i64 + Send + Sync>,
    pub poll_ms: u64,
    pub start_wait_ms: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            sessions: Arc::new(RealSessions),
            orchestrators: Arc::new(RealOrchestrators),
            precheck: default_precheck(),
            now: Arc::new(now_ms),
            poll_ms: 1000,
            start_wait_ms: 120_000,
        }
    }
}

#[derive(Default)]
struct Manager {
    cfg: Mutex<Config>,
    next: Mutex<HashMap<String, i64>>,
    running: Mutex<HashSet<String>>,
    timer: Mutex<Option<AbortHandle>>,
}

fn mgr(core: &Core) -> Arc<Manager> {
    core.ext(Manager::default)
}

fn cfg(core: &Core) -> Config {
    mgr(core).cfg.lock().unwrap().clone()
}

/// Changes the options (ports, clock, poll intervals).
pub fn configure(core: &Core, f: impl FnOnce(&mut Config)) {
    f(&mut mgr(core).cfg.lock().unwrap());
}

fn items(core: &Core) -> Vec<Value> {
    core.store().data["schedules"].as_array().cloned().unwrap_or_default()
}

/// `get(id)`.
pub fn get_schedule(core: &Core, id: &str) -> Option<Value> {
    items(core).into_iter().find(|x| s(x, "id") == id)
}

/// Applies `f` to the stored schedule with this id; false when there is none.
fn update_item(core: &Core, id: &str, f: impl FnOnce(&mut Value)) -> bool {
    let mut st = core.store();
    if !st.data["schedules"].is_array() {
        st.data["schedules"] = json!([]);
    }
    let Some(item) = st.data["schedules"].as_array_mut().and_then(|a| a.iter_mut().find(|x| s(x, "id") == id)) else {
        return false;
    };
    f(item);
    st.save();
    true
}

// ---------------------------------------------------------------------------------------------
// Planning

/// Starts the 15 s timer (planning every schedule first).
pub fn start(core: &Arc<Core>) {
    for x in items(core) {
        plan(core, &x);
    }
    let weak = Arc::downgrade(core);
    let h = spawn(async move {
        loop {
            tokio::time::sleep(Duration::from_secs(15)).await;
            match weak.upgrade() {
                Some(c) => tick(&c),
                None => break,
            }
        }
    });
    if let Some(old) = mgr(core).timer.lock().unwrap().replace(h) {
        old.abort();
    }
}

pub fn stop(core: &Core) {
    if let Some(h) = mgr(core).timer.lock().unwrap().take() {
        h.abort();
    }
}

/// After an import: plan every schedule again.
pub fn replan(core: &Arc<Core>) {
    mgr(core).next.lock().unwrap().clear();
    for x in items(core) {
        plan(core, &x);
    }
    changed(core);
}

/// A renamed session keeps its schedules.
pub fn session_renamed(core: &Arc<Core>, project_id: &str, from: &str, to: &str) {
    let hit = {
        let mut st = core.store();
        let mut hit = false;
        if let Some(list) = st.data["schedules"].as_array_mut() {
            for x in list.iter_mut() {
                let t = &mut x["target"];
                if s(t, "type") == "session" && s(t, "projectId") == project_id && s(t, "session") == from {
                    t["session"] = json!(to);
                    hit = true;
                }
            }
        }
        if hit {
            st.save();
        }
        hit
    };
    if hit {
        changed(core);
    }
}

fn plan(core: &Core, x: &Value) {
    let id = s(x, "id").to_string();
    let mut at = None;
    if truthy(get(x, "enabled")) {
        let now = (cfg(core).now)();
        at = next_run_expr(&util::js_string(get(x, "cron")), now).ok().flatten();
    }
    let m = mgr(core);
    let mut next = m.next.lock().unwrap();
    match at {
        Some(t) => {
            next.insert(id, t);
        }
        None => {
            next.remove(&id);
        }
    }
}

/// Runs every schedule whose time has come.
pub fn tick(core: &Arc<Core>) {
    let now = (cfg(core).now)();
    for x in items(core) {
        let id = s(&x, "id").to_string();
        let at = mgr(core).next.lock().unwrap().get(&id).copied();
        let Some(at) = at else { continue };
        if !truthy(get(&x, "enabled")) || now < at {
            continue;
        }
        plan(core, &x);
        let c = core.clone();
        spawn(async move {
            let _ = run(c, id, false).await;
        });
    }
}

// ---------------------------------------------------------------------------------------------
// Listing

/// `targetLabel(t)`.
pub fn target_label(core: &Arc<Core>, t: &Value) -> String {
    if !truthy(t) {
        return "?".into();
    }
    if s(t, "type") == "orchestrator" {
        return cfg(core).orchestrators.name(core, s(t, "id")).unwrap_or_else(|| "deleted orchestrator".into());
    }
    let pname = core.store().get_project(s(t, "projectId")).map(|p| util::js_string(get(p, "name")));
    format!("{}/{}", pname.unwrap_or_else(|| "?".into()), util::js_string(get(t, "session")))
}

fn describe(core: &Arc<Core>, x: &Value) -> Value {
    let id = s(x, "id");
    let m = mgr(core);
    let next_at = m.next.lock().unwrap().get(id).copied();
    let running = m.running.lock().unwrap().contains(id);
    util::spread(
        x,
        &json!({
            "text": describe_cron(&util::js_string(get(x, "cron"))),
            "nextAt": next_at,
            "targetLabel": target_label(core, get(x, "target")),
            "running": running,
        }),
    )
}

/// `list()`.
pub fn list(core: &Arc<Core>) -> Value {
    Value::Array(items(core).iter().map(|x| describe(core, x)).collect())
}

/// `preview(cron)` → `{text, nextAt}`.
pub fn preview(core: &Arc<Core>, cron: &str) -> Result<Value, String> {
    let c = parse_cron(cron)?;
    let at = crate::cron::next_run(&c, (cfg(core).now)());
    Ok(json!({ "text": describe_cron(cron), "nextAt": at }))
}

fn changed(core: &Arc<Core>) {
    core.send("sched:list", list(core));
}

// ---------------------------------------------------------------------------------------------
// Editing

fn str_of(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        v if !truthy(v) && !v.is_number() => String::new(),
        v => util::js_string(v),
    }
}

/// `save(input)`.
pub fn save(core: &Arc<Core>, input: &Value) -> Result<Value, String> {
    let existing = Some(s(input, "id")).filter(|i| !i.is_empty()).and_then(|i| get_schedule(core, i));
    let busy = s(input, "busy");
    let wait = match js_number(get(input, "busyWaitMin")) {
        Some(f) if f != 0.0 && !f.is_nan() => f,
        _ => 30.0,
    };
    let name = str_of(get(input, "name")).trim().to_string();
    let mut x = json!({
        "id": existing.as_ref().map(|e| s(e, "id").to_string()).unwrap_or_else(util::uid),
        "name": if name.is_empty() { "Scheduled prompt".to_string() } else { name },
        "enabled": get(input, "enabled") != &Value::Bool(false),
        "cron": str_of(get(input, "cron")).trim(),
        "prompt": str_of(get(input, "prompt")),
        "target": null,
        "busy": if BUSY.contains(&busy) { busy } else { "wait" },
        "busyWaitMin": util::num(wait.clamp(1.0, 720.0)),
        "startIfStopped": truthy(get(input, "startIfStopped")),
        "precheck": str_of(get(input, "precheck")).trim(),
        "runs": existing.as_ref().map(|e| get(e, "runs").clone()).filter(truthy).unwrap_or_else(|| json!([])),
    });
    let cron = s(&x, "cron").to_string();
    parse_cron(&cron)?;
    if next_run_expr(&cron, (cfg(core).now)())?.is_none() {
        return Err("Schedule: this time never comes".into());
    }
    if s(&x, "prompt").trim().is_empty() {
        return Err("The prompt is empty".into());
    }
    let t = get(input, "target");
    if s(t, "type") == "orchestrator" {
        if cfg(core).orchestrators.name(core, s(t, "id")).is_none() {
            return Err("Choose an orchestrator".into());
        }
        x["target"] = json!({ "type": "orchestrator", "id": s(t, "id") });
        x["precheck"] = json!("");
    } else {
        let has_project = core.store().get_project(s(t, "projectId")).is_some();
        if !has_project || !truthy(get(t, "session")) {
            return Err("Choose a session".into());
        }
        x["target"] = json!({ "type": "session", "projectId": s(t, "projectId"), "session": util::js_string(get(t, "session")) });
    }
    let id = s(&x, "id").to_string();
    let replaced = existing.is_some()
        && update_item(core, &id, |e| {
            *e = util::spread(e, &x);
        });
    if !replaced {
        let mut st = core.store();
        if !st.data["schedules"].is_array() {
            st.data["schedules"] = json!([]);
        }
        st.data["schedules"].as_array_mut().unwrap().push(x.clone());
        st.save();
    }
    plan(core, &x);
    let detail = format!("{}: {} → {}", s(&x, "name"), cron, target_label(core, &x["target"]));
    core.audit.add(json!({ "source": "schedule", "action": if existing.is_some() { "update" } else { "create" }, "detail": detail }));
    changed(core);
    let stored = get_schedule(core, &id).unwrap_or(x);
    Ok(describe(core, &stored))
}

/// `setEnabled(id, on)`.
pub fn set_enabled(core: &Arc<Core>, id: &str, on: bool) {
    if !update_item(core, id, |x| x["enabled"] = json!(on)) {
        return;
    }
    if let Some(x) = get_schedule(core, id) {
        plan(core, &x);
    }
    changed(core);
}

/// `remove(id)`.
pub fn remove(core: &Arc<Core>, id: &str) {
    let Some(x) = get_schedule(core, id) else { return };
    {
        let mut st = core.store();
        if let Some(a) = st.data["schedules"].as_array_mut() {
            a.retain(|y| s(y, "id") != id);
        }
        st.save();
    }
    mgr(core).next.lock().unwrap().remove(id);
    core.audit.add(json!({ "source": "schedule", "action": "delete", "detail": util::js_string(get(&x, "name")) }));
    changed(core);
}

// ---------------------------------------------------------------------------------------------
// Running

/// Runs one schedule now; resolves to the recorded run `{at, outcome: sent | skipped | failed, detail, manual}`.
pub async fn run(core: Arc<Core>, id: String, manual: bool) -> Result<Value, String> {
    let x = get_schedule(&core, &id).ok_or_else(|| "unknown schedule".to_string())?;
    let m = mgr(&core);
    if !m.running.lock().unwrap().insert(id.clone()) {
        return Ok(record(&core, &x, "skipped", "the previous run is still waiting for its target", manual));
    }
    changed(&core);
    let res = deliver(&core, &x).await;
    m.running.lock().unwrap().remove(&id);
    let (outcome, detail) = match res {
        Ok((o, d)) => (o, d),
        Err(e) => ("failed", e),
    };
    Ok(record(&core, &x, outcome, &detail, manual))
}

fn record(core: &Arc<Core>, x: &Value, outcome: &str, detail: &str, manual: bool) -> Value {
    let detail: String = detail.chars().take(300).collect();
    let mut run = json!({ "at": (cfg(core).now)(), "outcome": outcome, "detail": detail });
    if manual {
        run["manual"] = json!(true);
    }
    let id = s(x, "id");
    update_item(core, id, |e| {
        let mut runs = e["runs"].as_array().cloned().unwrap_or_default();
        runs.push(run.clone());
        let n = runs.len();
        if n > RUNS_KEPT {
            runs.drain(0..n - RUNS_KEPT);
        }
        e["runs"] = Value::Array(runs);
    });
    let name = util::js_string(get(x, "name"));
    let label = format!("{name} → {}", target_label(core, get(x, "target")));
    let mut entry = json!({
        "source": "schedule",
        "action": outcome,
        "detail": if detail.is_empty() { label.clone() } else { format!("{label}: {detail}") },
    });
    if outcome == "failed" {
        entry["error"] = json!(if detail.is_empty() { "failed" } else { detail.as_str() });
    }
    core.audit.add(entry);
    if outcome == "failed" {
        core.notify(&format!("Scheduled prompt failed: {name}"), &detail, Some(("show-view".into(), json!({ "view": "sched" }))));
    }
    changed(core);
    run
}

type Delivered = Result<(&'static str, String), String>;

async fn deliver(core: &Arc<Core>, x: &Value) -> Delivered {
    let t = get(x, "target");
    if s(t, "type") == "orchestrator" {
        return to_orchestrator(core, x).await;
    }
    let (project, host) = {
        let st = core.store();
        let project = st.get_project(s(t, "projectId")).cloned();
        let host = project.as_ref().and_then(|p| Some(s(p, "hostId")).filter(|h| !h.is_empty()).and_then(|h| st.get_host(h).cloned()));
        (project, host)
    };
    let project = project.ok_or_else(|| "the project no longer exists".to_string())?;
    let precheck = s(x, "precheck").to_string();
    if !precheck.is_empty() {
        let r = (cfg(core).precheck)(project.clone(), host, precheck).await;
        if r.code != 0 {
            let msg = if !r.err.is_empty() { r.err.clone() } else { r.out.clone() };
            let msg = msg.trim();
            let tail = if msg.is_empty() { String::new() } else { format!(": {}", msg.split('\n').next_back().unwrap_or("")) };
            return Ok(("skipped", format!("precheck ended with {}{tail}", r.code)));
        }
    }
    to_session(core, x, &project).await
}

fn find_session(core: &Arc<Core>, x: &Value) -> Option<SessView> {
    let t = get(x, "target");
    let name = util::js_string(get(t, "session"));
    cfg(core).sessions.list(core, s(t, "projectId")).into_iter().find(|v| v.name == name)
}

/// Waits until `test()` is true; false after the timeout.
async fn until(core: &Arc<Core>, timeout_ms: u64, mut test: impl FnMut() -> bool) -> bool {
    let end = Instant::now() + Duration::from_millis(timeout_ms);
    let poll = cfg(core).poll_ms;
    while Instant::now() < end {
        if test() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(poll)).await;
    }
    test()
}

fn busy_wait_min(x: &Value) -> f64 {
    js_number(get(x, "busyWaitMin")).unwrap_or(30.0)
}

async fn to_session(core: &Arc<Core>, x: &Value, project: &Value) -> Delivered {
    let c = cfg(core);
    let target_session = util::js_string(get(get(x, "target"), "session"));
    let mut sess = find_session(core, x);
    let mut started = false;
    if sess.as_ref().is_none_or(|v| STOPPED.contains(&v.status.as_str())) {
        if !truthy(get(x, "startIfStopped")) {
            return Err(match &sess {
                Some(v) => format!("the session is {}", v.status),
                None => "the session is not open".into(),
            });
        }
        match &sess {
            Some(v) => c.sessions.reconnect(core, &v.id),
            None => {
                // One of the project's configured terminals with this name, else its default session.
                let tpl = get(project, "terminals")
                    .as_array()
                    .and_then(|a| a.iter().find(|t| s(t, "name") == target_session).cloned())
                    .unwrap_or_else(|| json!({}));
                let opts = util::spread(&tpl, &json!({ "name": target_session, "exactName": true }));
                // Like the JS, an open error shows up as "did not get ready" below.
                let _ = c.sessions.open(core, s(project, "id"), &opts);
            }
        }
        started = true;
        let ready = until(core, c.start_wait_ms, || {
            find_session(core, x).is_none_or(|v| matches!(v.status.as_str(), "waiting" | "error" | "exited"))
        })
        .await;
        sess = find_session(core, x);
        match &sess {
            Some(v) if ready && v.status == "waiting" => {}
            _ => {
                let err = sess.as_ref().map(|v| v.error.clone()).filter(|e| !e.is_empty());
                return Err(format!("the session did not get ready{}", err.map(|e| format!(": {e}")).unwrap_or_default()));
            }
        }
    }
    let busy = s(x, "busy");
    let mut v = sess.expect("session present");
    if v.status != "waiting" && busy != "send" {
        if busy == "skip" {
            return Ok(("skipped", "the session is busy".into()));
        }
        let mins = busy_wait_min(x);
        let idle = until(core, (mins * 60_000.0) as u64, || {
            find_session(core, x).is_none_or(|v| v.status != "working" && v.status != "starting")
        })
        .await;
        v = find_session(core, x).ok_or_else(|| "the session was closed while waiting".to_string())?;
        if !idle {
            return Ok(("skipped", format!("the session was still busy after {} min", util::js_string(&util::num(mins)))));
        }
        if v.status != "waiting" {
            return Err(format!("the session is {}", v.status));
        }
    }
    let prompt = util::js_string(get(x, "prompt"));
    let text = if v.kind == "terminal" { terminal_text(c.sessions.bracketed_paste(core, &v.id), &prompt) } else { prompt };
    c.sessions.send(core, &v.id, text).await?;
    Ok(("sent", if started { "session started".into() } else { String::new() }))
}

async fn to_orchestrator(core: &Arc<Core>, x: &Value) -> Delivered {
    let c = cfg(core);
    let oid = s(get(x, "target"), "id").to_string();
    let state = || c.orchestrators.describe(core, &oid);
    let st_of = |o: &Value| s(o, "state").to_string();
    let mut o = state().ok_or_else(|| "the orchestrator no longer exists".to_string())?;
    let mut started = false;
    if matches!(st_of(&o).as_str(), "stopped" | "error") {
        if !truthy(get(x, "startIfStopped")) {
            return Err(format!("the orchestrator is {}", if st_of(&o) == "error" { "in an error state" } else { "stopped" }));
        }
        let r = c.orchestrators.start(core, &oid).await;
        started = true;
        match r {
            Ok(v) if !matches!(st_of(&v).as_str(), "stopped" | "error") => o = v,
            Ok(v) => {
                let err = Some(s(&v, "error")).filter(|e| !e.is_empty()).map(|e| format!(": {e}")).unwrap_or_default();
                return Err(format!("the orchestrator did not start{err}"));
            }
            Err(e) => return Err(e),
        }
    }
    let busy = |o: &Option<Value>| o.as_ref().is_some_and(|o| truthy(get(o, "busy")) || matches!(s(o, "state"), "running" | "starting"));
    let mode = s(x, "busy");
    if busy(&Some(o.clone())) && mode != "send" {
        if mode == "skip" {
            return Ok(("skipped", "the orchestrator is busy".into()));
        }
        let mins = busy_wait_min(x);
        let idle = until(core, (mins * 60_000.0) as u64, || !busy(&state())).await;
        o = state().ok_or_else(|| "the orchestrator was deleted while waiting".to_string())?;
        if !idle {
            return Ok(("skipped", format!("the orchestrator was still busy after {} min", util::js_string(&util::num(mins)))));
        }
        if matches!(st_of(&o).as_str(), "stopped" | "error") {
            return Err("the orchestrator stopped while waiting".into());
        }
    }
    c.orchestrators.send(core, &oid, util::js_string(get(x, "prompt"))).await?;
    Ok(("sent", if started { "orchestrator started".into() } else { String::new() }))
}

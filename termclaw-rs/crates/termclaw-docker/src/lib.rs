//! Lightweight Docker management per project (port of docker.js): the Docker Engine API reached through
//! `docker system dial-stdio` on the project machine (over ssh, in WSL or locally) — the same transport as
//! DOCKER_HOST=ssh://. No local port is opened: each HTTP connection is one dial-stdio process; connections are
//! kept alive and reused.
pub mod client;
pub mod parse;

pub use client::DockerClient;
pub use parse::{dial_spec, exec_command};

use parse::{container_info, cpu_percent, disk_usage, engine_info, enc, form_enc, host_stats_script, mem_usage, n, parse_host_stats, prune_result, sum_blk, sum_net, FrameDecoder};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard, Weak};
use std::time::Duration;
use termclaw_core::{
    api::{self, Registry},
    connect::{build_remote_exec, IS_WIN},
    core::Core,
    proc, sessions, util,
};
use tokio::task::{AbortHandle, JoinSet};

const FAST_MS: u64 = 3000; // container list and stats
const SLOW_MS: i64 = 60000; // engine info, disk usage (system df), host memory/disk
const IDLE_CLOSE_MS: u64 = 60000; // close the connections this long after the Docker tab was left

fn spawn_task<F: std::future::Future<Output = ()> + Send + 'static>(f: F) -> Option<AbortHandle> {
    tokio::runtime::Handle::try_current().ok().map(|h| h.spawn(f).abort_handle())
}

fn emit(core: &Core, project_id: &str, snap: Value) {
    core.send("docker:update", json!({"projectId": project_id, "snap": snap}));
}

fn project_and_host(core: &Core, project_id: &str) -> Option<(Value, Option<Value>)> {
    let store = core.store();
    let p = store.get_project(project_id)?.clone();
    let hid = util::s(&p, "hostId");
    let host = if hid.is_empty() { None } else { store.get_host(hid).cloned() };
    Some((p, host))
}

struct St {
    watchers: usize,
    client: Option<Arc<DockerClient>>,
    timer: Option<AbortHandle>,
    close_timer: Option<AbortHandle>,
    /// container id -> last stats sample (CPU needs two)
    prev_stats: HashMap<String, Value>,
    snap: Value,
    last_slow: i64,
    busy: bool,
    slow_busy: bool,
    slow_again: bool,
}

impl St {
    fn close_connections(&mut self) {
        if let Some(c) = self.client.take() {
            c.close();
        }
    }
}

pub struct ProjectDocker {
    project_id: String,
    st: Mutex<St>,
}

/// Resets `busy` even when the tick future is dropped.
struct BusyGuard<'a>(&'a ProjectDocker);
impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.0.lock().busy = false;
    }
}

impl ProjectDocker {
    fn new(project_id: &str) -> Arc<ProjectDocker> {
        Arc::new(ProjectDocker {
            project_id: project_id.into(),
            st: Mutex::new(St {
                watchers: 0,
                client: None,
                timer: None,
                close_timer: None,
                prev_stats: HashMap::new(),
                snap: json!({"ok": false, "error": null, "loading": true, "info": null, "containers": [], "df": null, "host": null, "updatedAt": 0, "slowAt": 0}),
                last_slow: 0,
                busy: false,
                slow_busy: false,
                slow_again: false,
            }),
        })
    }

    fn lock(&self) -> MutexGuard<'_, St> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn snap(&self) -> Value {
        self.lock().snap.clone()
    }

    fn client(&self, core: &Core) -> Result<Arc<DockerClient>, String> {
        if let Some(c) = &self.lock().client {
            return Ok(c.clone());
        }
        let (p, host) = project_and_host(core, &self.project_id).ok_or("Unknown project")?;
        let c = Arc::new(DockerClient::new(dial_spec(&p, host.as_ref())?));
        let mut st = self.lock();
        Ok(st.client.get_or_insert(c).clone())
    }

    fn watch(self: &Arc<Self>, core: &Arc<Core>) {
        let mut st = self.lock();
        st.watchers += 1;
        if let Some(t) = st.close_timer.take() {
            t.abort();
        }
        if st.timer.is_none() {
            st.last_slow = 0;
            let (me, wcore) = (Arc::downgrade(self), Arc::downgrade(core));
            st.timer = spawn_task(async move {
                loop {
                    let (Some(m), Some(c)) = (me.upgrade(), wcore.upgrade()) else { return };
                    // Rounds run beside the timer, like setInterval: a stop does not cut one short.
                    tokio::spawn(async move { m.tick(&c, false).await });
                    tokio::time::sleep(Duration::from_millis(FAST_MS)).await;
                }
            });
        }
    }

    fn unwatch(self: &Arc<Self>) {
        let mut st = self.lock();
        st.watchers = st.watchers.saturating_sub(1);
        if st.watchers > 0 {
            return;
        }
        if let Some(t) = st.timer.take() {
            t.abort();
        }
        let me: Weak<ProjectDocker> = Arc::downgrade(self);
        st.close_timer = spawn_task(async move {
            tokio::time::sleep(Duration::from_millis(IDLE_CLOSE_MS)).await;
            if let Some(m) = me.upgrade() {
                m.lock().close_connections();
            }
        });
    }

    async fn tick(self: &Arc<Self>, core: &Arc<Core>, force_slow: bool) {
        {
            let mut st = self.lock();
            if st.busy {
                if force_slow {
                    st.last_slow = 0;
                }
                return;
            }
            st.busy = true;
        }
        let _guard = BusyGuard(self);
        let res: Result<(Arc<DockerClient>, Vec<Value>), String> = async {
            let c = self.client(core)?;
            let list = c.request("GET", "/containers/json?all=1", 30000).await?;
            let mut containers: Vec<Value> = list.as_array().map(|a| a.iter().map(container_info).collect()).unwrap_or_default();
            self.stats(&c, &mut containers).await;
            Ok((c, containers))
        }
        .await;
        match res {
            Ok((c, containers)) => {
                let snap = {
                    let mut st = self.lock();
                    st.snap = util::spread(&st.snap, &json!({"ok": true, "error": null, "loading": false, "containers": containers, "updatedAt": util::now_ms()}));
                    st.snap.clone()
                };
                emit(core, &self.project_id, snap);
                // system df can take seconds (it measures every volume): runs beside the 3-second rounds.
                let start = {
                    let mut st = self.lock();
                    if force_slow || util::now_ms() - st.last_slow > SLOW_MS {
                        if st.slow_busy {
                            if force_slow {
                                st.slow_again = true; // requested while one runs: run again right after it
                            }
                            false
                        } else {
                            st.last_slow = util::now_ms();
                            st.slow_busy = true;
                            true
                        }
                    } else {
                        false
                    }
                };
                if start {
                    let (me, core) = (self.clone(), core.clone());
                    tokio::spawn(async move {
                        if me.slow(&core, &c).await.is_ok() {
                            emit(&core, &me.project_id, me.snap());
                        }
                        let mut st = me.lock();
                        st.slow_busy = false;
                        if st.slow_again {
                            st.slow_again = false;
                            st.last_slow = 0;
                        }
                    });
                }
            }
            Err(e) => {
                let snap = {
                    let mut st = self.lock();
                    st.snap = util::spread(&st.snap, &json!({"ok": false, "loading": false, "error": e, "updatedAt": util::now_ms()}));
                    st.close_connections(); // a broken connection must not be reused
                    st.snap.clone()
                };
                emit(core, &self.project_id, snap);
            }
        }
    }

    async fn stats(&self, c: &Arc<DockerClient>, containers: &mut [Value]) {
        let running: Vec<(usize, String)> =
            containers.iter().enumerate().filter(|(_, x)| util::s(x, "state") == "running").map(|(i, x)| (i, util::s(x, "id").to_string())).collect();
        let seen: HashSet<String> = running.iter().map(|(_, id)| id.clone()).collect();
        let queue = Arc::new(Mutex::new(running.clone().into_iter()));
        let mut set = JoinSet::new();
        for _ in 0..running.len().min(4) {
            let (q, c) = (queue.clone(), c.clone());
            set.spawn(async move {
                let mut out = vec![];
                loop {
                    let next = q.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some((i, id)) = next else { break };
                    if let Ok(st) = c.request("GET", &format!("/containers/{id}/stats?stream=false&one-shot=true"), 10000).await {
                        out.push((i, id, st));
                    }
                }
                out
            });
        }
        let mut samples = vec![];
        while let Some(r) = set.join_next().await {
            samples.extend(r.unwrap_or_default());
        }
        let mut s = self.lock();
        for (i, id, st) in samples {
            let prev = s.prev_stats.insert(id, st.clone());
            let ct = &mut containers[i];
            let lim = util::get(util::get(&st, "memory_stats"), "limit");
            let pids = util::get(util::get(&st, "pids_stats"), "current");
            ct["cpu"] = cpu_percent(prev.as_ref(), Some(&st)).map(n).unwrap_or(Value::Null);
            ct["mem"] = mem_usage(&st).map(n).unwrap_or(Value::Null);
            ct["memLimit"] = if util::truthy(lim) { lim.clone() } else { Value::Null };
            ct["net"] = sum_net(&st);
            ct["blk"] = sum_blk(&st);
            ct["pids"] = if util::truthy(pids) { pids.clone() } else { Value::Null };
        }
        s.prev_stats.retain(|id, _| seen.contains(id));
    }

    async fn slow(&self, core: &Arc<Core>, c: &DockerClient) -> Result<(), String> {
        let (info, df) = tokio::join!(c.request("GET", "/info", 30000), c.request("GET", "/system/df", 60000));
        let info = engine_info(&info?);
        let df = disk_usage(&df.unwrap_or_else(|e| json!({"error": e})));
        let root = util::s(&info, "rootDir").to_string();
        {
            let mut st = self.lock();
            st.snap["info"] = info;
            st.snap["df"] = df;
        }
        let host = self.host_stats(core, &root).await;
        let mut st = self.lock();
        st.snap["host"] = host;
        st.snap["slowAt"] = json!(util::now_ms());
        Ok(())
    }

    /// Memory, load and the disk that holds Docker's data, read on the project machine (not for Windows-local Docker Desktop).
    async fn host_stats(&self, core: &Core, dir: &str) -> Value {
        let Some((p, host)) = project_and_host(core, &self.project_id) else { return Value::Null };
        if util::s(&p, "type") == "local" && IS_WIN {
            return Value::Null;
        }
        let Ok(spec) = build_remote_exec(&p, host.as_ref(), &host_stats_script(dir)) else { return Value::Null };
        let o = proc::run(&spec, None, 15000).await;
        let spawn_failed = o.code == -1 && o.out.is_empty() && o.err.starts_with(&format!("{}: ", spec.file));
        if o.timed_out || spawn_failed {
            return Value::Null;
        }
        parse_host_stats(&o.out)
    }

    /// One operation on a container, image or volume. item: {id, name, tags} (tags for images).
    async fn operate(&self, core: &Core, kind: &str, action: &str, item: &Value, opts: &Value) -> Result<Value, String> {
        let c = self.client(core)?;
        let id = enc(&util::js_string(util::get(item, "id")));
        let flag = |k: &str| if util::truthy(util::get(opts, k)) { 1 } else { 0 };
        if kind == "container" {
            let post = match action {
                "start" => Some("start"),
                "stop" => Some("stop?t=10"),
                "restart" => Some("restart?t=10"),
                "pause" => Some("pause"),
                "unpause" => Some("unpause"),
                "kill" => Some("kill"),
                _ => None,
            };
            if let Some(p) = post {
                return c.request("POST", &format!("/containers/{id}/{p}"), 60000).await;
            }
            if action == "remove" {
                return c.request("DELETE", &format!("/containers/{id}?force={}&v={}", flag("force"), flag("volumes")), 60000).await;
            }
        }
        if kind == "image" && action == "remove" {
            // An image with several tags can be removed by ID only with force; removing each tag removes it as well.
            let tags = util::get(item, "tags").as_array().cloned().unwrap_or_default();
            if !util::truthy(util::get(opts, "force")) && tags.len() > 1 {
                for t in &tags {
                    c.request("DELETE", &format!("/images/{}", enc(&util::js_string(t))), 120000).await?;
                }
                return Ok(Value::Null);
            }
            return c.request("DELETE", &format!("/images/{id}?force={}", flag("force")), 120000).await;
        }
        if kind == "volume" && action == "remove" {
            return c.request("DELETE", &format!("/volumes/{id}?force={}", flag("force")), 60000).await;
        }
        Err(format!("Unknown action: {action} {kind}"))
    }

    /// The same operation on several items (three at a time); one failure does not stop the others.
    async fn bulk(self: &Arc<Self>, core: &Arc<Core>, kind: &str, action: &str, items: Vec<Value>, opts: Value) -> Vec<Value> {
        let count = items.len();
        let queue = Arc::new(Mutex::new(items.into_iter().enumerate()));
        let mut set = JoinSet::new();
        for _ in 0..count.min(3) {
            let (q, me, core, kind, action, opts) = (queue.clone(), self.clone(), core.clone(), kind.to_string(), action.to_string(), opts.clone());
            set.spawn(async move {
                let mut out = vec![];
                loop {
                    let next = q.lock().unwrap_or_else(|e| e.into_inner()).next();
                    let Some((k, item)) = next else { break };
                    let r = me.operate(&core, &kind, &action, &item, &opts).await;
                    let mut m = Map::new();
                    for f in ["id", "name"] {
                        if let Some(v) = item.get(f) {
                            m.insert(f.into(), v.clone());
                        }
                    }
                    m.insert("ok".into(), json!(r.is_ok()));
                    if let Err(e) = r {
                        m.insert("error".into(), json!(e));
                    }
                    out.push((k, Value::Object(m)));
                }
                out
            });
        }
        let mut results = vec![Value::Null; count];
        while let Some(r) = set.join_next().await {
            for (k, v) in r.unwrap_or_default() {
                results[k] = v;
            }
        }
        self.refresh_soon(core, kind != "container" || action == "remove"); // removals change disk usage
        results
    }

    /// Remove what is not used: stopped containers, unused images (all, or only untagged), unused volumes.
    async fn prune(self: &Arc<Self>, core: &Arc<Core>, kind: &str, all: bool) -> Result<Value, String> {
        let c = self.client(core)?;
        let path = match kind {
            "container" => "/containers/prune".to_string(),
            "image" => format!("/images/prune?filters={}", enc(&json!({"dangling": [if all { "false" } else { "true" }]}).to_string())),
            "volume" => format!("/volumes/prune{}", if all { format!("?filters={}", enc(&json!({"all": ["true"]}).to_string())) } else { String::new() }),
            _ => return Err(format!("Unknown kind {kind}")),
        };
        let r = c.request("POST", &path, 300000).await?;
        self.refresh_soon(core, true);
        Ok(prune_result(&r))
    }

    /// Only while the Docker tab is open; slow = also disk usage, images and volumes.
    fn refresh_soon(self: &Arc<Self>, core: &Arc<Core>, slow: bool) {
        let (me, core) = (self.clone(), core.clone());
        spawn_task(async move {
            tokio::time::sleep(Duration::from_millis(300)).await;
            if me.lock().timer.is_some() {
                me.tick(&core, slow).await;
            }
        });
    }

    /// Inspect (TTY or multiplexed output) and the logs path.
    async fn logs_prepare(&self, core: &Core, container_id: &str, opts: &Value) -> Result<(Arc<DockerClient>, String, bool), String> {
        let c = self.client(core)?;
        let cid = enc(container_id);
        let inspect = c.request("GET", &format!("/containers/{cid}/json"), 30000).await?;
        let tty = util::truthy(util::get(util::get(&inspect, "Config"), "Tty"));
        let tail = opts.get("tail").map(util::js_string).unwrap_or_else(|| "500".into());
        let follow = opts.get("follow").map(util::truthy).unwrap_or(true);
        let ts = util::truthy(util::get(opts, "timestamps"));
        let q = format!(
            "stdout=1&stderr=1&follow={}&tail={}&timestamps={}",
            if follow { 1 } else { 0 },
            form_enc(&tail),
            if ts { 1 } else { 0 }
        );
        Ok((c, format!("/containers/{cid}/logs?{q}"), tty))
    }

    fn stop(&self) {
        let mut st = self.lock();
        if let Some(t) = st.timer.take() {
            t.abort();
        }
        if let Some(t) = st.close_timer.take() {
            t.abort();
        }
        st.close_connections();
    }
}

#[derive(Default)]
struct DockerManager {
    projects: Mutex<HashMap<String, Arc<ProjectDocker>>>,
    /// streamId -> stop handle
    log_streams: Mutex<HashMap<String, AbortHandle>>,
    seq: AtomicU64,
}

impl DockerManager {
    fn map(&self) -> MutexGuard<'_, HashMap<String, Arc<ProjectDocker>>> {
        self.projects.lock().unwrap_or_else(|e| e.into_inner())
    }
    fn streams(&self) -> MutexGuard<'_, HashMap<String, AbortHandle>> {
        self.log_streams.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn get(&self, core: &Core, project_id: &str) -> Result<Arc<ProjectDocker>, String> {
        let enabled = {
            let store = core.store();
            let p = store.get_project(project_id).ok_or("Unknown project")?;
            util::truthy(util::get(util::get(p, "docker"), "enabled"))
        };
        if !enabled {
            return Err("Docker is not enabled for this project".into());
        }
        Ok(self.map().entry(project_id.into()).or_insert_with(|| ProjectDocker::new(project_id)).clone())
    }

    async fn logs(self: &Arc<Self>, core: &Arc<Core>, project_id: &str, container_id: &str, opts: &Value) -> Result<String, String> {
        let id = format!("log{}", self.seq.fetch_add(1, Ordering::SeqCst) + 1);
        let (c, path, tty) = self.get(core, project_id)?.logs_prepare(core, container_id, opts).await?;
        let mut dec = FrameDecoder::default();
        let (c1, c2, id1, id2, me) = (core.clone(), core.clone(), id.clone(), id.clone(), Arc::downgrade(self));
        // Registered under the lock, so the end of a stream that fails at once finds its entry.
        let mut streams = self.streams();
        let stop = c.stream(
            &path,
            move |chunk| {
                let text = if tty { String::from_utf8_lossy(&chunk).into_owned() } else { dec.push(&chunk) };
                if !text.is_empty() {
                    c1.send("docker:logs", json!({"id": id1, "text": text}));
                }
            },
            move |err| {
                if let Some(m) = me.upgrade() {
                    m.streams().remove(&id2);
                }
                c2.send("docker:logs", json!({"id": id2, "end": true, "error": err}));
            },
        );
        streams.insert(id.clone(), stop);
        Ok(id)
    }

    fn stop_logs(&self, id: &str) {
        if let Some(s) = self.streams().remove(id) {
            s.abort();
        }
    }

    /// Project changed (Docker switched off, connection or CLI changed) or deleted.
    fn reset(&self, core: &Arc<Core>, project_id: &str, restart: bool) {
        let Some(d) = self.map().remove(project_id) else { return };
        d.stop();
        let watchers = d.lock().watchers;
        if restart && watchers > 0 {
            if let Ok(n) = self.get(core, project_id) {
                for _ in 0..watchers {
                    n.watch(core);
                }
            }
        }
    }

    fn shutdown(&self) {
        for (_, s) in self.streams().drain() {
            s.abort();
        }
        for d in self.map().values() {
            d.stop();
        }
    }
}

fn mgr(core: &Core) -> Arc<DockerManager> {
    core.ext(DockerManager::default)
}

fn project_name(core: &Core, id: &str) -> String {
    core.store().get_project(id).map(|p| util::js_string(util::get(p, "name"))).unwrap_or_default()
}

/// Audit detail of a bulk operation (None when nothing succeeded).
pub fn bulk_audit_detail(project_name: &str, results: &[Value], opts: &Value) -> Option<String> {
    let done: Vec<String> = results
        .iter()
        .filter(|r| util::truthy(util::get(r, "ok")))
        .map(|r| {
            let name = util::get(r, "name");
            if util::truthy(name) {
                util::js_string(name)
            } else {
                util::js_string(util::get(r, "id")).chars().take(12).collect()
            }
        })
        .collect();
    if done.is_empty() {
        return None;
    }
    let flags: Vec<&str> = opts.as_object().map(|m| m.iter().filter(|(_, v)| util::truthy(v)).map(|(k, _)| k.as_str()).collect()).unwrap_or_default();
    let flags = if flags.is_empty() { String::new() } else { format!(" ({})", flags.join(", ")) };
    Some(format!("{project_name}: {}{flags}", done.join(", ")))
}

/// Audit detail of a prune.
pub fn prune_audit_detail(project_name: &str, r: &Value, all: bool) -> String {
    let space = util::js_number(util::get(r, "space")).unwrap_or(0.0);
    format!(
        "{project_name}: {} removed, {} MB{}",
        util::js_string(util::get(r, "count")),
        (space / 1048576.0 + 0.5).floor(),
        if all { " (all unused)" } else { "" }
    )
}

static CONTAINER_NAME: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^[A-Za-z0-9][A-Za-z0-9_.-]*$").unwrap());

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    reg.sync("dockerWatch", |c, a| {
        let d = mgr(c).get(c, &a.str(0))?;
        d.watch(c);
        Ok(d.snap())
    });
    reg.sync("dockerUnwatch", |c, a| {
        let d = mgr(c).map().get(&a.str(0)).cloned();
        if let Some(d) = d {
            d.unwatch();
        }
        api::ok()
    });
    reg.r#async("dockerRefresh", |c, a| async move {
        let d = mgr(&c).get(&c, &a.str(0))?;
        d.tick(&c, true).await;
        api::ok()
    });
    // kind: container | image | volume; items: [{id, name, tags}]; returns one result per item.
    reg.r#async("dockerBulk", |c, a| async move {
        let (pid, kind, action) = (a.str(0), a.str(1), a.str(2));
        let items = a.get(3).as_array().cloned().unwrap_or_default();
        let opts = a.obj(4);
        let d = mgr(&c).get(&c, &pid)?;
        let results = d.bulk(&c, &kind, &action, items, opts.clone()).await;
        if let Some(detail) = bulk_audit_detail(&project_name(&c, &pid), &results, &opts) {
            c.audit("app", &format!("docker.{kind}.{action}"), detail);
        }
        Ok(Value::Array(results))
    });
    reg.r#async("dockerPrune", |c, a| async move {
        let (pid, kind) = (a.str(0), a.str(1));
        let all = util::truthy(util::get(&a.obj(2), "all"));
        let d = mgr(&c).get(&c, &pid)?;
        let r = d.prune(&c, &kind, all).await?;
        c.audit("app", &format!("docker.{kind}.prune"), prune_audit_detail(&project_name(&c, &pid), &r, all));
        Ok(r)
    });
    reg.r#async("dockerLogs", |c, a| async move {
        let id = mgr(&c).logs(&c, &a.str(0), &a.str(1), &a.obj(2)).await?;
        Ok(json!(id))
    });
    reg.sync("dockerLogsStop", |c, a| {
        mgr(c).stop_logs(&a.str(0));
        api::ok()
    });
    reg.blocking("dockerShell", |c, a| {
        let (pid, container) = (a.str(0), a.str(1));
        let p = c.store().get_project(&pid).cloned().ok_or("Unknown project")?;
        if !CONTAINER_NAME.is_match(&container) {
            return Err("Invalid container name".into());
        }
        let opts = json!({"name": format!("sh-{container}"), "command": exec_command(&p, &container)});
        Ok(sessions::manager(c).open(c, &pid, &opts)?.info())
    });
    core.on("docker:reset", |c, p| mgr(c).reset(c, &util::js_string(p), true));
    // A deleted project must not be re-created by the reset that follows.
    core.on("project:deleting", |c, p| mgr(c).reset(c, &util::js_string(p), false));
    core.on("shutdown", |c, _| mgr(c).shutdown());
}

#[cfg(test)]
mod tests;

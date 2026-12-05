//! Federated Remote TermClaw client: connects to one or more remote TermClaw Web UI servers
//! (`POST /api` + SSE `GET /events`), exposes only the user-selected remote projects in the local
//! TermClaw UI, and proxies API calls & live events transparently using `rem~<remoteId>~<innerId>` IDs.
use base64::Engine;
use futures::future::BoxFuture;
use futures::StreamExt;
use serde_json::{json, Map, Value};
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use termclaw_core::api::{self, ApiResult, Registry};
use termclaw_core::core::Core;
use termclaw_core::util::{self, get, s, truthy};
use tokio::sync::watch;

pub const PREFIX: &str = "rem~";
const MAX_XFER_BYTES: u64 = 7 * 1024 * 1024;

/// Namespaces a remote project / session / stream ID for the local TermClaw.
pub fn make_id(remote_id: &str, inner_id: &str) -> String {
    format!("{PREFIX}{remote_id}~{inner_id}")
}

/// Parses `rem~<remoteId>~<innerId>` into `(remote_id, inner_id)`.
pub fn parse_id(id: &str) -> Option<(&str, &str)> {
    let rest = id.strip_prefix(PREFIX)?;
    let (rid, inner) = rest.split_once('~')?;
    if rid.is_empty() || inner.is_empty() {
        return None;
    }
    Some((rid, inner))
}

/// Parses a file browser ref: `rem~<remoteId>~<projectId>`, `rem~<remoteId>~<projectId>@<hostId>`,
/// or `rem~<remoteId>~<projectId>@vol:<volume>`.
pub fn parse_file_ref(r: &str) -> Option<(String, String)> {
    let (head, tail) = match r.find('@') {
        Some(i) => (&r[..i], Some(&r[i + 1..])),
        None => (r, None),
    };
    let (rid, pid) = parse_id(head)?;
    let inner = match tail {
        Some(t) => format!("{pid}@{t}"),
        None => pid.to_string(),
    };
    Some((rid.to_string(), inner))
}

/// Validates and normalizes a remote TermClaw base URL.
pub fn normalize_url(raw: &str) -> Result<String, String> {
    let u = raw.trim().trim_end_matches('/').to_string();
    if !(u.starts_with("http://") || u.starts_with("https://")) {
        return Err("Remote URL must start with http:// or https://".into());
    }
    let after = u.split_once("://").map(|(_, r)| r).unwrap_or("");
    if after.is_empty() || after.starts_with('/') {
        return Err("Remote URL is missing a host".into());
    }
    Ok(u)
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("termclaw-remotes")
            .enable_all()
            .build()
            .expect("remotes runtime")
    })
}

fn build_client(insecure_tls: bool, timeout: Option<Duration>) -> Result<reqwest::Client, String> {
    let mut b = reqwest::Client::builder()
        .danger_accept_invalid_certs(insecure_tls)
        .connect_timeout(Duration::from_secs(10));
    if let Some(t) = timeout {
        b = b.timeout(t);
    }
    b.build().map_err(|e| format!("HTTP client error: {e}"))
}

/// Calls a single API method on a remote TermClaw server (`POST /api`).
pub async fn remote_api_call(
    client: &reqwest::Client,
    base_url: &str,
    token: &str,
    method: &str,
    args: Vec<Value>,
) -> Result<Value, String> {
    let url = format!("{}/api", base_url.trim_end_matches('/'));
    let resp = client
        .post(&url)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(json!({ "method": method, "args": args }).to_string())
        .send()
        .await
        .map_err(|e| format!("Remote connection failed: {e}"))?;
    let status = resp.status();
    let text = resp.text().await.map_err(|e| format!("Remote read failed: {e}"))?;
    let parsed: Value = serde_json::from_str(&text).unwrap_or(Value::Null);
    if status == reqwest::StatusCode::UNAUTHORIZED {
        let msg = parsed.get("error").and_then(Value::as_str).unwrap_or("Authentication failed — check the access token");
        return Err(msg.to_string());
    }
    if !status.is_success() {
        let msg = parsed
            .get("error")
            .and_then(Value::as_str)
            .map(str::to_string)
            .unwrap_or_else(|| format!("Remote HTTP {}", status.as_u16()));
        return Err(msg);
    }
    if let Some(err) = parsed.get("error").and_then(Value::as_str) {
        return Err(err.to_string());
    }
    Ok(parsed.get("result").cloned().unwrap_or(Value::Null))
}

#[derive(Clone, Debug)]
struct PeerRuntime {
    status: String,
    error: String,
    version: String,
    platform: String,
    scoped: bool,
    allow_edit_project: bool,
    available_projects: Vec<Value>,
    hosts: Vec<Value>,
    /// Raw remote session ID -> raw remote session info.
    sessions: HashMap<String, Value>,
    /// Raw remote project ID -> forward status.
    forwards: Map<String, Value>,
    cancel: Option<watch::Sender<bool>>,
}

impl Default for PeerRuntime {
    fn default() -> Self {
        PeerRuntime {
            status: "disconnected".into(),
            error: String::new(),
            version: String::new(),
            platform: String::new(),
            scoped: false,
            allow_edit_project: false,
            available_projects: vec![],
            hosts: vec![],
            sessions: HashMap::new(),
            forwards: Map::new(),
            cancel: None,
        }
    }
}

#[derive(Default)]
pub struct RemoteManager {
    peers: Mutex<HashMap<String, PeerRuntime>>,
}

fn mgr(core: &Core) -> Arc<RemoteManager> {
    core.ext(RemoteManager::default)
}

fn selected_set(cfg: &Value) -> HashSet<String> {
    get(cfg, "selectedProjects")
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .collect()
}

fn rewrite_session(remote_id: &str, remote_name: &str, raw: &Value, hydrate: bool) -> Value {
    let mut out = raw.as_object().cloned().unwrap_or_default();
    let raw_id = s(raw, "id");
    let raw_pid = s(raw, "projectId");
    if !raw_id.is_empty() {
        out.insert("id".into(), json!(make_id(remote_id, raw_id)));
    }
    if !raw_pid.is_empty() {
        out.insert("projectId".into(), json!(make_id(remote_id, raw_pid)));
    }
    out.insert("_remoteId".into(), json!(remote_id));
    out.insert("_remoteName".into(), json!(remote_name));
    if hydrate {
        out.insert("_hydrate".into(), json!(true));
    }
    Value::Object(out)
}

fn project_with_local_meta(cfg: &Value, rt: &PeerRuntime, raw_proj: &Value) -> Value {
    let rid = s(cfg, "id");
    let rname = s(cfg, "name");
    let raw_pid = s(raw_proj, "id");
    let mut out = raw_proj.as_object().cloned().unwrap_or_default();
    out.insert("id".into(), json!(make_id(rid, raw_pid)));
    out.insert("_remoteId".into(), json!(rid));
    out.insert("_remoteName".into(), json!(rname));
    out.insert("_remoteRawId".into(), json!(raw_pid));
    out.insert("_remotePlatform".into(), json!(rt.platform));
    out.insert("_remoteAllowEdit".into(), json!(rt.allow_edit_project));
    // Keep layout local per remote project so local/remote UIs do not fight over active tab or tiles mode.
    let default_layout = json!({ "mode": "tabs", "active": null, "openTools": [] });
    let local_layout = cfg
        .get("layouts")
        .and_then(|l| l.get(raw_pid))
        .filter(|v| v.is_object())
        .map(|v| util::spread(&default_layout, v))
        .unwrap_or(default_layout);
    out.insert("layout".into(), local_layout);
    Value::Object(out)
}

impl RemoteManager {
    /// Snapshot of all configured remotes for `getState().remotes` and `remotes:changed`.
    pub fn snapshot(&self, core: &Core) -> Value {
        let cfgs = core.store().remotes().clone();
        let peers = self.peers.lock().unwrap();
        let out: Vec<Value> = cfgs
            .into_iter()
            .map(|cfg| {
                let rid = s(&cfg, "id").to_string();
                let rt = peers.get(&rid).cloned().unwrap_or_default();
                let sel = selected_set(&cfg);
                let has_token = !core.remote_token(&rid).is_empty();
                let projects: Vec<Value> = rt
                    .available_projects
                    .iter()
                    .filter(|p| sel.contains(s(p, "id")))
                    .map(|p| project_with_local_meta(&cfg, &rt, p))
                    .collect();
                let available: Vec<Value> = rt
                    .available_projects
                    .iter()
                    .map(|p| {
                        let pid = s(p, "id");
                        let hid = s(p, "hostId");
                        let host_name = if hid.is_empty() {
                            String::new()
                        } else {
                            rt.hosts
                                .iter()
                                .find(|h| s(h, "id") == hid)
                                .map(|h| s(h, "name").to_string())
                                .unwrap_or_default()
                        };
                        json!({
                            "id": pid,
                            "name": s(p, "name"),
                            "type": s(p, "type"),
                            "directory": s(p, "directory"),
                            "host": if !host_name.is_empty() { host_name } else { s(p, "host").to_string() },
                            "selected": sel.contains(pid),
                        })
                    })
                    .collect();
                let mut forwards = Map::new();
                for (raw_pid, v) in &rt.forwards {
                    if sel.contains(raw_pid) {
                        forwards.insert(make_id(&rid, raw_pid), v.clone());
                    }
                }
                json!({
                    "id": rid,
                    "name": s(&cfg, "name"),
                    "url": s(&cfg, "url"),
                    "enabled": truthy(get(&cfg, "enabled")),
                    "insecureTls": truthy(get(&cfg, "insecureTls")),
                    "hasToken": has_token,
                    "selectedProjects": get(&cfg, "selectedProjects"),
                    "status": if truthy(get(&cfg, "enabled")) { rt.status } else { "disconnected".into() },
                    "error": rt.error,
                    "version": rt.version,
                    "platform": rt.platform,
                    "scoped": rt.scoped,
                    "allowEditProject": rt.allow_edit_project,
                    "availableProjects": available,
                    "projects": projects,
                    "hosts": rt.hosts,
                    "forwards": Value::Object(forwards),
                })
            })
            .collect();
        Value::Array(out)
    }

    /// All currently visible remote sessions (for selected projects), with namespaced IDs.
    pub fn visible_sessions(&self, core: &Core) -> Vec<Value> {
        let cfgs = core.store().remotes().clone();
        let peers = self.peers.lock().unwrap();
        let mut out = vec![];
        for cfg in cfgs {
            if !truthy(get(&cfg, "enabled")) {
                continue;
            }
            let rid = s(&cfg, "id");
            let rname = s(&cfg, "name");
            let sel = selected_set(&cfg);
            if let Some(rt) = peers.get(rid) {
                for raw in rt.sessions.values() {
                    if sel.contains(s(raw, "projectId")) {
                        out.push(rewrite_session(rid, rname, raw, false));
                    }
                }
            }
        }
        out
    }

    fn emit_changed(&self, core: &Core) {
        core.send("remotes:changed", self.snapshot(core));
    }

    /// Stops a single peer worker and closes its visible remote sessions in the local renderer.
    pub fn stop_peer(&self, core: &Core, remote_id: &str) {
        let removed_sessions: Vec<(String, String)> = {
            let mut peers = self.peers.lock().unwrap();
            if let Some(rt) = peers.get_mut(remote_id) {
                if let Some(tx) = rt.cancel.take() {
                    let _ = tx.send(true);
                }
                rt.status = "disconnected".into();
                rt.error.clear();
                let list = rt
                    .sessions
                    .drain()
                    .map(|(sid, s)| (sid, util::s(&s, "projectId").to_string()))
                    .collect();
                rt.available_projects.clear();
                rt.hosts.clear();
                rt.forwards.clear();
                list
            } else {
                vec![]
            }
        };
        for (raw_sid, raw_pid) in removed_sessions {
            core.send(
                "session:closed",
                json!({ "id": make_id(remote_id, &raw_sid), "projectId": make_id(remote_id, &raw_pid) }),
            );
        }
        self.emit_changed(core);
    }

    /// Starts (or restarts) the connection worker for one remote if enabled.
    pub fn start_peer(&self, core: &Arc<Core>, remote_id: &str) {
        self.stop_peer(core, remote_id);
        let cfg = match core.store().get_remote(remote_id).cloned() {
            Some(c) => c,
            None => return,
        };
        if !truthy(get(&cfg, "enabled")) {
            return;
        }
        let url = s(&cfg, "url").to_string();
        let token = core.remote_token(remote_id);
        if url.is_empty() || token.is_empty() {
            {
                let mut peers = self.peers.lock().unwrap();
                let rt = peers.entry(remote_id.to_string()).or_default();
                rt.status = "error".into();
                rt.error = if url.is_empty() { "Missing remote URL".into() } else { "Missing access token".into() };
            }
            self.emit_changed(core);
            return;
        }
        let (tx, rx) = watch::channel(false);
        {
            let mut peers = self.peers.lock().unwrap();
            let rt = peers.entry(remote_id.to_string()).or_default();
            rt.cancel = Some(tx);
            rt.status = "connecting".into();
            rt.error.clear();
        }
        self.emit_changed(core);
        let core2 = core.clone();
        let rid = remote_id.to_string();
        runtime().spawn(async move {
            run_peer_loop(core2, rid, rx).await;
        });
    }

    pub fn start_all(&self, core: &Arc<Core>) {
        let ids: Vec<String> = core.store().remotes().iter().map(|r| s(r, "id").to_string()).collect();
        for id in ids {
            self.start_peer(core, &id);
        }
    }

    pub fn stop_all(&self, core: &Core) {
        let ids: Vec<String> = self.peers.lock().unwrap().keys().cloned().collect();
        for id in ids {
            self.stop_peer(core, &id);
        }
    }

    /// Looks up connection details `(base_url, token, insecure_tls, name)` for proxying an API call.
    fn conn_info(&self, core: &Core, remote_id: &str) -> Result<(String, String, bool, String), String> {
        let cfg = core
            .store()
            .get_remote(remote_id)
            .cloned()
            .ok_or_else(|| format!("Unknown remote {remote_id}"))?;
        if !truthy(get(&cfg, "enabled")) {
            return Err("Remote TermClaw is disconnected".into());
        }
        let url = s(&cfg, "url").to_string();
        let token = core.remote_token(remote_id);
        if url.is_empty() || token.is_empty() {
            return Err("Remote connection is missing URL or access token".into());
        }
        Ok((url, token, truthy(get(&cfg, "insecureTls")), s(&cfg, "name").to_string()))
    }
}

async fn run_peer_loop(core: Arc<Core>, remote_id: String, mut cancel: watch::Receiver<bool>) {
    let m = mgr(&core);
    let mut backoff_secs = 2u64;
    let mut ever_connected = false;
    loop {
        if *cancel.borrow() {
            return;
        }
        let Some(cfg) = core.store().get_remote(&remote_id).cloned() else {
            return;
        };
        if !truthy(get(&cfg, "enabled")) {
            return;
        }
        let base_url = s(&cfg, "url").to_string();
        let insecure = truthy(get(&cfg, "insecureTls"));
        let token = core.remote_token(&remote_id);
        if base_url.is_empty() || token.is_empty() {
            {
                let mut peers = m.peers.lock().unwrap();
                if let Some(rt) = peers.get_mut(&remote_id) {
                    rt.status = "error".into();
                    rt.error = "Missing URL or access token".into();
                }
            }
            m.emit_changed(&core);
            return;
        }

        {
            let mut peers = m.peers.lock().unwrap();
            if let Some(rt) = peers.get_mut(&remote_id) {
                rt.status = if ever_connected { "reconnecting".into() } else { "connecting".into() };
            }
        }
        m.emit_changed(&core);

        let api_client = match build_client(insecure, Some(Duration::from_secs(20))) {
            Ok(c) => c,
            Err(e) => {
                set_peer_error(&core, &m, &remote_id, e);
                return;
            }
        };

        let catalog = tokio::select! {
            _ = cancel.wait_for(|v| *v) => return,
            res = remote_api_call(&api_client, &base_url, &token, "remoteCatalog", vec![]) => res,
        };

        match catalog {
            Ok(cat) => {
                ever_connected = true;
                backoff_secs = 2;
                apply_catalog(&core, &m, &remote_id, cat);
            }
            Err(e) => {
                set_peer_error(&core, &m, &remote_id, e);
                if sleep_or_cancel(&mut cancel, Duration::from_secs(backoff_secs)).await {
                    return;
                }
                backoff_secs = (backoff_secs * 2).min(15);
                continue;
            }
        }

        // Now connect to SSE `/events` (no overall timeout; server sends keepalive pings every 25s).
        let sse_client = match build_client(insecure, None) {
            Ok(c) => c,
            Err(e) => {
                set_peer_error(&core, &m, &remote_id, e);
                return;
            }
        };
        let events_url = format!("{}/events", base_url.trim_end_matches('/'));
        let resp = tokio::select! {
            _ = cancel.wait_for(|v| *v) => return,
            r = sse_client.get(&events_url).header("authorization", format!("Bearer {token}")).header("accept", "text/event-stream").send() => r,
        };

        match resp {
            Ok(r) if r.status().is_success() => {
                let mut stream = r.bytes_stream();
                let mut buf = String::new();
                let mut data_lines: Vec<String> = Vec::new();
                loop {
                    let chunk = tokio::select! {
                        _ = cancel.wait_for(|v| *v) => return,
                        c = stream.next() => c,
                    };
                    let Some(chunk) = chunk else {
                        break;
                    };
                    let Ok(bytes) = chunk else {
                        break;
                    };
                    buf.push_str(&String::from_utf8_lossy(&bytes));
                    while let Some(pos) = buf.find('\n') {
                        let line = buf[..pos].trim_end_matches('\r').to_string();
                        buf.drain(..=pos);
                        if line.is_empty() {
                            if !data_lines.is_empty() {
                                let raw_json = data_lines.join("\n");
                                data_lines.clear();
                                if let Ok(ev) = serde_json::from_str::<Value>(&raw_json) {
                                    handle_remote_event(&core, &m, &remote_id, ev);
                                }
                            }
                        } else if let Some(d) = line.strip_prefix("data:") {
                            data_lines.push(d.strip_prefix(' ').unwrap_or(d).to_string());
                        }
                    }
                }
            }
            Ok(r) => {
                let code = r.status().as_u16();
                let msg = if code == 401 {
                    "Authentication failed — check the access token".into()
                } else {
                    format!("Event stream HTTP {code}")
                };
                set_peer_error(&core, &m, &remote_id, msg);
            }
            Err(e) => {
                set_peer_error(&core, &m, &remote_id, format!("Event stream error: {e}"));
            }
        }

        if *cancel.borrow() {
            return;
        }
        {
            let mut peers = m.peers.lock().unwrap();
            if let Some(rt) = peers.get_mut(&remote_id) {
                if rt.status == "connected" {
                    rt.status = "reconnecting".into();
                }
            }
        }
        m.emit_changed(&core);
        if sleep_or_cancel(&mut cancel, Duration::from_secs(backoff_secs)).await {
            return;
        }
        backoff_secs = (backoff_secs * 2).min(15);
    }
}

async fn sleep_or_cancel(cancel: &mut watch::Receiver<bool>, d: Duration) -> bool {
    tokio::select! {
        _ = cancel.wait_for(|v| *v) => true,
        _ = tokio::time::sleep(d) => false,
    }
}

fn set_peer_error(core: &Core, m: &RemoteManager, remote_id: &str, err: String) {
    {
        let mut peers = m.peers.lock().unwrap();
        if let Some(rt) = peers.get_mut(remote_id) {
            rt.status = "error".into();
            rt.error = err;
        }
    }
    m.emit_changed(core);
}

fn apply_catalog(core: &Core, m: &RemoteManager, remote_id: &str, cat: Value) {
    let Some(cfg) = core.store().get_remote(remote_id).cloned() else {
        return;
    };
    let rname = s(&cfg, "name").to_string();
    let sel = selected_set(&cfg);

    let new_projects: Vec<Value> = cat["projects"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .into_iter()
        .filter(|p| !s(p, "id").starts_with(PREFIX))
        .collect();
    let new_hosts = cat["hosts"].as_array().cloned().unwrap_or_default();
    let new_forwards = cat["forwards"].as_object().cloned().unwrap_or_default();
    let incoming_sessions: Vec<Value> = cat["sessions"].as_array().cloned().unwrap_or_default();

    let (removed, opened, updated) = {
        let mut peers = m.peers.lock().unwrap();
        let rt = peers.entry(remote_id.to_string()).or_default();
        rt.status = "connected".into();
        rt.error.clear();
        rt.version = s(&cat, "version").to_string();
        rt.platform = s(&cat, "platform").to_string();
        rt.scoped = truthy(get(&cat, "scoped"));
        rt.allow_edit_project = cat.get("allowEditProject").map(truthy).unwrap_or(!rt.scoped);
        rt.available_projects = new_projects;
        rt.hosts = new_hosts;
        rt.forwards = new_forwards;

        let prev_sessions = std::mem::take(&mut rt.sessions);
        let mut opened = vec![];
        let mut updated = vec![];
        let mut next_ids = HashSet::new();
        for sess in incoming_sessions {
            let raw_sid = s(&sess, "id").to_string();
            let raw_pid = s(&sess, "projectId").to_string();
            if raw_sid.is_empty() || raw_sid.starts_with(PREFIX) {
                continue;
            }
            next_ids.insert(raw_sid.clone());
            let visible = sel.contains(&raw_pid);
            let existed = prev_sessions.contains_key(&raw_sid);
            rt.sessions.insert(raw_sid, sess.clone());
            if visible {
                if existed {
                    updated.push(rewrite_session(remote_id, &rname, &sess, false));
                } else {
                    opened.push(rewrite_session(remote_id, &rname, &sess, true));
                }
            }
        }
        let mut removed = vec![];
        for (old_sid, old_s) in prev_sessions {
            if !next_ids.contains(&old_sid) && sel.contains(s(&old_s, "projectId")) {
                removed.push((old_sid, s(&old_s, "projectId").to_string()));
            }
        }
        (removed, opened, updated)
    };

    for (raw_sid, raw_pid) in removed {
        core.send(
            "session:closed",
            json!({ "id": make_id(remote_id, &raw_sid), "projectId": make_id(remote_id, &raw_pid) }),
        );
    }
    for info in opened {
        core.send("session:opened", info);
    }
    for info in updated {
        core.send("session:updated", info);
    }
    m.emit_changed(core);
}

fn handle_remote_event(core: &Core, m: &RemoteManager, remote_id: &str, ev: Value) {
    let channel = s(&ev, "channel").to_string();
    let payload = ev.get("payload").cloned().unwrap_or(Value::Null);
    let Some(cfg) = core.store().get_remote(remote_id).cloned() else {
        return;
    };
    let rname = s(&cfg, "name").to_string();
    let sel = selected_set(&cfg);

    match channel.as_str() {
        "session:opened" => {
            let raw_sid = s(&payload, "id").to_string();
            let raw_pid = s(&payload, "projectId").to_string();
            if raw_sid.is_empty() || raw_sid.starts_with(PREFIX) {
                return;
            }
            {
                let mut peers = m.peers.lock().unwrap();
                if let Some(rt) = peers.get_mut(remote_id) {
                    rt.sessions.insert(raw_sid, payload.clone());
                }
            }
            if sel.contains(&raw_pid) {
                core.send("session:opened", rewrite_session(remote_id, &rname, &payload, false));
            }
        }
        "session:updated" => {
            let raw_sid = s(&payload, "id").to_string();
            let raw_pid = s(&payload, "projectId").to_string();
            if raw_sid.is_empty() || raw_sid.starts_with(PREFIX) {
                return;
            }
            {
                let mut peers = m.peers.lock().unwrap();
                if let Some(rt) = peers.get_mut(remote_id) {
                    rt.sessions.insert(raw_sid, payload.clone());
                }
            }
            if sel.contains(&raw_pid) {
                core.send("session:updated", rewrite_session(remote_id, &rname, &payload, false));
            }
        }
        "session:closed" => {
            let raw_sid = s(&payload, "id").to_string();
            let mut raw_pid = s(&payload, "projectId").to_string();
            if raw_sid.is_empty() {
                return;
            }
            {
                let mut peers = m.peers.lock().unwrap();
                if let Some(rt) = peers.get_mut(remote_id) {
                    if let Some(old) = rt.sessions.remove(&raw_sid) {
                        if raw_pid.is_empty() {
                            raw_pid = s(&old, "projectId").to_string();
                        }
                    }
                }
            }
            if sel.contains(&raw_pid) {
                core.send(
                    "session:closed",
                    json!({ "id": make_id(remote_id, &raw_sid), "projectId": make_id(remote_id, &raw_pid) }),
                );
            }
        }
        "session:data"
        | "session:status"
        | "agent:messages"
        | "agent:live"
        | "agent:permission"
        | "agent:question"
        | "agent:log" => {
            let raw_sid = s(&payload, "id").to_string();
            if raw_sid.is_empty() {
                return;
            }
            let visible = {
                let mut peers = m.peers.lock().unwrap();
                peers.get_mut(remote_id).is_some_and(|rt| {
                    if let Some(sess) = rt.sessions.get_mut(&raw_sid) {
                        if channel == "session:status" {
                            if let Some(st) = payload.get("status") {
                                sess["status"] = st.clone();
                            }
                            if let Some(ts) = payload.get("lastOutputAt") {
                                sess["lastOutputAt"] = ts.clone();
                            }
                        }
                        sel.contains(s(sess, "projectId"))
                    } else {
                        false
                    }
                })
            };
            if visible {
                let mut p = payload.as_object().cloned().unwrap_or_default();
                p.insert("id".into(), json!(make_id(remote_id, &raw_sid)));
                core.send(&channel, Value::Object(p));
            }
        }
        "sessions:reordered" => {
            let raw_pid = s(&payload, "projectId");
            if !sel.contains(raw_pid) {
                return;
            }
            let ids: Vec<Value> = payload["ids"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .map(|id| json!(make_id(remote_id, id)))
                .collect();
            core.send("sessions:reordered", json!({ "projectId": make_id(remote_id, raw_pid), "ids": ids }));
        }
        "docker:update" | "monitor:update" => {
            let raw_pid = s(&payload, "projectId");
            if !sel.contains(raw_pid) {
                return;
            }
            let mut p = payload.as_object().cloned().unwrap_or_default();
            p.insert("projectId".into(), json!(make_id(remote_id, raw_pid)));
            core.send(&channel, Value::Object(p));
        }
        "docker:logs" => {
            let raw_id = s(&payload, "id");
            if raw_id.is_empty() {
                return;
            }
            let mut p = payload.as_object().cloned().unwrap_or_default();
            p.insert("id".into(), json!(make_id(remote_id, raw_id)));
            core.send("docker:logs", Value::Object(p));
        }
        "forwards:status" => {
            if let Some(obj) = payload.as_object() {
                let mut peers = m.peers.lock().unwrap();
                if let Some(rt) = peers.get_mut(remote_id) {
                    rt.forwards = obj.clone();
                }
            }
            m.emit_changed(core);
        }
        "config:changed" => {
            let mut changed = false;
            let mut removed_sessions = vec![];
            {
                let mut peers = m.peers.lock().unwrap();
                if let Some(rt) = peers.get_mut(remote_id) {
                    if let Some(ps) = payload.get("projects").and_then(Value::as_array) {
                        let filtered: Vec<Value> = ps.iter().filter(|p| !s(p, "id").starts_with(PREFIX)).cloned().collect();
                        let valid_pids: HashSet<String> = filtered.iter().map(|p| s(p, "id").to_string()).collect();
                        rt.available_projects = filtered;
                        // Close any sessions whose project was deleted or unshared on the remote.
                        let stale: Vec<(String, String)> = rt
                            .sessions
                            .iter()
                            .filter(|(_, s)| !valid_pids.contains(util::s(s, "projectId")))
                            .map(|(sid, s)| (sid.clone(), util::s(s, "projectId").to_string()))
                            .collect();
                        for (sid, pid) in stale {
                            rt.sessions.remove(&sid);
                            if sel.contains(&pid) {
                                removed_sessions.push((sid, pid));
                            }
                        }
                        changed = true;
                    }
                    if let Some(hs) = payload.get("hosts").and_then(Value::as_array) {
                        rt.hosts = hs.clone();
                        changed = true;
                    }
                    if let Some(ed) = payload.get("allowEditProject") {
                        rt.allow_edit_project = truthy(ed);
                        changed = true;
                    }
                }
            }
            for (raw_sid, raw_pid) in removed_sessions {
                core.send(
                    "session:closed",
                    json!({ "id": make_id(remote_id, &raw_sid), "projectId": make_id(remote_id, &raw_pid) }),
                );
            }
            if changed {
                m.emit_changed(core);
            }
        }
        _ => {}
    }
}

// ---------------------------------------------------------------------------------------------
// API Proxy Interceptor

fn parse_tmux_arg(arg: &Value) -> Option<(String, Value)> {
    match arg {
        Value::String(s) => {
            let (rid, pid) = parse_id(s)?;
            Some((rid.to_string(), json!(pid)))
        }
        Value::Object(m) => {
            let (rid, pid) = parse_id(m.get("projectId")?.as_str()?)?;
            let mut next = m.clone();
            next.insert("projectId".into(), json!(pid));
            Some((rid.to_string(), Value::Object(next)))
        }
        _ => None,
    }
}

fn rewrite_tmux_list_result(remote_id: &str, mut val: Value) -> Value {
    if let Some(arr) = val.get_mut("sessions").and_then(Value::as_array_mut) {
        for item in arr {
            if let Some(sid) = item.get("openSessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                item["openSessionId"] = json!(make_id(remote_id, sid));
            }
        }
    }
    val
}

fn emit_progress(core: &Core, job_id: &Value, done: u64, total: u64) {
    if truthy(job_id) {
        core.send("files:progress", json!({ "jobId": job_id, "done": done, "total": total }));
    }
}

fn join_remote_path(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        return name.to_string();
    }
    let is_win = dir.contains('\\') && !dir.starts_with('/');
    if is_win {
        format!("{}\\{}", dir.trim_end_matches('\\'), name)
    } else {
        format!("{}/{}", dir.trim_end_matches('/'), name)
    }
}

struct LocalFileEntry {
    path: std::path::PathBuf,
    rel: Vec<String>,
    is_dir: bool,
    size: u64,
}

fn collect_local_files(paths: &[String]) -> Result<Vec<LocalFileEntry>, String> {
    let mut out = vec![];
    fn walk(p: &Path, rel: Vec<String>, out: &mut Vec<LocalFileEntry>) -> Result<(), String> {
        let meta = std::fs::metadata(p).map_err(|e| format!("{}: {e}", p.display()))?;
        if meta.is_dir() {
            out.push(LocalFileEntry { path: p.to_path_buf(), rel: rel.clone(), is_dir: true, size: 0 });
            for entry in std::fs::read_dir(p).map_err(|e| format!("{}: {e}", p.display()))? {
                let entry = entry.map_err(|e| e.to_string())?;
                let name = entry.file_name().to_string_lossy().into_owned();
                let mut child_rel = rel.clone();
                child_rel.push(name);
                walk(&entry.path(), child_rel, out)?;
            }
        } else {
            if meta.len() > MAX_XFER_BYTES {
                return Err(format!(
                    "{} is too large for remote upload ({} bytes, limit {} bytes)",
                    p.display(),
                    meta.len(),
                    MAX_XFER_BYTES
                ));
            }
            out.push(LocalFileEntry { path: p.to_path_buf(), rel, is_dir: false, size: meta.len() });
        }
        Ok(())
    }
    for raw in paths {
        let p = Path::new(raw);
        let name = p
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .filter(|n| !n.is_empty())
            .ok_or_else(|| format!("Invalid path: {raw}"))?;
        walk(p, vec![name], &mut out)?;
    }
    Ok(out)
}

async fn proxy_files_upload(
    core: Arc<Core>,
    remote_id: String,
    raw_ref: String,
    local_paths: Vec<String>,
    dir: String,
    job_id: Value,
) -> ApiResult {
    let (url, token, insecure, rname) = mgr(&core).conn_info(&core, &remote_id)?;
    let entries = tokio::task::spawn_blocking(move || collect_local_files(&local_paths))
        .await
        .map_err(|e| e.to_string())??;
    let total: u64 = entries.iter().filter(|e| !e.is_dir).map(|e| e.size).sum();
    let client = build_client(insecure, Some(Duration::from_secs(120)))?;
    let mut done: u64 = 0;
    let mut count = 0usize;
    emit_progress(&core, &job_id, 0, total);
    for entry in entries {
        let mut target_dir = dir.clone();
        for seg in &entry.rel[..entry.rel.len().saturating_sub(1)] {
            target_dir = join_remote_path(&target_dir, seg);
        }
        let name = entry.rel.last().cloned().unwrap_or_default();
        if entry.is_dir {
            let _ = remote_api_call(&client, &url, &token, "filesMkdir", vec![json!(raw_ref), json!(target_dir), json!(name)]).await;
        } else {
            let bytes = tokio::fs::read(&entry.path).await.map_err(|e| format!("{}: {e}", entry.path.display()))?;
            let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
            remote_api_call(
                &client,
                &url,
                &token,
                "filesPutBase64",
                vec![json!(raw_ref), json!(target_dir), json!(name), json!(b64)],
            )
            .await?;
            done += entry.size;
            count += 1;
            emit_progress(&core, &job_id, done, total);
        }
    }
    core.audit("app", "files.upload", format!("{rname} ({raw_ref}): {count} file(s) → {dir}"));
    Ok(json!({ "ok": true, "files": count }))
}

struct DownloadCtx<'a> {
    core: &'a Core,
    client: &'a reqwest::Client,
    url: &'a str,
    token: &'a str,
    raw_ref: &'a str,
    job_id: &'a Value,
    total: u64,
}

fn download_recursive<'a>(
    ctx: &'a DownloadCtx<'a>,
    item_path: String,
    item_type: String,
    dest_dir: std::path::PathBuf,
    done: &'a mut u64,
) -> BoxFuture<'a, Result<usize, String>> {
    Box::pin(async move {
        if item_type == "dir" {
            let name = item_path.rsplit(['/', '\\']).next().unwrap_or("folder");
            let sub_local = dest_dir.join(name);
            tokio::fs::create_dir_all(&sub_local).await.map_err(|e| e.to_string())?;
            let listing = remote_api_call(ctx.client, ctx.url, ctx.token, "filesList", vec![json!(ctx.raw_ref), json!(item_path)]).await?;
            let dir_path = s(&listing, "dir").to_string();
            let entries = listing["entries"].as_array().cloned().unwrap_or_default();
            let mut n = 0;
            for e in entries {
                let ename = s(&e, "name");
                let etype = s(&e, "type");
                if ename.is_empty() || (etype != "file" && etype != "dir") {
                    continue;
                }
                let child_path = join_remote_path(&dir_path, ename);
                n += download_recursive(ctx, child_path, etype.to_string(), sub_local.clone(), done).await?;
            }
            Ok(n)
        } else {
            let res = remote_api_call(ctx.client, ctx.url, ctx.token, "filesGetBase64", vec![json!(ctx.raw_ref), json!(item_path)]).await?;
            let b64 = s(&res, "base64");
            let name = {
                let n = s(&res, "name");
                if !n.is_empty() {
                    n.to_string()
                } else {
                    item_path.rsplit(['/', '\\']).next().unwrap_or("file").to_string()
                }
            };
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()).map_err(|e| format!("Invalid base64: {e}"))?;
            tokio::fs::create_dir_all(&dest_dir).await.map_err(|e| e.to_string())?;
            tokio::fs::write(dest_dir.join(&name), &bytes).await.map_err(|e| e.to_string())?;
            *done += bytes.len() as u64;
            emit_progress(ctx.core, ctx.job_id, *done, ctx.total.max(*done));
            Ok(1)
        }
    })
}

async fn proxy_files_download(
    core: Arc<Core>,
    remote_id: String,
    raw_ref: String,
    items: Vec<Value>,
    job_id: Value,
) -> ApiResult {
    let c2 = core.clone();
    let dir = tokio::task::spawn_blocking(move || {
        let def = c2.platform.downloads_dir().to_string_lossy().into_owned();
        c2.platform.open_dir_dialog("Download to folder", &def)
    })
    .await
    .map_err(|e| e.to_string())??;
    let Some(dir) = dir.filter(|d| !d.as_os_str().is_empty()) else {
        return Ok(Value::Null);
    };
    let (url, token, insecure, rname) = mgr(&core).conn_info(&core, &remote_id)?;
    let client = build_client(insecure, Some(Duration::from_secs(120)))?;
    let total: u64 = items.iter().filter_map(|i| i.get("size").and_then(Value::as_u64)).sum();
    let mut done = 0u64;
    let mut count = 0usize;
    let dl_ctx = DownloadCtx { core: &core, client: &client, url: &url, token: &token, raw_ref: &raw_ref, job_id: &job_id, total };
    emit_progress(&core, &job_id, 0, total);
    for item in items {
        let path = s(&item, "path").to_string();
        let itype = s(&item, "type").to_string();
        if path.is_empty() {
            continue;
        }
        count += download_recursive(&dl_ctx, path, itype, dir.clone(), &mut done).await?;
    }
    core.audit("app", "files.download", format!("{rname} ({raw_ref}): {count} file(s) → {}", dir.display()));
    Ok(json!({ "ok": true, "dir": dir.to_string_lossy(), "files": count }))
}

fn intercept(core: Arc<Core>, method: String, mut args: Vec<Value>) -> Option<BoxFuture<'static, ApiResult>> {
    // 1. Local layout for a remote project: store locally, never mutate remote layout.
    if method == "setLayout" {
        if let Some((rid, raw_pid)) = args.first().and_then(Value::as_str).and_then(parse_id) {
            let rid = rid.to_string();
            let raw_pid = raw_pid.to_string();
            let patch = args.get(1).cloned().unwrap_or(json!({}));
            return Some(Box::pin(async move {
                {
                    let mut st = core.store();
                    if let Some(r) = st.get_remote_mut(&rid) {
                        if !r["layouts"].is_object() {
                            r["layouts"] = json!({});
                        }
                        let cur = r["layouts"].get(&raw_pid).cloned().unwrap_or(json!({}));
                        r["layouts"][&raw_pid] = util::spread(&cur, &patch);
                        st.save();
                    }
                }
                mgr(&core).emit_changed(&core);
                api::ok()
            }));
        }
        return None;
    }

    // 2. Remote project config save (when allowEditProject is enabled on the remote).
    if method == "saveProject" {
        let p = args.first()?.clone();
        let (rid, raw_pid) = parse_id(s(&p, "id"))?;
        let rid = rid.to_string();
        let raw_pid = raw_pid.to_string();
        return Some(Box::pin(async move {
            let (url, token, insecure, _) = mgr(&core).conn_info(&core, &rid)?;
            let mut clean = p.as_object().cloned().unwrap_or_default();
            clean.insert("id".into(), json!(raw_pid));
            clean.retain(|k, _| !k.starts_with("_remote"));
            let client = build_client(insecure, Some(Duration::from_secs(30)))?;
            let res = remote_api_call(&client, &url, &token, "saveProject", vec![Value::Object(clean)]).await?;
            let mut out = res.as_object().cloned().unwrap_or_default();
            let saved_raw_id = s(&res, "id").to_string();
            if !saved_raw_id.is_empty() {
                out.insert("id".into(), json!(make_id(&rid, &saved_raw_id)));
            }
            Ok(Value::Object(out))
        }));
    }

    // 3. Local-to-remote file upload / remote-to-local file download.
    if method == "filesUpload" {
        let (rid, raw_ref) = parse_file_ref(args.first()?.as_str()?)?;
        let local_paths: Vec<String> = args
            .get(1)
            .and_then(Value::as_array)
            .map(|a| a.iter().map(util::js_string).collect())
            .unwrap_or_default();
        let dir = args.get(2).map(util::js_string).unwrap_or_default();
        let job_id = args.get(3).cloned().unwrap_or(Value::Null);
        return Some(Box::pin(proxy_files_upload(core, rid, raw_ref, local_paths, dir, job_id)));
    }
    if method == "filesDownload" {
        let (rid, raw_ref) = parse_file_ref(args.first()?.as_str()?)?;
        let items = args.get(1).and_then(Value::as_array).cloned().unwrap_or_default();
        let job_id = args.get(2).cloned().unwrap_or(Value::Null);
        return Some(Box::pin(proxy_files_download(core, rid, raw_ref, items, job_id)));
    }

    // 4. Tmux list / kill (arg 0 is string or { projectId }).
    if method == "tmuxList" || method == "tmuxKill" {
        let (rid, rewritten_arg0) = parse_tmux_arg(args.first()?)?;
        args[0] = rewritten_arg0;
        return Some(Box::pin(async move {
            let (url, token, insecure, _) = mgr(&core).conn_info(&core, &rid)?;
            let client = build_client(insecure, Some(Duration::from_secs(30)))?;
            let res = remote_api_call(&client, &url, &token, &method, args).await?;
            Ok(if method == "tmuxList" { rewrite_tmux_list_result(&rid, res) } else { res })
        }));
    }

    // 5. File methods whose arg 0 is `rem~rid~pid[@host|@vol:...]`.
    if matches!(method.as_str(), "filesList" | "filesRead" | "filesWrite" | "filesExists" | "filesMkdir") {
        let (rid, raw_ref) = parse_file_ref(args.first()?.as_str()?)?;
        args[0] = json!(raw_ref);
        return Some(Box::pin(async move {
            let (url, token, insecure, _) = mgr(&core).conn_info(&core, &rid)?;
            let client = build_client(insecure, Some(Duration::from_secs(60)))?;
            remote_api_call(&client, &url, &token, &method, args).await
        }));
    }

    // 6. All other project-scoped / session-scoped / stream-scoped methods where arg 0 is `rem~rid~inner`.
    let (rid, inner) = parse_id(args.first()?.as_str()?)?;
    let rid = rid.to_string();
    let inner = inner.to_string();

    let supported = matches!(
        method.as_str(),
        "openSession"
            | "startAll"
            | "closeSession"
            | "renameSession"
            | "setSessionFlags"
            | "write"
            | "resize"
            | "reconnect"
            | "disconnect"
            | "disconnectProject"
            | "reconnectProject"
            | "serialize"
            | "runCommand"
            | "moveSession"
            | "moveSessionTo"
            | "setActive"
            | "filesDropTarget"
            | "agentSend"
            | "agentMessages"
            | "agentInterrupt"
            | "agentRefreshModel"
            | "agentLog"
            | "agentLogin"
            | "agentSetApproval"
            | "agentSetOption"
            | "agentPermission"
            | "agentQuestionReply"
            | "agentQuestionReject"
            | "agentSlashCommands"
            | "agentRunSlash"
            | "agentModels"
            | "agentSetModel"
            | "gitRepos"
            | "gitState"
            | "gitDiff"
            | "gitCommitInfo"
            | "gitCommitDiff"
            | "gitStashShow"
            | "gitPrStatus"
            | "gitPrList"
            | "gitAction"
            | "dockerWatch"
            | "dockerUnwatch"
            | "dockerRefresh"
            | "dockerBulk"
            | "dockerPrune"
            | "dockerLogs"
            | "dockerLogsStop"
            | "dockerShell"
            | "monitorWatch"
            | "monitorUnwatch"
            | "monitorRefresh"
            | "agentsDetect"
            | "agentsInstall"
            | "agentsDeploy"
            | "agentsUpdateSkillsAndDeploy"
            | "apmAction"
    );
    if !supported {
        return None;
    }

    args[0] = json!(inner);
    // Strip remote prefix on secondary session ID arguments when present.
    if method == "moveSessionTo" {
        if let Some(Some((_, inner2))) = args.get(1).map(|v| v.as_str().and_then(parse_id)) {
            args[1] = json!(inner2);
        }
    }
    if method == "agentsInstall" {
        if let Some(Some((_, inner2))) = args.get(2).map(|v| v.as_str().and_then(parse_id)) {
            args[2] = json!(inner2);
        }
    }

    Some(Box::pin(async move {
        let (url, token, insecure, rname) = mgr(&core).conn_info(&core, &rid)?;
        let timeout = if matches!(method.as_str(), "write" | "resize" | "setActive") {
            Duration::from_secs(10)
        } else {
            Duration::from_secs(60)
        };
        let client = build_client(insecure, Some(timeout))?;
        let res = remote_api_call(&client, &url, &token, &method, args).await?;
        Ok(match method.as_str() {
            "openSession" | "dockerShell" | "agentLogin" => {
                if res.is_object() {
                    rewrite_session(&rid, &rname, &res, false)
                } else {
                    res
                }
            }
            "startAll" => Value::Array(
                res.as_array()
                    .cloned()
                    .unwrap_or_default()
                    .into_iter()
                    .map(|x| rewrite_session(&rid, &rname, &x, false))
                    .collect(),
            ),
            "dockerLogs" => match res.as_str() {
                Some(stream_id) if !stream_id.is_empty() => json!(make_id(&rid, stream_id)),
                _ => res,
            },
            "filesDropTarget" => {
                let mut m = res.as_object().cloned().unwrap_or_default();
                if let Some(pid) = m.get("projectId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    let rewritten = match pid.find('@') {
                        Some(i) => format!("{}@{}", make_id(&rid, &pid[..i]), &pid[i + 1..]),
                        None => make_id(&rid, pid),
                    };
                    m.insert("projectId".into(), json!(rewritten));
                }
                let lbl = m.get("label").and_then(Value::as_str).unwrap_or("remote").to_string();
                m.insert("label".into(), json!(format!("{rname} / {lbl}")));
                // From the local TermClaw's perspective, a remote TermClaw's machine is always remote.
                m.insert("remote".into(), json!(true));
                Value::Object(m)
            }
            "agentsInstall" => {
                let mut m = res.as_object().cloned().unwrap_or_default();
                if let Some(sid) = m.get("sessionId").and_then(Value::as_str).filter(|s| !s.is_empty()) {
                    m.insert("sessionId".into(), json!(make_id(&rid, sid)));
                }
                Value::Object(m)
            }
            _ => res,
        })
    }))
}

// ---------------------------------------------------------------------------------------------
// Module registration & management API

/// Starts all enabled remote TermClaw connections (called from `termclaw_modules::start_servers`).
pub fn start_all(core: &Arc<Core>) {
    mgr(core).start_all(core);
}

pub fn register(core: &Arc<Core>, r: &mut Registry) {
    mgr(core);

    // Expose `remotes` in getState and merge visible remote sessions into `sessions`.
    core.state_merger(|c, out| {
        let m = mgr(c);
        out.insert("remotes".into(), m.snapshot(c));
        let rem_sessions = m.visible_sessions(c);
        if !rem_sessions.is_empty() {
            if let Some(arr) = out.get_mut("sessions").and_then(Value::as_array_mut) {
                arr.extend(rem_sessions);
            }
        }
    });

    core.set_api_interceptor(Arc::new(intercept));

    core.on("shutdown", |c, _| mgr(c).stop_all(c));
    core.on("config:imported", |c, _| {
        let m = mgr(c);
        m.stop_all(c);
        m.start_all(c);
    });

    r.sync("remotesList", |c, _| Ok(mgr(c).snapshot(c)));

    // Tests connectivity to a remote TermClaw and lists the projects exposed to the token (before saving).
    r.r#async("remoteProbe", |c, a| async move {
        let opts = a.obj(0);
        let url = normalize_url(s(&opts, "url"))?;
        let insecure = truthy(get(&opts, "insecureTls"));
        let id = s(&opts, "id").to_string();
        let supplied_tok = s(&opts, "token").trim().to_string();
        let token = if !supplied_tok.is_empty() {
            supplied_tok
        } else if !id.is_empty() {
            c.remote_token(&id)
        } else {
            String::new()
        };
        if token.is_empty() {
            return Err("Access token is required".into());
        }
        let client = build_client(insecure, Some(Duration::from_secs(15)))?;
        let cat = remote_api_call(&client, &url, &token, "remoteCatalog", vec![]).await?;
        let hosts = cat["hosts"].as_array().cloned().unwrap_or_default();
        let projects: Vec<Value> = cat["projects"]
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .filter(|p| !s(p, "id").starts_with(PREFIX))
            .map(|p| {
                let hid = s(&p, "hostId");
                let hname = if hid.is_empty() {
                    String::new()
                } else {
                    hosts
                        .iter()
                        .find(|h| s(h, "id") == hid)
                        .map(|h| s(h, "name").to_string())
                        .unwrap_or_default()
                };
                json!({
                    "id": s(&p, "id"),
                    "name": s(&p, "name"),
                    "type": s(&p, "type"),
                    "directory": s(&p, "directory"),
                    "host": if !hname.is_empty() { hname } else { s(&p, "host").to_string() },
                })
            })
            .collect();
        Ok(json!({
            "ok": true,
            "version": s(&cat, "version"),
            "platform": s(&cat, "platform"),
            "scoped": truthy(get(&cat, "scoped")),
            "allowEditProject": cat.get("allowEditProject").map(truthy).unwrap_or(!truthy(get(&cat, "scoped"))),
            "projects": projects,
        }))
    });

    // Creates or updates a remote TermClaw connection and starts/restarts its background sync.
    r.sync("remoteSave", |c, a| {
        let mut opts = a.obj(0);
        let url = normalize_url(s(&opts, "url"))?;
        opts["url"] = json!(url);
        let token = opts
            .as_object_mut()
            .and_then(|m| m.remove("token"))
            .and_then(|v| v.as_str().map(str::trim).map(str::to_string))
            .unwrap_or_default();
        let saved = c.store().save_remote(&opts);
        let id = s(&saved, "id").to_string();
        if !token.is_empty() {
            c.set_remote_token(&id, &token);
        }
        c.audit("app", "remote.save", format!("{} ({})", s(&saved, "name"), s(&saved, "url")));
        mgr(c).start_peer(c, &id);
        Ok(saved)
    });

    // Updates which projects of a remote TermClaw are shown locally without reconnecting.
    r.sync("remoteSetProjects", |c, a| {
        let id = a.str(0);
        let pids = a.value(1);
        let (old_sel, new_sel, rname) = {
            let mut st = c.store();
            let prev = st.get_remote(&id).cloned().ok_or_else(|| format!("Unknown remote {id}"))?;
            let old_sel = selected_set(&prev);
            let mut next = prev.clone();
            next["selectedProjects"] = pids;
            let saved = st.save_remote(&next);
            (old_sel, selected_set(&saved), s(&saved, "name").to_string())
        };
        let (closed, opened) = {
            let m = mgr(c);
            let peers = m.peers.lock().unwrap();
            let mut closed = vec![];
            let mut opened = vec![];
            if let Some(rt) = peers.get(&id) {
                for (raw_sid, sess) in &rt.sessions {
                    let raw_pid = s(sess, "projectId");
                    let was = old_sel.contains(raw_pid);
                    let now = new_sel.contains(raw_pid);
                    if was && !now {
                        closed.push((raw_sid.clone(), raw_pid.to_string()));
                    } else if !was && now {
                        opened.push(rewrite_session(&id, &rname, sess, true));
                    }
                }
            }
            (closed, opened)
        };
        for (raw_sid, raw_pid) in closed {
            c.send(
                "session:closed",
                json!({ "id": make_id(&id, &raw_sid), "projectId": make_id(&id, &raw_pid) }),
            );
        }
        for info in opened {
            c.send("session:opened", info);
        }
        mgr(c).emit_changed(c);
        api::ok()
    });

    r.sync("remoteDelete", |c, a| {
        let id = a.str(0);
        let name = c.store().get_remote(&id).map(|r| s(r, "name").to_string()).unwrap_or_default();
        mgr(c).stop_peer(c, &id);
        mgr(c).peers.lock().unwrap().remove(&id);
        c.store().delete_remote(&id);
        if !name.is_empty() {
            c.audit("app", "remote.delete", name);
        }
        mgr(c).emit_changed(c);
        api::ok()
    });

    r.sync("remoteReconnect", |c, a| {
        let id = a.str(0);
        {
            let mut st = c.store();
            if let Some(r) = st.get_remote_mut(&id) {
                r["enabled"] = json!(true);
                st.save();
            }
        }
        mgr(c).start_peer(c, &id);
        api::ok()
    });

    r.sync("remoteDisconnect", |c, a| {
        let id = a.str(0);
        {
            let mut st = c.store();
            if let Some(r) = st.get_remote_mut(&id) {
                r["enabled"] = json!(false);
                st.save();
            }
        }
        mgr(c).stop_peer(c, &id);
        api::ok()
    });
}

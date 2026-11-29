//! Built-in orchestrators (port of `src/main/orchestrators.js`): each one is an OpenCode server +
//! session with a system prompt and the app's MCP tools.
use crate::spawn;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use termclaw_core::api::Args;
use termclaw_core::core::Core;
use termclaw_core::sessions;
use termclaw_core::util::{self, get, js_number, js_string, s, truthy};
use termclaw_opencode::{configured_path, find_opencode, simplify_messages, ClientEvent, LocalOpenCodeServer, OpenCodeClient, ServerEvent};
use tokio::task::AbortHandle;

const DEV_REVIEW_PROMPT: &str = r#"You are an orchestrator that coordinates two coding agents running in terminal sessions of the TermClaw.
You control them only through the MCP tools of the "termclaw" server (list_sessions, send_to_session, read_output, wait_until_idle, wait_for_any_idle).

Roles:
- The DEVELOPER session implements tasks.
- The REVIEWER session reviews the developer's changes (for example with "git diff") and reports problems.

Workflow:
1. When the user gives you a task, send it to the developer with send_to_session.
2. When the developer is finished (you receive an [TermClaw event] or wait_until_idle returns), read its output with read_output.
3. Send the reviewer a review request such as: "Review the latest changes with git diff and list concrete problems."
4. When the reviewer is finished, read the result. If there are problems, send them to the developer to fix, then repeat the review.
5. When the review is clean, summarize the result for the user and stop.

Rules: keep prompts to the agents short and concrete. Do not invent output; always read it. If an agent asks a question you cannot answer, ask the user."#;

const WATCH_PROMPT: &str = r#"You watch agent sessions of the TermClaw through the MCP tools of the "termclaw" server.
When you receive an [TermClaw event] that a session is waiting, read its output and decide:
- If the agent finished its task, summarize the result in one or two sentences.
- If the agent is asking for confirmation of a safe, obvious step, answer it with send_to_session.
- If the agent is stuck, has an error, or asks something risky, describe the situation and ask the user what to do."#;

const EMPTY_PROMPT: &str =
    r#"You are an orchestrator for the TermClaw. Use the MCP tools of the "termclaw" server to control the sessions you are allowed to access."#;

/// `TEMPLATES`.
pub fn templates() -> Value {
    json!([
        { "id": "dev-review", "name": "Developer + reviewer", "prompt": DEV_REVIEW_PROMPT },
        { "id": "watch", "name": "Watch", "prompt": WATCH_PROMPT },
        { "id": "empty", "name": "Empty", "prompt": EMPTY_PROMPT },
    ])
}

// ---------------------------------------------------------------------------------------------
// Ports

/// The calls an orchestrator makes on its OpenCode client (a fake in tests).
pub trait OrchClient: Send + Sync {
    fn prompt(&self, session_id: &str, text: &str) -> BoxFuture<'static, Result<Value, String>>;
    fn interrupt(&self, session_id: &str) -> BoxFuture<'static, Result<Value, String>>;
    fn messages(&self, session_id: &str) -> BoxFuture<'static, Result<Value, String>>;
    fn set_instructions(&self, session_id: &str, key: &str, value: &str) -> BoxFuture<'static, Result<Value, String>>;
}

impl OrchClient for OpenCodeClient {
    fn prompt(&self, session_id: &str, text: &str) -> BoxFuture<'static, Result<Value, String>> {
        let (c, id, text) = (self.clone(), session_id.to_string(), text.to_string());
        Box::pin(async move { c.prompt(&id, &text, &[]).await })
    }
    fn interrupt(&self, session_id: &str) -> BoxFuture<'static, Result<Value, String>> {
        let (c, id) = (self.clone(), session_id.to_string());
        Box::pin(async move { c.interrupt(&id).await })
    }
    fn messages(&self, session_id: &str) -> BoxFuture<'static, Result<Value, String>> {
        let (c, id) = (self.clone(), session_id.to_string());
        Box::pin(async move { c.messages(&id).await })
    }
    fn set_instructions(&self, session_id: &str, key: &str, value: &str) -> BoxFuture<'static, Result<Value, String>> {
        let (c, id, key, value) = (self.clone(), session_id.to_string(), key.to_string(), value.to_string());
        Box::pin(async move { c.set_instructions(&id, &key, &value).await })
    }
}

/// What the orchestrators need from the app's MCP server (`mcp.status.running`, `localUrl()` and
/// the internal tokens). The MCP module installs it with [`set_mcp_bridge`]; without one the MCP
/// server counts as not running.
pub trait McpBridge: Send + Sync {
    fn running(&self, core: &Arc<Core>) -> bool;
    fn local_url(&self, core: &Arc<Core>) -> String {
        default_local_url(core)
    }
    /// `createInternalToken(name, keys).secret`: a token limited to these sessions, never persisted.
    fn create_internal_token(&self, core: &Arc<Core>, name: &str, session_keys: &[String]) -> String;
    /// `updateInternalScope(ctx, keys)`, keyed by the secret.
    fn update_internal_scope(&self, core: &Arc<Core>, secret: &str, session_keys: &[String]);
    fn drop_internal_token(&self, core: &Arc<Core>, secret: &str);
}

/// `mcp.localUrl()`.
pub fn default_local_url(core: &Core) -> String {
    let cfg = core.store().settings()["mcp"].clone();
    let bind = js_string(get(&cfg, "bind"));
    let host = if bind == "0.0.0.0" || bind == "::" { "127.0.0.1".to_string() } else { bind };
    format!("http://{host}:{}/mcp", js_string(get(&cfg, "port")))
}

pub fn set_mcp_bridge(core: &Core, bridge: Arc<dyn McpBridge>) {
    *mgr(core).bridge.lock().unwrap() = Some(bridge);
}

// ---------------------------------------------------------------------------------------------
// Runtime state

struct QEvent {
    key: String,
    label: String,
    output: String,
}

struct Runtime {
    state: String,
    rounds: u64,
    queue: Vec<QEvent>,
    busy: bool,
    messages: Vec<Value>,
    live: String,
    error: Option<String>,
    current_action: Option<String>,
    server: Option<LocalOpenCodeServer>,
    client: Option<Arc<dyn OrchClient>>,
    session_id: String,
    token: Option<String>,
    sending: bool,
    refresh: Option<AbortHandle>,
}

impl Runtime {
    fn new() -> Runtime {
        Runtime {
            state: "starting".into(),
            rounds: 0,
            queue: vec![],
            busy: false,
            messages: vec![],
            live: String::new(),
            error: None,
            current_action: None,
            server: None,
            client: None,
            session_id: String::new(),
            token: None,
            sending: false,
            refresh: None,
        }
    }
    fn active(&self) -> Option<(Arc<dyn OrchClient>, String)> {
        match &self.client {
            Some(c) if !self.session_id.is_empty() => Some((c.clone(), self.session_id.clone())),
            _ => None,
        }
    }
}

type Rt = Arc<Mutex<Runtime>>;

#[derive(Default)]
struct Manager {
    runtime: Mutex<HashMap<String, Rt>>,
    bridge: Mutex<Option<Arc<dyn McpBridge>>>,
}

fn mgr(core: &Core) -> Arc<Manager> {
    core.ext(Manager::default)
}

fn rt(core: &Core, id: &str) -> Option<Rt> {
    mgr(core).runtime.lock().unwrap().get(id).cloned()
}

fn bridge(core: &Core) -> Option<Arc<dyn McpBridge>> {
    mgr(core).bridge.lock().unwrap().clone()
}

fn all(core: &Core) -> Vec<Value> {
    core.store().data["orchestrators"].as_array().cloned().unwrap_or_default()
}

fn watched(o: &Value) -> Vec<String> {
    get(o, "watched").as_array().map(|a| a.iter().map(js_string).collect()).unwrap_or_default()
}

fn name_of(o: &Value) -> String {
    js_string(get(o, "name"))
}

// ---------------------------------------------------------------------------------------------
// Listing

/// `get(id)`.
pub fn get_orch(core: &Core, id: &str) -> Option<Value> {
    all(core).into_iter().find(|o| s(o, "id") == id)
}

/// `list()`.
pub fn list(core: &Core) -> Value {
    Value::Array(all(core).iter().filter_map(|o| describe(core, s(o, "id"))).collect())
}

/// `describe(id)`.
pub fn describe(core: &Core, id: &str) -> Option<Value> {
    let o = get_orch(core, id)?;
    let extra = match rt(core, id) {
        Some(r) => {
            let r = r.lock().unwrap();
            json!({
                "state": r.state,
                "busy": r.busy,
                "rounds": r.rounds,
                "queue": r.queue.iter().map(|e| e.key.clone()).collect::<Vec<_>>(),
                "error": r.error,
                "currentAction": r.current_action,
            })
        }
        None => json!({ "state": "stopped", "busy": false, "rounds": 0, "queue": [], "error": null, "currentAction": null }),
    };
    let mut extra = extra;
    extra["conflicts"] = Value::Array(conflicts_for(core, id, &watched(&o)));
    Some(util::spread(&o, &extra))
}

/// A session can only be controlled by one orchestrator at a time.
pub fn conflicts_for(core: &Core, id: &str, keys: &[String]) -> Vec<Value> {
    let mut out = vec![];
    for other in all(core) {
        if s(&other, "id") == id {
            continue;
        }
        for k in watched(&other) {
            if keys.contains(&k) {
                out.push(json!({ "key": k, "orchestrator": get(&other, "name"), "orchestratorId": get(&other, "id") }));
            }
        }
    }
    out
}

fn key_label(core: &Core, key: &str) -> String {
    let mut it = key.split('/');
    let pid = it.next().unwrap_or("");
    let name = it.next().unwrap_or("undefined");
    let p = core.store().get_project(pid).map(name_of);
    format!("{}/{name}", p.unwrap_or_else(|| "?".into()))
}

fn emit(core: &Core) {
    core.send("orch:list", list(core));
}

// ---------------------------------------------------------------------------------------------
// Editing

/// `save(o)`.
pub fn save(core: &Arc<Core>, o: &Value) -> Result<Value, String> {
    let given_id = Some(s(o, "id")).filter(|i| !i.is_empty()).map(str::to_string);
    let existing = given_id.as_deref().and_then(|i| get_orch(core, i));
    let defaults = json!({
        "id": given_id.clone().unwrap_or_else(util::uid),
        "name": "Orchestrator",
        "systemPrompt": DEV_REVIEW_PROMPT,
        "model": "",
        "watched": [],
        "maxRounds": 20,
    });
    let mut merged = util::spread(&util::spread(&defaults, existing.as_ref().unwrap_or(&json!({}))), o);
    if !truthy(get(&merged, "id")) {
        merged["id"] = json!(util::uid());
    }
    let max = match js_number(get(&merged, "maxRounds")) {
        Some(f) if f != 0.0 && !f.is_nan() => f,
        _ => 20.0,
    };
    merged["maxRounds"] = util::num(max.max(1.0));
    let id = js_string(get(&merged, "id"));
    let keys = watched(&merged);
    let conflicts = conflicts_for(core, &id, &keys);
    if !conflicts.is_empty() {
        let names: Vec<String> = conflicts
            .iter()
            .map(|c| format!("{} ({})", key_label(core, s(c, "key")), js_string(get(c, "orchestrator"))))
            .collect();
        return Err(format!("Session already controlled by another orchestrator: {}", names.join(", ")));
    }
    {
        let mut st = core.store();
        if !st.data["orchestrators"].is_array() {
            st.data["orchestrators"] = json!([]);
        }
        let list = st.data["orchestrators"].as_array_mut().unwrap();
        match list.iter_mut().find(|x| s(x, "id") == id) {
            Some(x) => *x = util::spread(x, &merged),
            None => list.push(merged.clone()),
        }
        st.save();
    }
    if let Some(r) = rt(core, &id) {
        let (token, active, state) = {
            let r = r.lock().unwrap();
            (r.token.clone(), r.active(), r.state.clone())
        };
        if let (Some(t), Some(b)) = (token, bridge(core)) {
            b.update_internal_scope(core, &t, &keys);
        }
        if let Some((client, sid)) = active.filter(|_| state != "stopped") {
            let text = system_text(core, &merged);
            spawn(async move {
                let _ = client.set_instructions(&sid, "termclaw-system", &text).await;
            });
        }
    }
    emit(core);
    describe(core, &id).ok_or_else(|| "unknown orchestrator".into())
}

/// `remove(id)`.
pub fn remove(core: &Arc<Core>, id: &str) {
    stop(core, id);
    {
        let mut st = core.store();
        if let Some(a) = st.data["orchestrators"].as_array_mut() {
            a.retain(|o| s(o, "id") != id);
        }
        st.save();
    }
    emit(core);
}

fn system_text(core: &Core, o: &Value) -> String {
    let w = watched(o).iter().map(|k| format!("- {}", key_label(core, k))).collect::<Vec<_>>().join("\n");
    let w = if w.is_empty() { "- (none yet)".to_string() } else { w };
    format!(
        "{}\n\n---\nContext from the TermClaw:\nYour name is \"{}\". You may access exactly these sessions (project/name):\n{w}\nUse \"project/name\" as the session argument of the termclaw tools.\nSessions of kind \"agent\" or \"acp\" are agent sessions: their status is exact and read_output returns structured messages, so prefer them for delegating work. Sessions of kind \"terminal\" are text terminals (a shell or an agent TUI); their \"waiting\" status is guessed from output pauses, so always read the output before you continue.\nWhen a watched session becomes idle, you receive a message starting with \"[TermClaw event]\" that contains its latest output.\nBe economical: you have at most {} event rounds before you are paused.",
        js_string(get(o, "systemPrompt")),
        name_of(o),
        js_string(get(o, "maxRounds")),
    )
}

// ---------------------------------------------------------------------------------------------
// Running

/// `start(id)`.
pub async fn start(core: Arc<Core>, id: String) -> Result<Value, String> {
    let o = get_orch(&core, &id).ok_or_else(|| "unknown orchestrator".to_string())?;
    if let Some(r) = rt(&core, &id) {
        let st = r.lock().unwrap().state.clone();
        if st != "stopped" && st != "error" {
            return describe(&core, &id).ok_or_else(|| "unknown orchestrator".into());
        }
    }
    let b = bridge(&core).filter(|b| b.running(&core));
    let Some(b) = b else {
        return Err("The MCP server of the app must be running (Settings → MCP).".into());
    };
    let r: Rt = Arc::new(Mutex::new(Runtime::new()));
    mgr(&core).runtime.lock().unwrap().insert(id.clone(), r.clone());
    emit(&core);
    let name = name_of(&o);
    match start_inner(&core, &id, &o, &r, &b).await {
        Ok(()) => {
            r.lock().unwrap().state = "idle".into();
            core.audit.add(json!({ "source": "orchestrator", "action": "start", "detail": name }));
        }
        Err(e) => {
            let server = {
                let mut g = r.lock().unwrap();
                g.state = "error".into();
                g.error = Some(e.clone());
                g.server.clone()
            };
            if let Some(sv) = server {
                sv.stop();
            }
            core.audit.add(json!({ "source": "orchestrator", "action": "start", "detail": name, "error": e }));
        }
    }
    emit(&core);
    describe(&core, &id).ok_or_else(|| "unknown orchestrator".into())
}

async fn start_inner(core: &Arc<Core>, id: &str, o: &Value, r: &Rt, b: &Arc<dyn McpBridge>) -> Result<(), String> {
    let configured = configured_path(core);
    let bin = tokio::task::spawn_blocking(move || find_opencode(Some(&configured))).await.unwrap_or(None);
    let server = LocalOpenCodeServer::new(bin, core.data_dir.join("orchestrators").join(id));
    r.lock().unwrap().server = Some(server.clone());
    let mut rx = server.subscribe();
    let (weak, rw) = (Arc::downgrade(core), Arc::downgrade(r));
    spawn(async move {
        while let Ok(ev) = rx.recv().await {
            #[allow(irrefutable_let_patterns)]
            if let ServerEvent::Exit(_) = ev {
                let (Some(c), Some(r)) = (weak.upgrade(), rw.upgrade()) else { return };
                let changed = {
                    let mut g = r.lock().unwrap();
                    if g.state != "stopped" {
                        g.state = "error".into();
                        g.error = Some("OpenCode exited".into());
                        true
                    } else {
                        false
                    }
                };
                if changed {
                    emit(&c);
                }
            }
        }
    });
    let client = server.start().await?;
    r.lock().unwrap().client = Some(Arc::new(client.clone()));
    let secret = b.create_internal_token(core, &name_of(o), &watched(o));
    r.lock().unwrap().token = Some(secret.clone());
    client
        .add_mcp(
            "termclaw",
            &json!({ "type": "remote", "url": b.local_url(core), "headers": { "Authorization": format!("Bearer {secret}") }, "oauth": false }),
        )
        .await?;
    let sess = client.create_session(None).await?;
    let sid = js_string(get(&sess, "id"));
    r.lock().unwrap().session_id = sid.clone();
    let model = js_string(get(o, "model"));
    if truthy(get(o, "model")) {
        if let Err(e) = client.set_model(&sid, &json!(model), None).await {
            r.lock().unwrap().error = Some(format!("model: {e}"));
        }
    }
    client.set_instructions(&sid, "termclaw-system", &system_text(core, o)).await?;
    let (weak, oid) = (Arc::downgrade(core), id.to_string());
    client.on(move |ev| {
        if let (ClientEvent::Event(v), Some(c)) = (ev, weak.upgrade()) {
            on_event(&c, &oid, v);
        }
    });
    Ok(())
}

fn is_finished(t: &str) -> bool {
    matches!(t, "session.execution.succeeded" | "session.execution.failed" | "session.execution.interrupted")
}

fn is_ended(t: &str) -> bool {
    matches!(t, "session.step.ended" | "session.tool.ended" | "session.text.ended" | "session.inbox.delivered")
}

/// `_onEvent(id, ev)`: an event of the orchestrator's OpenCode server.
pub fn on_event(core: &Arc<Core>, id: &str, ev: &Value) {
    let Some(r) = rt(core, id) else { return };
    let data = get(ev, "data");
    if !truthy(data) {
        return;
    }
    let t = s(ev, "type");
    if get(data, "sessionID").as_str() != Some(r.lock().unwrap().session_id.as_str()) {
        return;
    }
    if t == "session.execution.started" {
        {
            let mut g = r.lock().unwrap();
            g.busy = true;
            g.live.clear();
            g.current_action = Some("thinking".into());
            if g.state == "idle" {
                g.state = "running".into();
            }
        }
        emit(core);
    } else if is_finished(t) {
        {
            let mut g = r.lock().unwrap();
            g.busy = false;
            g.current_action = None;
            if g.state == "running" {
                g.state = "idle".into();
            }
        }
        let (c, oid) = (core.clone(), id.to_string());
        spawn(async move {
            refresh(c.clone(), oid.clone()).await;
            drain(c, oid).await;
        });
        emit(core);
    } else if t == "session.text.delta" {
        let text = {
            let mut g = r.lock().unwrap();
            g.live.push_str(&str_or_empty(get(data, "delta")));
            g.current_action = Some("writing".into());
            g.live.clone()
        };
        core.send("orch:live", json!({ "id": id, "text": text }));
    } else if matches!(t, "session.tool.started" | "session.tool.called" | "session.tool.input.started") {
        let name = if truthy(get(data, "name")) { js_string(get(data, "name")) } else { str_or_empty(get(data, "tool")) };
        r.lock().unwrap().current_action = Some(format!("tool: {name}"));
        emit(core);
        refresh_soon(core, id);
    } else if is_ended(t) {
        refresh_soon(core, id);
    }
}

fn str_or_empty(v: &Value) -> String {
    if truthy(v) {
        js_string(v)
    } else {
        String::new()
    }
}

fn refresh_soon(core: &Arc<Core>, id: &str) {
    let Some(r) = rt(core, id) else { return };
    let (weak, oid): (Weak<Core>, String) = (Arc::downgrade(core), id.to_string());
    let h = spawn(async move {
        tokio::time::sleep(Duration::from_millis(300)).await;
        if let Some(c) = weak.upgrade() {
            refresh(c, oid).await;
        }
    });
    let old = r.lock().unwrap().refresh.replace(h);
    if let Some(old) = old {
        old.abort();
    }
}

/// `refresh(id)`: fetches the orchestrator's messages (emits `orch:messages`).
pub async fn refresh(core: Arc<Core>, id: String) -> Vec<Value> {
    let Some(r) = rt(&core, &id) else { return vec![] };
    let Some((client, sid)) = r.lock().unwrap().active() else { return vec![] };
    if let Ok(raw) = client.messages(&sid).await {
        let msgs = simplify_messages(&raw);
        r.lock().unwrap().messages = msgs.clone();
        core.send("orch:messages", json!({ "id": id, "messages": msgs }));
    }
    let out = r.lock().unwrap().messages.clone();
    out
}

/// `messages(id)`.
pub fn messages(core: &Core, id: &str) -> Vec<Value> {
    rt(core, id).map(|r| r.lock().unwrap().messages.clone()).unwrap_or_default()
}

/// `send(id, text)`: a user message (starts a new task).
pub async fn send(core: Arc<Core>, id: String, text: String) -> Result<Value, String> {
    let not_running = || "Orchestrator is not running".to_string();
    let r = rt(&core, &id).ok_or_else(not_running)?;
    let (client, sid) = {
        let mut g = r.lock().unwrap();
        if g.client.is_none() || g.state == "stopped" || g.state == "error" {
            return Err(not_running());
        }
        g.rounds = 0;
        if g.state == "paused" {
            g.state = "idle".into();
        }
        (g.client.clone().unwrap(), g.session_id.clone())
    };
    client.prompt(&sid, &text).await?;
    let name = get_orch(&core, &id).map(|o| name_of(&o)).unwrap_or_default();
    let short: String = text.chars().take(200).collect();
    core.audit.add(json!({ "source": "orchestrator", "action": "user-input", "detail": format!("{name}: {short}") }));
    refresh_soon(&core, &id);
    emit(&core);
    Ok(Value::Null)
}

/// The `session:status` hook (`{id, status, prev, reason}`): a watched session became idle.
pub fn on_session_status(core: &Arc<Core>, payload: &Value) {
    let prev = s(payload, "prev");
    if s(payload, "status") != "waiting" || !(prev == "working" || prev == "starting") {
        return;
    }
    let Some(sess) = sessions::manager(core).get(s(payload, "id")) else { return };
    let b = sess.base();
    let (name, had_input) = {
        let st = b.state();
        (st.name.clone(), st.had_input)
    };
    if b.kind == "terminal" && !had_input {
        return; // ignore the initial prompt of a fresh shell
    }
    let key = format!("{}/{name}", b.project_id);
    let targets: Vec<String> = all(core)
        .iter()
        .filter(|o| watched(o).contains(&key))
        .map(|o| s(o, "id").to_string())
        .filter(|oid| accepts_events(core, oid))
        .collect();
    if targets.is_empty() {
        return;
    }
    if b.kind == "terminal" {
        let out = js_string(get(&sess.read_output(40, None), "text"));
        for oid in targets {
            queue_event(core, &oid, &key, out.clone());
        }
        return;
    }
    let c = core.clone();
    spawn(async move {
        let out = last_assistant_text(&sess).await;
        for oid in targets {
            if accepts_events(&c, &oid) {
                queue_event(&c, &oid, &key, out.clone());
            }
        }
    });
}

fn accepts_events(core: &Core, id: &str) -> bool {
    rt(core, id).is_some_and(|r| !matches!(r.lock().unwrap().state.as_str(), "stopped" | "error" | "starting"))
}

/// `s.lastAssistantText()` of an agent session: asked through `agent_call`, else its latest output.
async fn last_assistant_text(sess: &sessions::SessionRef) -> String {
    if let Some(f) = sess.clone().agent_call("lastAssistantText", Args(vec![])) {
        if let Ok(v) = f.await {
            match &v {
                Value::String(t) => return t.clone(),
                Value::Object(_) if get(&v, "text").is_string() => return js_string(get(&v, "text")),
                _ => {}
            }
        }
    }
    js_string(get(&sess.read_output(40, None), "text"))
}

/// Queues the output of a session that became idle and delivers it when the orchestrator is free.
pub fn queue_event(core: &Arc<Core>, id: &str, key: &str, output: String) {
    let Some(r) = rt(core, id) else { return };
    let label = key_label(core, key);
    {
        let mut g = r.lock().unwrap();
        g.queue.retain(|e| e.key != key);
        g.queue.push(QEvent { key: key.into(), label, output });
    }
    let (c, oid) = (core.clone(), id.to_string());
    spawn(drain(c, oid));
    emit(core);
}

fn tail_chars(s: &str, n: usize) -> &str {
    let count = s.chars().count();
    if count <= n {
        return s;
    }
    let skip = s.char_indices().nth(count - n).map(|(i, _)| i).unwrap_or(0);
    &s[skip..]
}

/// `_drain(id)`: sends the queued events as one prompt.
pub async fn drain(core: Arc<Core>, id: String) {
    let Some(r) = rt(&core, &id) else { return };
    let Some(o) = get_orch(&core, &id) else { return };
    let max = js_number(get(&o, "maxRounds")).unwrap_or(20.0);
    let max_text = js_string(get(&o, "maxRounds"));
    let name = name_of(&o);
    enum Next {
        Pause(String),
        Send(Arc<dyn OrchClient>, String, String, Vec<String>, u64),
    }
    let next = {
        let mut g = r.lock().unwrap();
        if g.busy || g.state != "idle" || g.queue.is_empty() || g.sending {
            return;
        }
        if g.rounds as f64 >= max {
            g.state = "paused".into();
            let err = format!("Maximum of {max_text} rounds reached — paused");
            g.error = Some(err.clone());
            Next::Pause(err)
        } else {
            let Some(client) = g.client.clone() else { return };
            let events: Vec<QEvent> = std::mem::take(&mut g.queue);
            let text = events
                .iter()
                .map(|e| {
                    format!(
                        "[TermClaw event] Session \"{}\" is now waiting (finished or waiting for input).\nLast output:\n```\n{}\n```",
                        e.label,
                        tail_chars(&e.output, 6000)
                    )
                })
                .collect::<Vec<_>>()
                .join("\n\n");
            g.rounds += 1;
            g.sending = true;
            g.busy = true;
            Next::Send(client, g.session_id.clone(), text, events.into_iter().map(|e| e.label).collect(), g.rounds)
        }
    };
    match next {
        Next::Pause(err) => {
            core.audit.add(json!({ "source": "orchestrator", "action": "max-rounds", "detail": name }));
            core.notify(&format!("Orchestrator {name} paused"), &err, None);
        }
        Next::Send(client, sid, text, labels, round) => {
            let res = client.prompt(&sid, &text).await;
            match res {
                Ok(_) => {
                    let detail = format!("{name} ← {} (round {round}/{max_text})", labels.join(", "));
                    core.audit.add(json!({ "source": "orchestrator", "action": "event", "detail": detail }));
                }
                Err(e) => {
                    let mut g = r.lock().unwrap();
                    g.busy = false;
                    g.error = Some(e);
                }
            }
            r.lock().unwrap().sending = false;
        }
    }
    emit(&core);
}

/// `pause(id)`.
pub fn pause(core: &Arc<Core>, id: &str) {
    let Some(r) = rt(core, id) else { return };
    {
        let mut g = r.lock().unwrap();
        if g.state == "stopped" {
            return;
        }
        g.state = "paused".into();
    }
    let name = get_orch(core, id).map(|o| name_of(&o)).unwrap_or_default();
    core.audit.add(json!({ "source": "orchestrator", "action": "pause", "detail": name }));
    emit(core);
}

/// `resume(id)`.
pub fn resume(core: &Arc<Core>, id: &str) {
    let Some(r) = rt(core, id) else { return };
    {
        let mut g = r.lock().unwrap();
        if g.state != "paused" {
            return;
        }
        g.state = if g.busy { "running" } else { "idle" }.into();
        g.error = None;
        g.rounds = 0;
    }
    let name = get_orch(core, id).map(|o| name_of(&o)).unwrap_or_default();
    core.audit.add(json!({ "source": "orchestrator", "action": "resume", "detail": name }));
    emit(core);
    spawn(drain(core.clone(), id.to_string()));
}

/// `interrupt(id)`.
pub async fn interrupt(core: Arc<Core>, id: String) {
    let Some(r) = rt(&core, &id) else { return };
    let active = r.lock().unwrap().active();
    if let Some((client, sid)) = active {
        let _ = client.interrupt(&sid).await;
    }
}

/// `stop(id)`.
pub fn stop(core: &Arc<Core>, id: &str) {
    let Some(r) = rt(core, id) else { return };
    let (interrupt, server, token) = {
        let mut g = r.lock().unwrap();
        g.state = "stopped".into();
        let interrupt = if g.busy { g.active() } else { None };
        g.queue.clear();
        g.busy = false;
        if let Some(h) = g.refresh.take() {
            h.abort();
        }
        (interrupt, g.server.clone(), g.token.clone())
    };
    if let Some((client, sid)) = interrupt {
        spawn(async move {
            let _ = client.interrupt(&sid).await;
        });
    }
    if let Some(sv) = server {
        sv.stop();
    }
    if let (Some(t), Some(b)) = (token, bridge(core)) {
        b.drop_internal_token(core, &t);
    }
    if let Some(o) = get_orch(core, id) {
        core.audit.add(json!({ "source": "orchestrator", "action": "stop", "detail": name_of(&o) }));
    }
    emit(core);
}

/// `shutdown()`: stops every orchestrator.
pub fn shutdown(core: &Arc<Core>) {
    let ids: Vec<String> = mgr(core).runtime.lock().unwrap().keys().cloned().collect();
    for id in ids {
        stop(core, &id);
    }
}

/// Installs an idle runtime with a fake client (tests).
#[cfg(test)]
pub(crate) fn install_test_runtime(core: &Core, id: &str, client: Arc<dyn OrchClient>, session_id: &str) {
    let mut r = Runtime::new();
    r.state = "idle".into();
    r.client = Some(client);
    r.session_id = session_id.into();
    mgr(core).runtime.lock().unwrap().insert(id.into(), Arc::new(Mutex::new(r)));
}

#[cfg(test)]
pub(crate) fn set_test_state(core: &Core, id: &str, state: &str, busy: bool) {
    if let Some(r) = rt(core, id) {
        let mut g = r.lock().unwrap();
        g.state = state.into();
        g.busy = busy;
    }
}

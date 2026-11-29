//! AgentSession (kind "agent"): OpenCode in server mode, controlled over its HTTP API instead of
//! terminal text. Port of `src/main/agent.js`.
use crate::acp_conn::code_str;
use crate::common::{abort, after, approval_policy, head, log_time, next_activity, project_host, running_label, spawn, subject_of, tail};
use futures::future::BoxFuture;
use futures::FutureExt;
use regex::Regex;
use serde_json::{json, Value};
use std::any::Any;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use termclaw_core::api::{ApiResult, Args};
use termclaw_core::connect::{self, shq, Spec, SSH_BIN};
use termclaw_core::core::Core;
use termclaw_core::sessions::{self, Base, Session};
use termclaw_core::util::{self, get, js_string, num, s, truthy};
use termclaw_opencode::{compute_usage, messages_to_text, normalize_tokens, simplify_messages, LocalOpenCodeServer, OpenCodeClient};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

const READ_ACTIONS: &[&str] = &["read", "glob", "grep", "list", "ls", "find", "search", "webfetch", "websearch", "fetch", "think", "todoread", "question"];

fn tool_brief(input: &Value) -> String {
    if !truthy(input) {
        return String::new();
    }
    if let Some(t) = input.as_str() {
        return head(t, 60);
    }
    subject_of(input, &["filePath", "file_path", "path", "command", "cmd", "pattern", "query", "url", "description"])
}

fn slash_builtins() -> Value {
    json!([
        { "name": "model", "description": "Choose the model for this session" },
        { "name": "compact", "description": "Summarize the conversation to free up context" },
        { "name": "new", "description": "Start a new conversation" },
        { "name": "stop", "description": "Interrupt the current run" },
        { "name": "shell", "description": "Run a shell command in the project (also: !command)", "args": "<command>" },
        { "name": "login", "description": "Log in to a provider (opens a terminal)" },
        { "name": "help", "description": "Show available commands" },
    ])
}

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap_or(0.0)
}

/// `this._normalizePermission(raw)`.
fn normalize_permission(raw: &Value) -> Value {
    let id = if truthy(get(raw, "id")) { get(raw, "id").clone() } else { get(raw, "requestID").clone() };
    let action = ["action", "permission"].iter().map(|k| get(raw, k)).find(|v| truthy(v)).cloned().unwrap_or_else(|| json!("tool"));
    let action_s = js_string(&action);
    let patterns = if raw.get("resources").is_some_and(Value::is_array) { arr(get(raw, "resources")) } else { arr(get(raw, "patterns")) };
    let title = if patterns.is_empty() {
        action_s.clone()
    } else {
        format!("{action_s}: {}", patterns.iter().map(js_string).collect::<Vec<_>>().join(", "))
    };
    let kind = if READ_ACTIONS.contains(&action_s.to_lowercase().as_str()) { "read" } else { "execute" };
    let meta = get(raw, "metadata");
    let input = if !patterns.is_empty() {
        util::spread(&json!({ "action": action, "resources": patterns }), if meta.is_object() { meta } else { &Value::Null })
    } else if truthy(meta) {
        meta.clone()
    } else {
        Value::Null
    };
    json!({
        "id": id,
        "title": title,
        "kind": kind,
        "action": action,
        "input": input,
        "options": [
            { "id": "once", "name": "Allow once", "kind": "allow_once" },
            { "id": "always", "name": "Always allow", "kind": "allow_always" },
            { "id": "reject", "name": "Deny", "kind": "reject_once" },
        ],
    })
}

/// `_mergeStepUsage` on a previous usage value (None = nothing to merge).
fn merge_step_usage(prev: &Value, tokens: &Value, cost: &Value, count_turn: bool, context_limit: f64) -> Option<Value> {
    let tok = normalize_tokens(tokens);
    if tok.is_none() && !cost.is_number() {
        return None;
    }
    let prev = if prev.is_object() { prev.clone() } else { json!({}) };
    let used = match &tok {
        Some(t) => t.input + t.cache_read + t.cache_write + t.output + t.reasoning,
        None => f(get(&prev, "used")),
    };
    let prev_cost = get(get(&prev, "cost"), "amount").as_f64().unwrap_or(0.0);
    let next_cost = cost.as_f64().map(|c| prev_cost + c).unwrap_or(prev_cost);
    let size = if context_limit != 0.0 { context_limit } else { f(get(&prev, "size")) };
    let t = tok.unwrap_or_default();
    let add = |k: &str, x: f64| num(f(get(&prev, k)) + x);
    let mut next = json!({
        "used": num(used),
        "size": num(size),
        "inputTokens": add("inputTokens", t.input),
        "outputTokens": add("outputTokens", t.output),
        "reasoningTokens": add("reasoningTokens", t.reasoning),
        "cacheReadTokens": add("cacheReadTokens", t.cache_read),
        "cacheWriteTokens": add("cacheWriteTokens", t.cache_write),
        "totalTokens": add("totalTokens", t.total),
        "turns": add("turns", if count_turn { 1.0 } else { 0.0 }),
    });
    if cost.is_number() || truthy(get(&prev, "cost")) {
        next["cost"] = json!({ "amount": num(next_cost), "currency": "USD" });
    }
    Some(util::spread(&prev, &next))
}

/// `_mergeSessionUsage` on a previous usage value.
fn merge_session_usage(prev: &Value, tokens: &Value, cost: &Value, context_limit: f64) -> Option<Value> {
    let tok = normalize_tokens(tokens);
    if tok.is_none() && !cost.is_number() {
        return None;
    }
    let prev = if prev.is_object() { prev.clone() } else { json!({}) };
    let size = if context_limit != 0.0 { context_limit } else { f(get(&prev, "size")) };
    let mut next = json!({ "size": num(size) });
    if let Some(t) = tok {
        let max = |k: &str, x: f64| num(f(get(&prev, k)).max(x));
        let used = if truthy(get(&prev, "used")) { get(&prev, "used").clone() } else { num(t.input + t.cache_read + t.cache_write) };
        next = util::spread(
            &next,
            &json!({
                "inputTokens": max("inputTokens", t.input),
                "outputTokens": max("outputTokens", t.output),
                "reasoningTokens": max("reasoningTokens", t.reasoning),
                "cacheReadTokens": max("cacheReadTokens", t.cache_read),
                "cacheWriteTokens": max("cacheWriteTokens", t.cache_write),
                "totalTokens": max("totalTokens", t.total),
                "used": used,
            }),
        );
    }
    if let Some(c) = cost.as_f64() {
        next["cost"] = json!({ "amount": num(c), "currency": "USD" });
    }
    Some(util::spread(&prev, &next))
}

/// `{ text, thought, tools: Map, compaction }` of the running execution.
#[derive(Default, Clone)]
struct LiveState {
    text: String,
    thought: String,
    /// Insertion-ordered like a JS Map.
    tools: Vec<(String, Value)>,
    compaction: String,
}

impl LiveState {
    fn tool(&mut self, id: &str) -> Option<&mut Value> {
        self.tools.iter_mut().find(|(k, _)| k == id).map(|(_, v)| v)
    }
    fn set_tool(&mut self, id: String, tool: Value) {
        match self.tools.iter_mut().find(|(k, _)| *k == id) {
            Some(slot) => slot.1 = tool,
            None => self.tools.push((id, tool)),
        }
    }
    fn payload(&self) -> Value {
        if self.text.is_empty() && self.thought.is_empty() && self.tools.is_empty() && self.compaction.is_empty() {
            return Value::Null;
        }
        json!({
            "text": self.text,
            "thought": self.thought,
            "tools": self.tools.iter().map(|(_, v)| v.clone()).collect::<Vec<_>>(),
            "compaction": self.compaction,
        })
    }
}

#[derive(Default)]
struct AgentState {
    agent_session_id: Option<String>,
    chosen_model: Value,
    approval: String,
    messages: Vec<Value>,
    live: String,
    live_state: Option<LiveState>,
    usage: Value,
    context_limit: f64,
    activity: Value,
    plan: Value,
    title: String,
    agents_list: Vec<Value>,
    active_agent: String,
    permission: Value,
    pending_permissions: Vec<Value>,
    question: Value,
    pending_questions: Vec<Value>,
    /// Kill switches of helper processes (ssh port forward).
    procs: Vec<oneshot::Sender<()>>,
    client: Option<OpenCodeClient>,
    server: Option<LocalOpenCodeServer>,
    log: Vec<String>,
    closed: bool,
    gen: u64,
    tmux_name: Option<String>,
    model_ref: Value,
    model: String,
    upd_timer: Option<AbortHandle>,
    live_timer: Option<AbortHandle>,
    refresh_timer: Option<AbortHandle>,
}

pub struct AgentSession {
    me: Weak<AgentSession>,
    base: Base,
    project0: Value,
    agent_key: String,
    remote_port: u64,
    st: Mutex<AgentState>,
}

fn random_key() -> String {
    use base64::Engine;
    use rand::RngCore;
    let mut b = [0u8; 18];
    rand::thread_rng().fill_bytes(&mut b);
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b)
}

impl AgentSession {
    pub fn new(core: &Arc<Core>, project: &Value, opts: &Value) -> Arc<AgentSession> {
        use rand::Rng;
        let base = Base::new(core, s(project, "id"), &util::spread(opts, &json!({ "kind": "agent" })));
        if base.state().disconnected {
            base.state().status = "disconnected".into();
        }
        // Stable per-session values so a restarted app can re-attach to a still running remote server.
        let agent_key = Some(s(opts, "agentKey").to_string()).filter(|k| !k.is_empty()).unwrap_or_else(random_key);
        let remote_port = get(opts, "remotePort").as_u64().filter(|p| *p != 0).unwrap_or_else(|| 20000 + rand::thread_rng().gen_range(0..30000));
        let st = AgentState {
            agent_session_id: Some(s(opts, "agentSessionId").to_string()).filter(|x| !x.is_empty()),
            chosen_model: if truthy(get(opts, "model")) { get(opts, "model").clone() } else { Value::Null },
            approval: approval_policy(get(opts, "approval")),
            plan: json!([]),
            ..Default::default()
        };
        Arc::new_cyclic(|me| AgentSession { me: me.clone(), base, project0: project.clone(), agent_key, remote_port, st: Mutex::new(st) })
    }

    fn st(&self) -> MutexGuard<'_, AgentState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn core(&self) -> Option<Arc<Core>> {
        self.base.core()
    }

    fn project(&self) -> Value {
        self.base.project().unwrap_or_else(|| self.project0.clone())
    }

    fn host(&self, project: &Value) -> Option<Value> {
        self.core().and_then(|c| project_host(&c, project))
    }

    fn not_connected(&self) -> String {
        format!("Agent {} is not connected", self.base.name())
    }

    /// Client and OpenCode session id, or the "not connected" error.
    fn connected(&self) -> Result<(OpenCodeClient, String), String> {
        let st = self.st();
        match (&st.client, &st.agent_session_id) {
            (Some(c), Some(id)) => Ok((c.clone(), id.clone())),
            _ => {
                drop(st);
                Err(self.not_connected())
            }
        }
    }

    pub fn agent_key(&self) -> &str {
        &self.agent_key
    }
    pub fn remote_port(&self) -> u64 {
        self.remote_port
    }
    pub fn agent_session_id(&self) -> Option<String> {
        self.st().agent_session_id.clone()
    }
    pub fn messages(&self) -> Value {
        Value::Array(self.st().messages.clone())
    }
    pub fn usage(&self) -> Value {
        self.st().usage.clone()
    }
    pub fn activity(&self) -> Value {
        self.st().activity.clone()
    }
    pub fn approval(&self) -> String {
        self.st().approval.clone()
    }
    pub fn permission_info(&self) -> Value {
        self.st().permission.clone()
    }
    pub fn question_info(&self) -> Value {
        self.st().question.clone()
    }
    /// Current streaming text (`this.live`).
    pub fn live(&self) -> String {
        self.st().live.clone()
    }

    // ---------- events ----------

    fn emit_agent(&self, channel: &str, field: &str, value: Value) {
        if let Some(c) = self.core() {
            sessions::emit_agent(&c, channel, &self.base.id, field, value);
        }
    }

    fn persist_open(&self) {
        if let Some(c) = self.core() {
            sessions::manager(&c).persist_open(&c, &self.base.project_id);
        }
    }

    fn log(&self, line: &str) {
        {
            let mut st = self.st();
            st.log.push(format!("{} {line}", log_time()));
            if st.log.len() > 200 {
                st.log.remove(0);
            }
        }
        self.emit_agent("agent:log", "line", json!(line));
    }

    pub fn get_log(&self) -> Vec<String> {
        self.st().log.clone()
    }

    fn set_activity(&self, phase: &str, detail: &str, extra: Value) {
        if phase.is_empty() || phase == "idle" {
            {
                let mut st = self.st();
                if st.activity.is_null() {
                    return;
                }
                st.activity = Value::Null;
            }
            self.emit_update(true);
            return;
        }
        {
            let mut st = self.st();
            st.activity = next_activity(&st.activity, phase, detail, extra);
        }
        self.emit_update(false);
    }

    fn idle(&self) {
        self.set_activity("idle", "", json!({}));
    }

    /// `session:updated` now, or at most every 150 ms.
    fn emit_update(&self, now: bool) {
        if now {
            abort(&mut self.st().upd_timer);
            if let Some(c) = self.core() {
                sessions::emit_updated(&c, &self.base.id);
            }
            return;
        }
        let mut st = self.st();
        if st.upd_timer.is_some() {
            return;
        }
        let w = self.me.clone();
        st.upd_timer = Some(after(150, move || {
            if let Some(me) = w.upgrade() {
                me.st().upd_timer = None;
                if let Some(c) = me.core() {
                    sessions::emit_updated(&c, &me.base.id);
                }
            }
        }));
    }

    /// Runs `f` on the live state (created when missing).
    fn with_live<R>(&self, f: impl FnOnce(&mut LiveState) -> R) -> R {
        let mut st = self.st();
        f(st.live_state.get_or_insert_with(LiveState::default))
    }

    fn emit_live(&self, now: bool) {
        abort(&mut self.st().live_timer);
        if now {
            self.fire_live();
            return;
        }
        let w = self.me.clone();
        let h = after(80, move || {
            if let Some(me) = w.upgrade() {
                me.fire_live();
            }
        });
        self.st().live_timer = Some(h);
    }

    fn fire_live(&self) {
        let payload = {
            let mut st = self.st();
            let (payload, text) = match &st.live_state {
                Some(ls) => (ls.payload(), ls.text.clone()),
                None => (Value::Null, String::new()),
            };
            st.live = text;
            payload
        };
        self.emit_agent("agent:live", "text", payload);
    }

    // ---------- connection ----------

    fn do_start(&self) {
        if self.base.state().disconnected {
            return;
        }
        let gen = {
            let mut st = self.st();
            st.closed = false;
            st.gen += 1;
            st.gen
        };
        let Some(me) = self.me.upgrade() else { return };
        spawn(async move { me.start_async(gen).await });
    }

    async fn start_async(self: Arc<Self>, gen: u64) {
        self.base.set_status("starting", "");
        self.set_activity("connecting", "Starting OpenCode server…", json!({}));
        self.base.state().error = Value::Null;
        if let Err(e) = self.start_inner(gen).await {
            if self.base.state().disconnected || self.st().gen != gen {
                return;
            }
            self.base.state().error = json!(e);
            self.idle();
            self.log(&format!("error: {e}"));
            self.base.set_status("error", &e);
            self.emit_update(true);
        }
    }

    async fn start_inner(self: &Arc<Self>, gen: u64) -> Result<(), String> {
        let client = self.connect(gen).await?;
        {
            let mut st = self.st();
            if st.gen != gen || st.closed {
                drop(st);
                client.close();
                return Ok(());
            }
            st.client = Some(client.clone());
        }
        let w = self.me.clone();
        client.on(move |ev| {
            let Some(me) = w.upgrade() else { return };
            match ev {
                termclaw_opencode::ClientEvent::Event(v) => me.on_event(v),
                termclaw_opencode::ClientEvent::StreamError(e) => me.log(&format!("event stream: {e}")),
                termclaw_opencode::ClientEvent::Connected => {}
            }
        });
        let existing = self.st().agent_session_id.clone();
        if let Some(id) = existing {
            if client.get_session(&id).await.is_err() {
                self.st().agent_session_id = None;
            }
        }
        if self.st().agent_session_id.is_none() {
            let sess = client.create_session(None).await?;
            self.st().agent_session_id = Some(js_string(get(&sess, "id")));
            self.persist_open();
        }
        let sid = self.st().agent_session_id.clone().unwrap_or_default();
        let command = self.base.state().command.clone();
        if !command.is_empty() {
            let _ = client.set_instructions(&sid, "termclaw-start", &command).await;
        }
        let chosen = self.st().chosen_model.clone();
        if truthy(&chosen) {
            let variant = s(&chosen, "variant");
            if let Err(e) = client.set_model(&sid, &chosen, Some(variant).filter(|v| !v.is_empty())).await {
                self.log(&format!("could not apply model {}/{}: {e}", js_string(get(&chosen, "providerID")), js_string(get(&chosen, "id"))));
            }
        }
        let active = client.active().await.unwrap_or_else(|_| json!({}));
        let busy = truthy(get(&active, &sid));
        self.base.set_status(if busy { "working" } else { "waiting" }, "api");
        if busy {
            self.set_activity("thinking", "Working…", json!({}));
        } else {
            self.idle();
        }
        self.refresh_model().await;
        self.refresh_agents().await;
        self.sync_pending().await;
        self.refresh().await;
        self.log(&format!("connected to OpenCode at {}", client.url()));
        Ok(())
    }

    async fn connect(self: &Arc<Self>, gen: u64) -> Result<OpenCodeClient, String> {
        let project = self.project();
        let host = self.host(&project);
        let agent_cmd = Some(s(&project, "agentCommand")).filter(|c| !c.is_empty()).unwrap_or("opencode").to_string();
        let dir = connect::project_dir(&project, host.as_ref());

        if s(&project, "type") == "local" {
            let conf = self.core().map(|c| termclaw_opencode::configured_path(&c)).unwrap_or_default();
            let want = if !conf.is_empty() {
                conf
            } else if agent_cmd != "opencode" {
                agent_cmd.clone()
            } else {
                String::new()
            };
            let bin = tokio::task::spawn_blocking(move || termclaw_opencode::find_opencode(Some(want.as_str()).filter(|x| !x.is_empty())))
                .await
                .map_err(|e| e.to_string())?;
            let cwd = if dir.is_empty() { connect::home() } else { connect::expand_home(&dir) };
            let server = LocalOpenCodeServer::new(bin, cwd);
            let mut rx = server.subscribe();
            let w = self.me.clone();
            spawn(async move {
                if let Ok(termclaw_opencode::ServerEvent::Exit(code)) = rx.recv().await {
                    if let Some(me) = w.upgrade() {
                        me.log(&format!("opencode exited {}", code_str(code)));
                        let closed = me.st().closed || me.st().gen != gen;
                        if !closed {
                            me.base.set_status("error", "OpenCode exited");
                        }
                    }
                }
            });
            self.st().server = Some(server.clone());
            return server.start().await;
        }

        // Remote (ssh) or WSL: run `opencode serve` inside tmux on the target, reach it through localhost.
        let name = format!("{}-oc", connect::tmux_name(&project, &self.base.name()));
        self.st().tmux_name = Some(name.clone());
        let target = termclaw_coding_agents::Target::new(&project, host.as_ref());
        let started = self.start_remote(&target, &name, &agent_cmd, &dir, false).await?;

        let client = if s(&project, "type") == "wsl" {
            // WSL2 forwards localhost ports to Windows.
            OpenCodeClient::new(&format!("http://127.0.0.1:{}", self.remote_port), &self.agent_key)
        } else {
            let t = connect::resolve_target(&project, host.as_ref());
            let local_port = termclaw_opencode::free_port().map_err(|e| e.to_string())?;
            let mut args = vec!["-N".to_string()];
            args.extend(connect::batch_opts(&project, host.as_ref()));
            args.extend(["-o".to_string(), "ExitOnForwardFailure=yes".to_string()]);
            args.extend(connect::ssh_base_args(&project, &t));
            args.extend(["-L".to_string(), format!("127.0.0.1:{local_port}:127.0.0.1:{}", self.remote_port), connect::ssh_dest(&t)?]);
            let mut cmd = Spec::new(SSH_BIN, args).with_env(connect::auth_env(&project, host.as_ref())).tokio_command();
            cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
            let (kill_tx, kill_rx) = oneshot::channel::<()>();
            self.st().procs.push(kill_tx);
            let w = self.me.clone();
            match cmd.spawn() {
                Ok(mut child) => {
                    spawn(async move {
                        tokio::select! {
                            _ = child.wait() => {}
                            _ = kill_rx => {
                                let _ = child.start_kill();
                                let _ = child.wait().await;
                            }
                        }
                        report_forward_closed(&w, gen);
                    });
                }
                Err(_) => report_forward_closed(&w, gen),
            }
            OpenCodeClient::new(&format!("http://127.0.0.1:{local_port}"), &self.agent_key)
        };
        let first = client.wait_ready(if started == "running" { 8000 } else { 45000 }, || true).await;
        if let Err(e) = first {
            if started == "running" {
                // A tmux session from an earlier run (other port or password): replace it once.
                self.log("existing OpenCode tmux session not reachable, restarting it");
                self.start_remote(&target, &name, &agent_cmd, &dir, true).await?;
                if let Err(e2) = client.wait_ready(45000, || true).await {
                    return Err(self.remote_failure(&target, &name, &e2).await);
                }
            } else {
                return Err(self.remote_failure(&target, &name, &e).await);
            }
        }
        client.spawn_event_stream();
        Ok(client)
    }

    /// Starts `opencode serve` in a tmux session on the target. Resolves the binary with the user's
    /// PATH, checks for OpenCode v2 and tmux, and logs the server output to a file for error
    /// reports. Returns "started" or "running".
    async fn start_remote(&self, target: &termclaw_coding_agents::Target, name: &str, agent_cmd: &str, dir: &str, restart: bool) -> Result<&'static str, String> {
        let d = connect::posix_dir(dir);
        let log = format!("$HOME/.cache/termclaw/{name}.log");
        let cd = if d.is_empty() { String::new() } else { format!("cd {} && ", d.replace('"', "\\\"")) };
        let script = [
            target.preamble(),
            format!("BIN=$(command -v {} 2>/dev/null)", shq(agent_cmd)),
            r#"case "$BIN" in '') echo "@@ERR notfound"; exit 0 ;; /mnt/[a-z]/*) echo "@@ERR windows $BIN"; exit 0 ;; esac"#.to_string(),
            r#"echo "@@BIN $BIN""#.to_string(),
            r#"echo "@@VERSION $("$BIN" --version 2>&1 </dev/null | head -n 1)""#.to_string(),
            r#"command -v tmux >/dev/null 2>&1 || { echo "@@ERR notmux"; exit 0; }"#.to_string(),
            r#"mkdir -p "$HOME/.cache/termclaw""#.to_string(),
            if restart { format!("tmux kill-session -t {} 2>/dev/null; sleep 0.5", shq(&format!("={name}"))) } else { ":".to_string() },
            format!(r#"if tmux has-session -t {} 2>/dev/null; then echo "@@RUNNING"; else"#, shq(&format!("={name}"))),
            format!(
                r#"  tmux new-session -d -s {} "{cd}OPENCODE_SERVER_PASSWORD={} exec \"$BIN\" serve --hostname 127.0.0.1 --port {} > \"{log}\" 2>&1" && echo "@@STARTED" || echo "@@ERR tmuxfail""#,
                shq(name),
                shq(&self.agent_key),
                self.remote_port
            ),
            "fi".to_string(),
        ]
        .join("\n");
        let r = target.run(&script, 60000).await;
        let lines: Vec<&str> = r.out.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
        let line = |tag: &str| lines.iter().find(|l| l.starts_with(tag)).map(|l| l[tag.len()..].trim().to_string()).unwrap_or_default();
        let project = self.project();
        let where_ = if s(&project, "type") == "wsl" {
            format!("in WSL ({})", Some(s(&project, "wslDistro")).filter(|d| !d.is_empty()).unwrap_or("default distribution"))
        } else {
            "on the remote host".to_string()
        };
        if let Some(err) = lines.iter().find(|l| l.starts_with("@@ERR ")) {
            static RE: OnceLock<Regex> = OnceLock::new();
            let re = RE.get_or_init(|| Regex::new(r"^@@ERR (\S+)\s*(.*)$").expect("regex"));
            let (kind, extra) = re.captures(err).map(|c| (c[1].to_string(), c[2].to_string())).unwrap_or_default();
            return Err(match kind.as_str() {
                "notfound" => format!(
                    "\"{agent_cmd}\" was not found {where_}. Install OpenCode v2 there (Agents ▾ → Install OpenCode) or set the agent command in the project settings."
                ),
                "windows" => format!("Only the Windows OpenCode was found ({extra}). Install OpenCode for Linux inside WSL (Agents ▾ → Install OpenCode)."),
                "notmux" => format!("tmux is not installed {where_}; agent sessions run OpenCode inside tmux."),
                _ => format!("Could not start the tmux session {where_}."),
            });
        }
        if !r.out.contains("@@BIN ") {
            let src = if r.err.is_empty() { &r.out } else { &r.err };
            return Err(format!("Could not run commands {where_}: {}", head(src.trim(), 300)));
        }
        let version = line("@@VERSION ");
        static VER: OnceLock<Regex> = OnceLock::new();
        let major = VER
            .get_or_init(|| Regex::new(r"(\d+)\.\d+").expect("regex"))
            .captures(&version)
            .and_then(|c| c[1].parse::<u64>().ok())
            .unwrap_or(0);
        if major != 0 && major < 2 {
            return Err(format!("OpenCode {version} found {where_}; agent sessions need OpenCode v2 (Agents ▾ → Install OpenCode installs v2)."));
        }
        let running = r.out.contains("@@RUNNING");
        self.log(&format!("OpenCode {version} at {} {}", line("@@BIN "), if running { "(already running)" } else { "(started)" }));
        Ok(if running { "running" } else { "started" })
    }

    /// An error message with the end of the server log and whether the tmux session still runs.
    async fn remote_failure(&self, target: &termclaw_coding_agents::Target, name: &str, err: &str) -> String {
        let script = [
            format!(r#"if tmux has-session -t {} 2>/dev/null; then echo "@@ALIVE"; fi"#, shq(&format!("={name}"))),
            format!(r#"tail -n 15 "$HOME/.cache/termclaw/{name}.log" 2>/dev/null"#),
        ]
        .join("\n");
        let r = target.run(&script, 30000).await;
        let alive = r.out.contains("@@ALIVE");
        let log = r.out.replacen("@@ALIVE", "", 1).trim().to_string();
        format!(
            "OpenCode did not answer on port {} ({err}). {}{}",
            self.remote_port,
            if alive { "The server is running but not reachable through the tunnel." } else { "The server process exited." },
            if log.is_empty() { String::new() } else { format!("\nServer log (~/.cache/termclaw/{name}.log):\n{log}") }
        )
    }

    // ---------- OpenCode events ----------

    fn on_event(&self, ev: &Value) {
        let data = if truthy(get(ev, "data")) {
            get(ev, "data")
        } else if truthy(get(ev, "properties")) {
            get(ev, "properties")
        } else {
            &Value::Null
        };
        let sid = if truthy(get(data, "sessionID")) { get(data, "sessionID") } else { get(get(data, "info"), "sessionID") };
        let mine = self.st().agent_session_id.clone();
        match (sid.as_str(), mine.as_deref()) {
            (Some(a), Some(b)) if a == b => {}
            _ => return,
        }
        // OpenCode 1.18+ names the events `session.next.*` and sends no `session.execution.*`:
        // a turn starts with `session.next.prompted` and has ended when the session is no longer
        // listed in `/api/session/active` after a step ended or failed.
        let raw_type = s(ev, "type");
        let next = raw_type.strip_prefix("session.next.").map(|r| format!("session.{r}"));
        let t = next.as_deref().unwrap_or(raw_type);
        if next.is_some() && matches!(t, "session.step.ended" | "session.step.failed") {
            self.check_turn_end_later();
        }
        let t = if t == "session.prompted" { "session.execution.started" } else { t };
        self.base.state().last_output_at = util::now_ms();
        let str_of = |k: &str| s(data, k).to_string();
        match t {
            "session.execution.started" => {
                self.st().live_state = Some(LiveState::default());
                self.base.set_status("working", "api");
                self.set_activity("thinking", "Waiting for model…", json!({}));
                self.emit_live(true);
            }
            "session.execution.succeeded" | "session.execution.failed" | "session.execution.interrupted" => {
                self.end_turn(t.rsplit('.').next().unwrap_or(""));
            }
            "session.step.started" => {
                let waiting = {
                    let mut st = self.st();
                    st.live_state.get_or_insert_with(LiveState::default);
                    !st.permission.is_null() || !st.question.is_null()
                };
                if self.base.status() != "working" && !waiting {
                    self.base.set_status("working", "step");
                }
                let act = self.st().activity.clone();
                if act.is_null() || s(&act, "phase") == "retry" {
                    self.set_activity("thinking", "Thinking…", json!({}));
                }
            }
            "session.step.ended" => {
                self.merge_step(get(data, "tokens"), get(data, "cost"), true);
                self.refresh_soon();
            }
            "session.step.failed" => {
                let m = s(get(data, "error"), "message");
                self.log(&format!("step failed: {}", if m.is_empty() { "error" } else { m }));
                self.refresh_soon();
            }
            "session.reasoning.started" => {
                self.with_live(|_| ());
                self.set_activity("reasoning", "Reasoning…", json!({}));
                self.emit_live(false);
            }
            "session.reasoning.delta" => {
                let d = str_of("delta");
                self.with_live(|ls| ls.thought.push_str(&d));
                self.set_activity("reasoning", "Reasoning…", json!({}));
                self.emit_live(false);
            }
            "session.reasoning.ended" => {
                let text = str_of("text");
                self.with_live(|ls| {
                    if !text.is_empty() && ls.thought.is_empty() {
                        ls.thought = text;
                    }
                });
                self.emit_live(false);
                self.refresh_soon();
            }
            "session.text.started" => {
                self.with_live(|_| ());
                self.set_activity("responding", "Writing response…", json!({}));
                self.emit_live(false);
            }
            "session.text.delta" => {
                let d = str_of("delta");
                self.with_live(|ls| ls.text.push_str(&d));
                self.set_activity("responding", "Writing response…", json!({}));
                self.emit_live(false);
            }
            "session.text.ended" => {
                let text = str_of("text");
                self.with_live(|ls| {
                    if !text.is_empty() && ls.text.is_empty() {
                        ls.text = text;
                    }
                });
                self.emit_live(false);
                self.refresh_soon();
            }
            "session.tool.input.started" => {
                let now = util::now_ms();
                let id = Some(str_of("callID")).filter(|x| !x.is_empty()).unwrap_or_else(|| format!("call-{now}"));
                let name = Some(str_of("name")).filter(|x| !x.is_empty()).unwrap_or_else(|| "tool".into());
                let tool = json!({ "id": id, "name": name, "status": "streaming", "input": "", "result": "", "startedAt": now });
                self.with_live(|ls| ls.set_tool(id.clone(), tool));
                self.set_activity("tool", &format!("Preparing {name}…"), json!({}));
                self.emit_live(false);
            }
            "session.tool.input.delta" => {
                let (cid, d) = (str_of("callID"), str_of("delta"));
                self.with_live(|ls| {
                    if let Some(tool) = ls.tool(&cid) {
                        if s(tool, "status") == "streaming" {
                            let prev = tool["input"].as_str().unwrap_or("").to_string();
                            tool["input"] = json!(prev + &d);
                        }
                    }
                });
                self.emit_live(false);
            }
            "session.tool.input.ended" => {
                let cid = str_of("callID");
                let text = data.get("text").cloned();
                self.with_live(|ls| {
                    if let (Some(tool), Some(text)) = (ls.tool(&cid), text) {
                        if s(tool, "status") == "streaming" {
                            tool["input"] = text;
                        }
                    }
                });
                self.emit_live(false);
            }
            "session.tool.called" => {
                let now = util::now_ms();
                let id = Some(str_of("callID")).filter(|x| !x.is_empty()).unwrap_or_else(|| format!("call-{now}"));
                let input = get(data, "input").clone();
                let subj = tool_brief(&input);
                let data_name = str_of("name");
                let name = self.with_live(|ls| {
                    let prev = ls.tool(&id).map(|t| s(t, "name").to_string()).unwrap_or_default();
                    let name = [prev, data_name].into_iter().find(|x| !x.is_empty()).unwrap_or_else(|| "tool".into());
                    let mut tool = json!({ "id": id, "name": name, "status": "running", "result": "", "startedAt": now });
                    if !input.is_null() {
                        tool["input"] = input.clone();
                    }
                    ls.set_tool(id.clone(), tool);
                    name
                });
                self.set_activity("tool", &running_label("Running", &name, &subj), json!({}));
                self.emit_live(true);
            }
            "session.tool.progress" => {
                let cid = str_of("callID");
                let out = get(get(data, "metadata"), "output").as_str().map(|o| tail(o, 4000));
                let changed = self.with_live(|ls| match (ls.tool(&cid), out) {
                    (Some(tool), Some(o)) => {
                        tool["result"] = json!(o);
                        true
                    }
                    _ => false,
                });
                if changed {
                    self.emit_live(false);
                }
            }
            "session.tool.success" | "session.tool.failed" => {
                let cid = str_of("callID");
                let now = util::now_ms();
                let ok = t == "session.tool.success";
                let result = if ok {
                    let joined = arr(get(data, "content")).iter().map(|x| s(x, "text").to_string()).collect::<Vec<_>>().join("\n");
                    head(&joined, 4000)
                } else {
                    let e = get(data, "error");
                    if truthy(e) {
                        let m = s(e, "message");
                        if m.is_empty() {
                            e.to_string()
                        } else {
                            m.to_string()
                        }
                    } else {
                        "error".into()
                    }
                };
                let diff = get(get(data, "metadata"), "diff").as_str().filter(|d| ok && !d.is_empty()).map(|d| head(d, 12000));
                self.with_live(|ls| {
                    if let Some(tool) = ls.tool(&cid) {
                        tool["status"] = json!(if ok { "completed" } else { "error" });
                        tool["completedAt"] = json!(now);
                        tool["result"] = json!(result);
                        if let Some(d) = diff {
                            let path = tool_brief(get(tool, "input"));
                            tool["diffs"] = json!([{ "path": path, "unified": d }]);
                        }
                    }
                });
                self.update_tool_activity();
                self.emit_live(true);
                self.refresh_soon();
            }
            "session.compaction.started" => {
                self.with_live(|ls| ls.compaction.clear());
                self.set_activity("compacting", "Compacting context…", json!({}));
                self.emit_live(true);
            }
            "session.compaction.delta" => {
                let d = Some(str_of("text")).filter(|x| !x.is_empty()).unwrap_or_else(|| str_of("delta"));
                self.with_live(|ls| ls.compaction.push_str(&d));
                self.set_activity("compacting", "Compacting context…", json!({}));
                self.emit_live(false);
            }
            "session.compaction.ended" | "session.compaction.failed" => {
                if let Some(ls) = self.st().live_state.as_mut() {
                    ls.compaction.clear();
                }
                self.emit_live(true);
                self.refresh_soon();
            }
            "session.shell.started" => self.set_activity("shell", "Running shell command…", json!({})),
            "session.shell.ended" => self.refresh_soon(),
            "session.retry.scheduled" => {
                let m = s(get(data, "error"), "message").to_string();
                let attempt = if truthy(get(data, "attempt")) { get(data, "attempt").clone() } else { json!(1) };
                let at = if truthy(get(data, "at")) { get(data, "at").clone() } else { json!(0) };
                self.set_activity("retry", if m.is_empty() { "Retrying…" } else { &m }, json!({ "attempt": attempt, "nextAt": at }));
                self.log(&format!("retry #{}: {m}", js_string(&attempt)));
            }
            "session.usage.updated" => {
                let next = {
                    let st = self.st();
                    merge_session_usage(&st.usage, get(data, "tokens"), get(data, "cost"), st.context_limit)
                };
                if let Some(u) = next {
                    self.st().usage = u;
                    self.emit_update(false);
                }
            }
            "session.renamed" => {
                self.st().title = str_of("title");
                self.emit_update(true);
            }
            "session.agent.selected" => {
                self.st().active_agent = str_of("agent");
                self.emit_update(true);
            }
            "session.model.selected" => {
                if let Some(me) = self.me.upgrade() {
                    spawn(async move { me.refresh_model().await });
                }
            }
            "todo.updated" => {
                let plan: Vec<Value> = arr(get(data, "todos"))
                    .iter()
                    .map(|x| {
                        let content = [s(x, "content"), s(x, "title")].into_iter().find(|v| !v.is_empty()).unwrap_or("");
                        let status = Some(s(x, "status")).filter(|v| !v.is_empty()).unwrap_or("pending");
                        json!({ "content": content, "status": status, "priority": s(x, "priority") })
                    })
                    .collect();
                self.st().plan = Value::Array(plan);
                self.emit_update(true);
            }
            "permission.v2.asked" | "permission.asked" => self.on_permission_asked(data),
            "permission.v2.replied" | "permission.replied" => self.on_permission_resolved(&request_id(data)),
            "question.v2.asked" | "question.asked" => self.on_question_asked(data),
            "question.v2.replied" | "question.replied" | "question.v2.rejected" | "question.rejected" => self.on_question_resolved(&request_id(data)),
            "session.inbox.delivered" | "session.tool.ended" => self.refresh_soon(),
            _ => {}
        }
    }

    fn update_tool_activity(&self) {
        let active = {
            let st = self.st();
            let Some(ls) = &st.live_state else { return };
            ls.tools.iter().map(|(_, t)| t).find(|t| matches!(s(t, "status"), "running" | "streaming")).cloned()
        };
        match active {
            Some(t) => {
                let verb = if s(&t, "status") == "streaming" { "Preparing" } else { "Running" };
                self.set_activity("tool", &running_label(verb, s(&t, "name"), &tool_brief(get(&t, "input"))), json!({}));
            }
            None => self.set_activity("thinking", "Processing tool result…", json!({})),
        }
    }

    fn merge_step(&self, tokens: &Value, cost: &Value, count_turn: bool) {
        let next = {
            let st = self.st();
            merge_step_usage(&st.usage, tokens, cost, count_turn, st.context_limit)
        };
        if let Some(u) = next {
            self.st().usage = u;
            self.emit_update(false);
        }
    }

    // ---------- permissions & questions ----------

    fn auto_approve_kind(approval: &str, kind: &str) -> bool {
        approval == "all" || (approval == "reads" && kind == "read")
    }

    fn on_permission_asked(&self, raw: &Value) {
        let req = normalize_permission(raw);
        if !truthy(get(&req, "id")) {
            return;
        }
        let title = s(&req, "title").to_string();
        let approval = self.approval();
        if Self::auto_approve_kind(&approval, s(&req, "kind")) {
            self.log(&format!("auto-approved ({approval}): {title}"));
            if let Ok((client, sid)) = self.connected() {
                let rid = js_string(get(&req, "id"));
                let w = self.me.clone();
                spawn(async move {
                    if let Err(e) = client.reply_permission(&sid, &rid, "once", None).await {
                        if let Some(me) = w.upgrade() {
                            me.log(&format!("auto-approve failed: {e}"));
                        }
                    }
                });
            }
            return;
        }
        let permission = {
            let mut st = self.st();
            if !st.pending_permissions.iter().any(|x| x["id"] == req["id"]) {
                st.pending_permissions.push(req);
            }
            st.permission = st.pending_permissions.first().cloned().unwrap_or(Value::Null);
            st.permission.clone()
        };
        self.base.set_status("waiting", "permission");
        self.set_activity("permission", &format!("Waiting for permission: {title}"), json!({}));
        self.emit_update(true);
        self.emit_agent("agent:permission", "permission", permission);
    }

    fn on_permission_resolved(&self, request_id: &Value) {
        let (permission, live, question) = {
            let mut st = self.st();
            st.pending_permissions.retain(|x| &x["id"] != request_id);
            st.permission = st.pending_permissions.first().cloned().unwrap_or(Value::Null);
            (st.permission.clone(), st.live_state.is_some(), !st.question.is_null())
        };
        self.emit_agent("agent:permission", "permission", permission.clone());
        if !permission.is_null() {
            self.set_activity("permission", &format!("Waiting for permission: {}", s(&permission, "title")), json!({}));
        } else if live {
            self.base.set_status("working", "permission answered");
            self.set_activity("thinking", "Continuing…", json!({}));
        } else if !question {
            self.idle();
        }
        self.emit_update(true);
    }

    pub fn set_approval(&self, policy: &Value) {
        let (approval, pending_kind) = {
            let mut st = self.st();
            st.approval = approval_policy(policy);
            (st.approval.clone(), (!st.permission.is_null()).then(|| s(&st.permission, "kind").to_string()))
        };
        self.persist_open();
        self.emit_update(true);
        if pending_kind.is_some_and(|k| Self::auto_approve_kind(&approval, &k)) {
            if let Some(me) = self.me.upgrade() {
                spawn(async move {
                    let _ = me.answer_permission(&json!("once")).await;
                });
            }
        }
    }

    pub async fn answer_permission(&self, option_id: &Value) -> Result<(), String> {
        let req = self.st().permission.clone();
        if req.is_null() {
            return Err("No pending permission request".into());
        }
        let reply = option_id.as_str().filter(|o| ["once", "always", "reject"].contains(o)).unwrap_or("reject");
        if let Ok((client, sid)) = self.connected() {
            client.reply_permission(&sid, &js_string(get(&req, "id")), reply, None).await?;
        }
        self.on_permission_resolved(get(&req, "id"));
        Ok(())
    }

    fn on_question_asked(&self, raw: &Value) {
        let id = if truthy(get(raw, "id")) { get(raw, "id").clone() } else { get(raw, "requestID").clone() };
        if !truthy(&id) {
            return;
        }
        let req = json!({ "id": id, "questions": if raw.get("questions").is_some_and(Value::is_array) { raw["questions"].clone() } else { json!([]) } });
        let question = {
            let mut st = self.st();
            if !st.pending_questions.iter().any(|x| x["id"] == req["id"]) {
                st.pending_questions.push(req);
            }
            st.question = st.pending_questions.first().cloned().unwrap_or(Value::Null);
            st.question.clone()
        };
        self.base.set_status("waiting", "question");
        self.set_activity("question", "Waiting for your answer…", json!({}));
        self.emit_update(true);
        self.emit_agent("agent:question", "question", question);
    }

    fn on_question_resolved(&self, request_id: &Value) {
        let (question, live, permission) = {
            let mut st = self.st();
            st.pending_questions.retain(|x| &x["id"] != request_id);
            st.question = st.pending_questions.first().cloned().unwrap_or(Value::Null);
            (st.question.clone(), st.live_state.is_some(), !st.permission.is_null())
        };
        let has_question = !question.is_null();
        self.emit_agent("agent:question", "question", question);
        if has_question {
            self.set_activity("question", "Waiting for your answer…", json!({}));
        } else if live {
            self.base.set_status("working", "question answered");
            self.set_activity("thinking", "Continuing…", json!({}));
        } else if !permission {
            self.idle();
        }
        self.emit_update(true);
    }

    pub async fn answer_question(&self, answers: &Value) -> Result<(), String> {
        let req = self.st().question.clone();
        if req.is_null() {
            return Err("No pending question".into());
        }
        if let Ok((client, sid)) = self.connected() {
            client.reply_question(&sid, &js_string(get(&req, "id")), answers).await?;
        }
        self.on_question_resolved(get(&req, "id"));
        Ok(())
    }

    pub async fn reject_question(&self) -> Result<(), String> {
        let req = self.st().question.clone();
        if req.is_null() {
            return Err("No pending question".into());
        }
        if let Ok((client, sid)) = self.connected() {
            client.reject_question(&sid, &js_string(get(&req, "id"))).await?;
        }
        self.on_question_resolved(get(&req, "id"));
        Ok(())
    }

    async fn sync_pending(&self) {
        let Ok((client, sid)) = self.connected() else { return };
        let (perms, qs) = futures::join!(client.permissions(&sid), client.questions(&sid));
        for p in arr(&perms.unwrap_or_default()) {
            self.on_permission_asked(&p);
        }
        for q in arr(&qs.unwrap_or_default()) {
            self.on_question_asked(&q);
        }
    }

    async fn refresh_agents(&self) {
        let Some(client) = self.st().client.clone() else { return };
        let list = client.agents().await.unwrap_or_default();
        {
            let mut st = self.st();
            st.agents_list = arr(&list)
                .into_iter()
                .filter(|a| truthy(get(a, "name")) && s(a, "mode") != "subagent" && !truthy(get(a, "hidden")))
                .collect();
            if st.active_agent.is_empty() {
                if let Some(first) = st.agents_list.first() {
                    st.active_agent = js_string(get(first, "name"));
                }
            }
        }
        self.emit_update(true);
    }

    fn agent_options(st: &AgentState) -> Value {
        if st.agents_list.len() < 2 {
            return json!([]);
        }
        let current = if st.active_agent.is_empty() { get(&st.agents_list[0], "name").clone() } else { json!(st.active_agent) };
        json!([{
            "id": "agent",
            "name": "Agent",
            "description": "OpenCode agent mode (e.g. build / plan)",
            "current": current,
            "options": st.agents_list.iter().map(|a| json!({ "value": a["name"], "name": a["name"] })).collect::<Vec<_>>(),
        }])
    }

    pub async fn set_agent_option(&self, id: &str, value: &Value) -> Result<(), String> {
        let (client, sid) = self.connected()?;
        if id != "agent" {
            return Err(format!("Unknown option {id}"));
        }
        let v = js_string(value);
        client.set_agent(&sid, &v).await?;
        self.st().active_agent = v.clone();
        self.log(&format!("agent mode set to {v}"));
        self.emit_update(true);
        Ok(())
    }

    // ---------- messages ----------

    fn refresh_later(&self, ms: u64) {
        let w = self.me.clone();
        let h = after(ms, move || {
            if let Some(me) = w.upgrade() {
                spawn(async move {
                    me.refresh().await;
                });
            }
        });
        if ms > 0 {
            let mut st = self.st();
            abort(&mut st.refresh_timer);
            st.refresh_timer = Some(h);
        }
    }

    /// The turn has ended (`succeeded`, `failed`, `interrupted`, or `ended` for OpenCode 1.18+).
    fn end_turn(&self, reason: &str) {
        self.st().live_state = None;
        self.emit_live(true);
        let waiting = {
            let st = self.st();
            !st.permission.is_null() || !st.question.is_null()
        };
        if !waiting {
            self.idle();
        }
        self.base.set_status("waiting", reason);
        self.refresh_later(0);
    }

    /// OpenCode 1.18+: after a step ended or failed, ends the turn once the session is idle.
    fn check_turn_end_later(&self) {
        let w = self.me.clone();
        after(300, move || {
            let Some(me) = w.upgrade() else { return };
            spawn(async move {
                let Ok((client, sid)) = me.connected() else { return };
                let Ok(active) = client.active().await else { return };
                if !truthy(get(&active, &sid)) && me.base.status() == "working" {
                    me.end_turn("ended");
                }
            });
        });
    }

    fn refresh_soon(&self) {
        self.refresh_later(250);
    }

    pub async fn refresh(&self) -> Value {
        let Ok((client, sid)) = self.connected() else { return self.messages() };
        let (raw, sess) = futures::join!(client.messages(&sid), client.get_session(&sid));
        match raw {
            Ok(raw) => {
                let sess = sess.unwrap_or(Value::Null);
                let msgs = {
                    let mut st = self.st();
                    st.messages = simplify_messages(&raw);
                    if truthy(get(&sess, "title")) {
                        st.title = js_string(get(&sess, "title"));
                    }
                    if truthy(get(&sess, "agent")) {
                        st.active_agent = js_string(get(&sess, "agent"));
                    }
                    if let Some(u) = compute_usage(&raw, &sess, st.context_limit) {
                        st.usage = u;
                    }
                    st.messages.clone()
                };
                self.emit_agent("agent:messages", "messages", Value::Array(msgs));
                self.emit_update(true);
            }
            Err(e) => self.log(&format!("refresh: {e}")),
        }
        self.messages()
    }

    pub async fn send_text(self: &Arc<Self>, text: &str) -> ApiResult {
        let (client, sid) = self.connected()?;
        // Slash commands and !shell also work when sent over MCP (e.g. by an orchestrator).
        static SLASH: OnceLock<Regex> = OnceLock::new();
        if SLASH.get_or_init(|| Regex::new(r"^[/!]\S").expect("regex")).is_match(text.trim()) {
            let r = self.run_slash(text).await?;
            if s(&r, "handled") == "ui" {
                return Err(format!("/{} needs the app window and cannot be sent", js_string(get(&r, "name"))));
            }
            return Ok(Value::Null);
        }
        self.base.state().had_input = true;
        client.prompt(&sid, text, &[]).await?;
        self.base.set_status("working", "input");
        self.set_activity("thinking", "Sending prompt…", json!({}));
        self.refresh_soon();
        Ok(Value::Null)
    }

    pub async fn interrupt(&self) -> Result<(), String> {
        if let Ok((client, sid)) = self.connected() {
            client.interrupt(&sid).await?;
        }
        Ok(())
    }

    pub fn read_output_text(&self, lines: usize) -> Value {
        let st = self.st();
        json!({ "text": messages_to_text(&st.messages, lines), "marker": st.messages.len() })
    }

    pub fn last_assistant_text(&self) -> String {
        self.st().messages.iter().rev().find(|m| s(m, "role") == "assistant").map(|m| js_string(get(m, "text"))).unwrap_or_default()
    }

    // ---------- model ----------

    /// Current model of this OpenCode session (falls back to the server default).
    pub async fn refresh_model(&self) {
        let r: Result<(), String> = async {
            let client = self.st().client.clone().ok_or("not connected")?;
            let sid = self.st().agent_session_id.clone().unwrap_or_default();
            let sess = client.get_session(&sid).await?;
            {
                let mut st = self.st();
                if truthy(get(&sess, "title")) {
                    st.title = js_string(get(&sess, "title"));
                }
                if truthy(get(&sess, "agent")) {
                    st.active_agent = js_string(get(&sess, "agent"));
                }
            }
            let mut rf = get(&sess, "model").clone();
            if !truthy(get(&rf, "id")) {
                let d = get(&client.api("GET", "/api/model/default", None).await?, "data").clone();
                rf = if truthy(&d) {
                    let id = if truthy(get(&d, "modelID")) { get(&d, "modelID").clone() } else { get(&d, "id").clone() };
                    json!({ "providerID": d["providerID"], "id": id })
                } else {
                    Value::Null
                };
            }
            let models = client.list_models().await.unwrap_or_default();
            let m = if rf.is_null() { None } else { models.iter().find(|x| x["providerID"] == rf["providerID"] && x["id"] == rf["id"]).cloned() };
            let limit = m.as_ref().and_then(|m| m["contextLimit"].as_f64()).unwrap_or(0.0);
            let mut st = self.st();
            st.context_limit = limit;
            if truthy(&st.usage) && limit != 0.0 {
                st.usage["size"] = num(limit);
            }
            if rf.is_null() {
                st.model_ref = Value::Null;
                st.model.clear();
            } else {
                let v = s(&rf, "variant");
                let variant = if !v.is_empty() && v != "default" { v } else { "" };
                st.model_ref = json!({ "providerID": rf["providerID"], "id": rf["id"], "variant": variant });
                let mname = m.as_ref().map(|m| s(m, "name").to_string()).unwrap_or_default();
                st.model = format!(
                    "{}/{}{}{}",
                    js_string(get(&rf, "providerID")),
                    js_string(get(&rf, "id")),
                    if mname.is_empty() { String::new() } else { format!(" ({mname})") },
                    if variant.is_empty() { String::new() } else { format!(" · {variant}") }
                );
            }
            Ok(())
        }
        .await;
        if r.is_err() {
            self.st().model.clear();
        }
        self.emit_update(true);
    }

    pub async fn list_models(&self) -> ApiResult {
        let client = self.st().client.clone().ok_or_else(|| self.not_connected())?;
        let models = client.list_models().await?;
        let current = self.st().model_ref.clone();
        Ok(json!({ "current": current, "models": models }))
    }

    /// Switches the model of this session; remembered so it is applied again after a reconnect.
    pub async fn change_model(&self, provider_id: &str, id: &str, variant: &str) -> Result<(), String> {
        let (client, sid) = self.connected()?;
        client.set_model(&sid, &json!({ "providerID": provider_id, "id": id }), Some(variant).filter(|v| !v.is_empty())).await?;
        self.st().chosen_model = json!({ "providerID": provider_id, "id": id, "variant": variant });
        self.persist_open();
        self.refresh_model().await;
        self.log(&format!("model set to {provider_id}/{id}{}", if variant.is_empty() { String::new() } else { format!(" ({variant})") }));
        Ok(())
    }

    // ---------- slash commands ----------

    /// Built-ins handled by the app, OpenCode custom commands and skills.
    pub async fn slash_commands(&self) -> ApiResult {
        let client = self.st().client.clone().ok_or_else(|| self.not_connected())?;
        let (commands, skills) = futures::join!(client.commands(), client.skills());
        let commands: Vec<Value> = arr(&commands.unwrap_or_default())
            .iter()
            .map(|c| json!({ "name": c["name"], "description": s(c, "description") }))
            .collect();
        Ok(json!({ "builtin": slash_builtins(), "commands": commands, "skills": skills.unwrap_or_default() }))
    }

    /// Runs "/name args" (or "!cmd"). Returns `{handled: 'ui', name}` for commands the UI handles.
    pub async fn run_slash(self: &Arc<Self>, input: &str) -> ApiResult {
        let (client, sid) = self.connected()?;
        let text = input.trim();
        if let Some(rest) = text.strip_prefix('!') {
            return self.shell(&client, &sid, rest.trim()).await;
        }
        static CMD: OnceLock<Regex> = OnceLock::new();
        let Some(m) = CMD.get_or_init(|| Regex::new(r"^/(\S+)\s*([\s\S]*)$").expect("regex")).captures(text) else {
            return Err("Not a slash command".into());
        };
        let (name, args) = (m[1].to_string(), m[2].to_string());
        self.base.state().had_input = true;
        match name.as_str() {
            "model" | "login" | "help" => Ok(json!({ "handled": "ui", "name": name })),
            "stop" => {
                self.interrupt().await?;
                Ok(json!({ "ok": true }))
            }
            "compact" => {
                self.set_activity("compacting", "Compacting context…", json!({}));
                client.compact(&sid).await?;
                self.refresh_soon();
                Ok(json!({ "ok": true }))
            }
            "shell" => self.shell(&client, &sid, args.trim()).await,
            "new" => {
                let sess = client.create_session(None).await?;
                let new_id = js_string(get(&sess, "id"));
                self.st().agent_session_id = Some(new_id.clone());
                let command = self.base.state().command.clone();
                if !command.is_empty() {
                    let _ = client.set_instructions(&new_id, "termclaw-start", &command).await;
                }
                let chosen = self.st().chosen_model.clone();
                if truthy(&chosen) {
                    let _ = client.set_model(&new_id, &chosen, Some(s(&chosen, "variant")).filter(|v| !v.is_empty())).await;
                }
                self.persist_open();
                {
                    let mut st = self.st();
                    st.messages.clear();
                    st.usage = Value::Null;
                    st.plan = json!([]);
                    st.title.clear();
                    st.live_state = None;
                    st.permission = Value::Null;
                    st.pending_permissions.clear();
                    st.question = Value::Null;
                    st.pending_questions.clear();
                }
                self.idle();
                self.emit_live(true);
                self.emit_agent("agent:messages", "messages", json!([]));
                self.refresh_model().await;
                Ok(json!({ "ok": true }))
            }
            _ => {
                let list = self.slash_commands().await?;
                if arr(&list["commands"]).iter().any(|c| s(c, "name") == name) {
                    client.command(&sid, &name, Some(&args)).await?;
                } else {
                    let skill = arr(&list["skills"]).into_iter().find(|x| s(x, "id") == name || s(x, "name") == name);
                    let Some(skill) = skill else {
                        return Err(format!("Unknown command /{name}. Type / to see the available commands."));
                    };
                    let prompt = if args.is_empty() { format!("Use the {} skill.", js_string(get(&skill, "name"))) } else { args.clone() };
                    client.prompt(&sid, &prompt, &[js_string(get(&skill, "id"))]).await?;
                }
                self.base.set_status("working", "input");
                self.set_activity("thinking", &format!("Running /{name}…"), json!({}));
                self.refresh_soon();
                Ok(json!({ "ok": true }))
            }
        }
    }

    async fn shell(&self, client: &OpenCodeClient, sid: &str, command: &str) -> ApiResult {
        if command.is_empty() {
            return Err("Usage: /shell <command>  or  !<command>".into());
        }
        self.base.state().had_input = true;
        self.set_activity("shell", &format!("$ {}", head(command, 60)), json!({}));
        client.shell(sid, command).await?;
        self.refresh_soon();
        Ok(json!({ "ok": true }))
    }

    // ---------- lifecycle ----------

    fn close_all(&self, kill_tmux: bool) {
        let (client, server, procs, tmux) = {
            let mut st = self.st();
            st.closed = true;
            abort(&mut st.refresh_timer);
            abort(&mut st.upd_timer);
            abort(&mut st.live_timer);
            (st.client.take(), st.server.take(), std::mem::take(&mut st.procs), st.tmux_name.clone())
        };
        if let Some(c) = client {
            c.close();
        }
        if let Some(sv) = server {
            sv.stop();
        }
        for p in procs {
            let _ = p.send(());
        }
        if let (true, Some(name)) = (kill_tmux, tmux) {
            let project = self.project();
            let script = format!("tmux kill-session -t {} 2>/dev/null; true", shq(&format!("={name}")));
            let spec = match s(&project, "type") {
                "wsl" => {
                    let mut args = vec![];
                    if !s(&project, "wslDistro").is_empty() {
                        args.extend(["-d".to_string(), s(&project, "wslDistro").to_string()]);
                    }
                    args.extend(["--".to_string(), "bash".to_string(), "-lc".to_string(), script]);
                    Some(Spec::new("wsl.exe", args))
                }
                "ssh" => {
                    let host = self.host(&project);
                    let t = connect::resolve_target(&project, host.as_ref());
                    connect::ssh_dest(&t).ok().map(|dest| {
                        let mut args = connect::batch_opts(&project, host.as_ref());
                        args.extend(connect::ssh_base_args(&project, &t));
                        args.extend([dest, script]);
                        Spec::new(SSH_BIN, args).with_env(connect::auth_env(&project, host.as_ref()))
                    })
                }
                _ => None,
            };
            if let Some(spec) = spec {
                let mut c = spec.command();
                c.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
                if let Ok(mut child) = c.spawn() {
                    std::thread::spawn(move || {
                        let _ = child.wait();
                    });
                }
            }
        }
    }
}

fn request_id(data: &Value) -> Value {
    if truthy(get(data, "requestID")) {
        get(data, "requestID").clone()
    } else {
        get(data, "id").clone()
    }
}

fn report_forward_closed(w: &Weak<AgentSession>, gen: u64) {
    if let Some(me) = w.upgrade() {
        let closed = me.st().closed || me.st().gen != gen;
        if !closed {
            me.log("ssh forward closed");
            me.base.set_status("error", "Connection lost");
        }
    }
}

impl Session for AgentSession {
    fn base(&self) -> &Base {
        &self.base
    }
    fn as_any(&self) -> &dyn Any {
        self
    }
    fn start(&self) {
        self.do_start();
    }
    fn info(&self) -> Value {
        let base = self.base.info();
        let st = self.st();
        util::spread(
            &base,
            &json!({
                "agentSessionId": st.agent_session_id,
                "url": st.client.as_ref().map(|c| c.url().to_string()),
                "model": st.model,
                "title": st.title,
                "usage": if truthy(&st.usage) { st.usage.clone() } else { Value::Null },
                "activity": st.activity,
                "plan": if st.plan.is_array() { st.plan.clone() } else { json!([]) },
                "permission": st.permission,
                "question": st.question,
                "approval": st.approval,
                "agentOptions": Self::agent_options(&st),
            }),
        )
    }
    /// Values persisted with the open-session list so the agent can be re-attached after restart.
    fn persist_extra(&self) -> Value {
        let st = self.st();
        json!({
            "agentKey": self.agent_key,
            "remotePort": self.remote_port,
            "agentSessionId": st.agent_session_id,
            "model": if truthy(&st.chosen_model) { st.chosen_model.clone() } else { Value::Null },
            "approval": st.approval,
        })
    }
    fn send(self: Arc<Self>, text: String, _enter: bool) -> BoxFuture<'static, ApiResult> {
        async move { self.send_text(&text).await }.boxed()
    }
    fn read_output(&self, lines: usize, _since: Option<i64>) -> Value {
        self.read_output_text(lines)
    }
    fn close(&self, kill_tmux: bool) {
        self.close_all(kill_tmux);
    }
    fn reconnect(&self) {
        self.close_all(false);
        {
            let mut st = self.st();
            st.live_state = None;
            st.permission = Value::Null;
            st.pending_permissions.clear();
            st.question = Value::Null;
            st.pending_questions.clear();
        }
        self.base.state().disconnected = false;
        self.do_start();
    }
    /// The OpenCode server keeps running in tmux on the target; reconnect() attaches again.
    fn disconnect(&self) {
        if self.base.state().disconnected {
            return;
        }
        self.close_all(false);
        self.base.set_disconnected();
    }
    fn is_running(&self) -> bool {
        self.st().client.is_some()
    }
    fn agent_call(self: Arc<Self>, method: &str, a: Args) -> Option<BoxFuture<'static, ApiResult>> {
        let me = self;
        let ok = |_| Value::Null;
        let f: BoxFuture<'static, ApiResult> = match method {
            "refresh" => async move { Ok(me.refresh().await) }.boxed(),
            "messages" => async move { Ok(me.messages()) }.boxed(),
            "interrupt" => async move { me.interrupt().await.map(ok) }.boxed(),
            "refreshModel" => async move {
                me.refresh_model().await;
                Ok(Value::Null)
            }
            .boxed(),
            "getLog" => async move { Ok(json!(me.get_log())) }.boxed(),
            "setApproval" => async move {
                me.set_approval(a.get(0));
                Ok(Value::Null)
            }
            .boxed(),
            "setAgentOption" => async move { me.set_agent_option(&a.str(0), &a.value(1)).await.map(ok) }.boxed(),
            "answerPermission" => async move { me.answer_permission(a.get(0)).await.map(ok) }.boxed(),
            "answerQuestion" => async move { me.answer_question(a.get(0)).await.map(ok) }.boxed(),
            "rejectQuestion" => async move { me.reject_question().await.map(ok) }.boxed(),
            "slashCommands" => async move { me.slash_commands().await }.boxed(),
            "runSlash" => async move { me.run_slash(&a.str(0)).await }.boxed(),
            "listModels" => async move { me.list_models().await }.boxed(),
            "changeModel" => async move { me.change_model(&a.str(0), &a.str(1), &a.str(2)).await.map(ok) }.boxed(),
            "lastAssistantText" => async move { Ok(json!(me.last_assistant_text())) }.boxed(),
            _ => return None,
        };
        Some(f)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn brief() {
        assert_eq!(tool_brief(&Value::Null), "");
        assert_eq!(tool_brief(&json!("x".repeat(80))).len(), 60);
        assert_eq!(tool_brief(&json!({ "url": "u", "filePath": "a.rs" })), "a.rs");
    }

    #[test]
    fn permissions() {
        let p = normalize_permission(&json!({ "requestID": "r1", "permission": "read", "patterns": ["a", "b"], "metadata": { "x": 1 } }));
        assert_eq!(p["id"], "r1");
        assert_eq!(p["title"], "read: a, b");
        assert_eq!(p["kind"], "read");
        assert_eq!(p["input"], json!({ "action": "read", "resources": ["a", "b"], "x": 1 }));
        let q = normalize_permission(&json!({ "id": "r2", "action": "bash" }));
        assert_eq!(q["title"], "bash");
        assert_eq!(q["kind"], "execute");
        assert_eq!(q["input"], Value::Null);
        assert_eq!(q["options"][2]["kind"], "reject_once");
        assert!(AgentSession::auto_approve_kind("reads", "read"));
        assert!(!AgentSession::auto_approve_kind("reads", "execute"));
    }

    #[test]
    fn usage_merges() {
        let tokens = json!({ "input": 100, "output": 20, "reasoning": 5, "cache": { "read": 10, "write": 0 } });
        let u = merge_step_usage(&Value::Null, &tokens, &json!(0.5), true, 1000.0).unwrap();
        assert_eq!(u["used"], json!(135));
        assert_eq!(u["size"], json!(1000));
        assert_eq!(u["turns"], json!(1));
        assert_eq!(u["cost"], json!({ "amount": 0.5, "currency": "USD" }));
        let u2 = merge_step_usage(&u, &tokens, &Value::Null, true, 0.0).unwrap();
        assert_eq!(u2["inputTokens"], json!(200));
        assert_eq!(u2["turns"], json!(2));
        assert_eq!(u2["size"], json!(1000));
        assert_eq!(u2["cost"]["amount"], json!(0.5));
        assert!(merge_step_usage(&u, &Value::Null, &Value::Null, true, 0.0).is_none());
        let s2 = merge_session_usage(&Value::Null, &tokens, &json!(2), 0.0).unwrap();
        assert_eq!(s2["used"], json!(110));
        assert_eq!(s2["cost"]["amount"], json!(2));
    }

    #[test]
    fn live_payload() {
        let mut ls = LiveState::default();
        assert!(ls.payload().is_null());
        ls.set_tool("a".into(), json!({ "id": "a", "n": 1 }));
        ls.set_tool("b".into(), json!({ "id": "b" }));
        ls.set_tool("a".into(), json!({ "id": "a", "n": 2 }));
        let p = ls.payload();
        assert_eq!(p["tools"][0]["n"], 2);
        assert_eq!(p["tools"][1]["id"], "b");
    }
}

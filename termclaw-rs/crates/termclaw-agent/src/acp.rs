//! AcpSession: a session type with the same interface as the OpenCode HTTP agent session, so the
//! chat view, model picker, slash commands, MCP tools and orchestrators work with any ACP agent.
use crate::acp_conn::{AcpConnection, Reply, RpcError};
use crate::common::{abort, after, approval_policy, head, log_time, next_activity, project_host, running_label, spawn, split_command, subject_of};
use futures::future::BoxFuture;
use futures::FutureExt;
use regex::Regex;
use serde_json::{json, Value};
use std::any::Any;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, Weak};
use termclaw_core::api::{ApiResult, Args};
use termclaw_core::connect::{self, shq, Spec, IS_WIN, SSH_BIN};
use termclaw_core::core::Core;
use termclaw_core::sessions::{self, Base, Session};
use termclaw_core::util::{self, get, js_string, num, s, truthy};
use tokio::sync::oneshot;
use tokio::task::AbortHandle;

/// An agent with an ACP mode (verified: `opencode acp`, `copilot --acp`).
pub struct AcpAgent {
    pub id: &'static str,
    pub name: &'static str,
    pub bin: &'static str,
    pub args: &'static [&'static str],
    pub login: Option<&'static [&'static str]>,
}

pub const ACP_AGENTS: &[AcpAgent] = &[
    AcpAgent { id: "opencode", name: "OpenCode", bin: "opencode", args: &["acp"], login: Some(&["auth", "login"]) },
    AcpAgent { id: "copilot", name: "GitHub Copilot", bin: "copilot", args: &["--acp"], login: Some(&["login"]) },
    // Any other ACP agent: the project's acpCommands.custom is the full command line.
    AcpAgent { id: "custom", name: "Other ACP agent", bin: "", args: &[], login: None },
];

/// Project-local MCP config file that Copilot ACP loads automatically via
/// `--additional-mcp-config` when present in the project's working directory.
const COPILOT_PROJECT_MCP_FILES: &[&str] = &[".mcp.json"];

fn copilot_local_mcp_args(cwd: &std::path::Path) -> Vec<String> {
    let mut extra = vec![];
    for rel in COPILOT_PROJECT_MCP_FILES {
        if cwd.join(rel).is_file() {
            extra.push("--additional-mcp-config".into());
            extra.push(format!("@{rel}"));
        }
    }
    extra
}

fn copilot_remote_exec_line(base_args: &[String]) -> String {
    let quoted = base_args.iter().map(|a| shq(a)).collect::<Vec<_>>().join(" ");
    let files = COPILOT_PROJECT_MCP_FILES.iter().map(|f| shq(f)).collect::<Vec<_>>().join(" ");
    format!("set -- {quoted}; for f in {files}; do [ -f \"$f\" ] && set -- \"$@\" --additional-mcp-config \"@$f\"; done; exec \"$BIN\" \"$@\"")
}

fn builtins() -> Value {
    json!([
        { "name": "model", "description": "Choose the model for this session" },
        { "name": "new", "description": "Start a new conversation" },
        { "name": "stop", "description": "Cancel the current turn" },
        { "name": "login", "description": "Log in to the agent (opens a terminal)" },
        { "name": "help", "description": "Show available commands" },
    ])
}

/// The resolved agent definition (`agentDef`).
#[derive(Clone, Debug)]
pub struct AgentDef {
    pub name: String,
    pub bin: String,
    pub args: Vec<String>,
    pub login: Option<Vec<String>>,
    pub custom: bool,
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("regex"))
}

/// `a || b || ... || dflt` over string fields.
fn first_str(v: &Value, keys: &[&str], dflt: &str) -> String {
    keys.iter().map(|k| s(v, k)).find(|x| !x.is_empty()).unwrap_or(dflt).to_string()
}

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

fn rand4() -> String {
    use rand::Rng;
    const C: &[u8] = b"0123456789abcdefghijklmnopqrstuvwxyz";
    let mut r = rand::thread_rng();
    (0..4).map(|_| C[r.gen_range(0..C.len())] as char).collect()
}

fn content_to_text(c: &Value) -> String {
    if !truthy(c) {
        return String::new();
    }
    match s(c, "type") {
        "text" => s(c, "text").into(),
        "resource_link" => format!("[{}]", first_str(c, &["name", "uri"], "resource")),
        "resource" if truthy(get(c, "resource")) => {
            let r = get(c, "resource");
            if !s(r, "text").is_empty() {
                s(r, "text").into()
            } else {
                format!("[{}]", first_str(r, &["uri"], "resource"))
            }
        }
        "image" => format!("[image: {}]", first_str(c, &["mimeType"], "image")),
        _ => String::new(),
    }
}

fn normalize_locations(locs: &Value) -> Value {
    let Some(a) = locs.as_array() else { return json!([]) };
    Value::Array(
        a.iter()
            .filter(|l| truthy(get(l, "path")))
            .map(|l| json!({ "path": get(l, "path"), "line": if truthy(get(l, "line")) { get(l, "line").clone() } else { Value::Null } }))
            .collect(),
    )
}

fn extract_content(items: &Value, raw_output: &Value) -> (String, Vec<Value>) {
    let mut texts: Vec<String> = vec![];
    let mut diffs = vec![];
    for c in items.as_array().map(|a| a.as_slice()).unwrap_or(&[]) {
        if !truthy(c) {
            continue;
        }
        let cc = get(c, "content");
        let nn = |v: &Value| if v.is_null() { json!("") } else { v.clone() };
        if s(c, "type") == "diff" {
            diffs.push(json!({ "path": if truthy(get(c, "path")) { get(c, "path").clone() } else { json!("") }, "oldText": nn(get(c, "oldText")), "newText": nn(get(c, "newText")) }));
        } else if truthy(cc) && truthy(get(cc, "text")) {
            texts.push(js_string(get(cc, "text")));
        } else if s(c, "type") == "text" && truthy(get(c, "text")) {
            texts.push(js_string(get(c, "text")));
        } else if s(c, "type") == "terminal" && truthy(get(c, "terminalId")) {
            texts.push(format!("[terminal {}]", js_string(get(c, "terminalId"))));
        } else {
            let t = content_to_text(if truthy(cc) { cc } else { c });
            if !t.is_empty() {
                texts.push(t);
            }
        }
    }
    if texts.is_empty() && !raw_output.is_null() {
        texts.push(match raw_output {
            Value::String(x) => x.clone(),
            v => util::pretty(v),
        });
    }
    (head(&texts.join("\n"), 4000), diffs)
}

fn tool_subject_text(input: &Value, locations: &Value) -> String {
    if let Some(l) = locations.as_array().and_then(|a| a.first()) {
        let line = get(l, "line");
        return format!("{}{}", js_string(get(l, "path")), if truthy(line) { format!(":{}", js_string(line)) } else { String::new() });
    }
    subject_of(input, &["path", "filePath", "file_path", "command", "cmd", "pattern", "query", "url", "description"])
}

fn tool_label(t: &Value) -> String {
    let name = js_string(get(t, "name"));
    running_label("Running", &name, &tool_subject_text(get(t, "input"), get(t, "locations")))
}

fn is_done_status(st: &str) -> bool {
    matches!(st, "completed" | "failed" | "error")
}

/// Index of the open message of `role` (a new one when the last message is done or another role).
fn current(msgs: &mut Vec<Value>, role: &str) -> usize {
    if let Some(last) = msgs.last_mut() {
        let done = truthy(get(last, "done"));
        if s(last, "role") == role && !done {
            return msgs.len() - 1;
        }
        if !done {
            last["done"] = json!(true);
        }
    }
    let now = util::now_ms();
    msgs.push(json!({ "id": format!("m{now}{}", rand4()), "role": role, "text": "", "thought": "", "tools": [], "time": now, "done": false }));
    msgs.len() - 1
}

fn open_assistant(msgs: &mut [Value]) -> Option<&mut Value> {
    msgs.last_mut().filter(|m| s(m, "role") == "assistant" && !truthy(get(m, "done")))
}

fn has_tools(m: &Value) -> bool {
    get(m, "tools").as_array().is_some_and(|a| !a.is_empty())
}

fn system_msg(prefix: &str, text: String) -> Value {
    let now = util::now_ms();
    json!({ "id": format!("{prefix}{now}"), "role": "system", "text": text, "time": now, "done": true })
}

/// `_autoAnswer(kind, options)` for the given policy.
fn auto_answer(approval: &str, kind: &str, options: &Value) -> Option<Value> {
    let read_only = matches!(kind, "read" | "search" | "fetch" | "think");
    if !(approval == "all" || (approval == "reads" && read_only)) {
        return None;
    }
    let opts = arr(options);
    let pick = opts.iter().find(|o| s(o, "kind") == "allow_once").or_else(|| opts.iter().find(|o| js_string(get(o, "kind")).contains("allow")))?;
    Some(get(pick, "id").clone()).filter(truthy)
}

#[derive(Default)]
struct AcpState {
    conn: Option<Arc<AcpConnection>>,
    /// Bumped on every start: exit events of an older process are ignored.
    gen: u64,
    closed: bool,
    acp_session_id: Option<String>,
    chosen_model: Value,
    approval: String,
    messages: Vec<Value>,
    log: Vec<String>,
    commands: Vec<Value>,
    config_options: Vec<Value>,
    /// `{availableModels, currentModelId}` (Copilot style) or Null.
    models: Value,
    /// `{availableModes, currentModeId}` or Null.
    modes: Value,
    permission: Option<(Value, oneshot::Sender<Result<Value, String>>)>,
    activity: Value,
    plan: Value,
    title: String,
    model: String,
    usage: Value,
    in_flight: i64,
    agent_caps: Value,
    auth_methods: Value,
    remote_home: Option<String>,
    early: Vec<Value>,
    tool_kinds: HashMap<String, String>,
    usage_timer: Option<AbortHandle>,
    msg_timer: Option<AbortHandle>,
    /// Done signal of the last queued prompt (ACP runs one turn at a time).
    queue: Option<oneshot::Receiver<()>>,
}

pub struct AcpSession {
    me: Weak<AcpSession>,
    base: Base,
    project0: Value,
    acp_agent: String,
    st: Mutex<AcpState>,
}

impl AcpSession {
    pub fn new(core: &Arc<Core>, project: &Value, opts: &Value) -> Arc<AcpSession> {
        let base = Base::new(core, s(project, "id"), &util::spread(opts, &json!({ "kind": "acp" })));
        let acp_agent = ACP_AGENTS.iter().find(|a| a.id == s(opts, "acpAgent")).map(|a| a.id).unwrap_or("opencode").to_string();
        if base.state().disconnected {
            base.state().status = "disconnected".into();
        }
        let st = AcpState {
            acp_session_id: Some(s(opts, "acpSessionId").to_string()).filter(|x| !x.is_empty()),
            chosen_model: if truthy(get(opts, "model")) { get(opts, "model").clone() } else { Value::Null },
            approval: approval_policy(get(opts, "approval")),
            plan: json!([]),
            ..Default::default()
        };
        Arc::new_cyclic(|me| AcpSession { me: me.clone(), base, project0: project.clone(), acp_agent, st: Mutex::new(st) })
    }

    fn st(&self) -> MutexGuard<'_, AcpState> {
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

    pub fn acp_agent(&self) -> &str {
        &self.acp_agent
    }

    pub fn agent_def(&self) -> AgentDef {
        let a = ACP_AGENTS.iter().find(|a| a.id == self.acp_agent).expect("agent");
        if a.id != "custom" {
            return AgentDef {
                name: a.name.into(),
                bin: a.bin.into(),
                args: a.args.iter().map(|x| x.to_string()).collect(),
                login: a.login.map(|l| l.iter().map(|x| x.to_string()).collect()),
                custom: false,
            };
        }
        let project = self.project();
        let mut parts = split_command(s(get(&project, "acpCommands"), "custom")).into_iter();
        let bin = parts.next().unwrap_or_default();
        static EXT: OnceLock<Regex> = OnceLock::new();
        let name = if bin.is_empty() {
            "ACP agent".to_string()
        } else {
            let last = bin.rsplit(['\\', '/']).next().unwrap_or("");
            re(&EXT, r"(?i)\.(exe|cmd|bat)$").replace(last, "").into_owned()
        };
        AgentDef { name, bin, args: parts.collect(), login: None, custom: true }
    }

    fn emit_updated(&self) {
        if let Some(c) = self.core() {
            sessions::emit_updated(&c, &self.base.id);
        }
    }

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
            self.emit_usage(true);
            return;
        }
        {
            let mut st = self.st();
            st.activity = next_activity(&st.activity, phase, detail, extra);
        }
        self.emit_usage(false);
    }

    fn idle(&self) {
        self.set_activity("idle", "", json!({}));
    }

    /// Usage & activity change often while the agent works; tell the UI at most every 200 ms.
    fn emit_usage(&self, now: bool) {
        if now {
            abort(&mut self.st().usage_timer);
            self.emit_updated();
            return;
        }
        let mut st = self.st();
        if st.usage_timer.is_some() {
            return;
        }
        let w = self.me.clone();
        st.usage_timer = Some(after(200, move || {
            if let Some(me) = w.upgrade() {
                me.st().usage_timer = None;
                me.emit_updated();
            }
        }));
    }

    fn emit_messages(&self, now: bool) {
        abort(&mut self.st().msg_timer);
        if now {
            self.fire_messages();
            return;
        }
        let w = self.me.clone();
        let h = after(100, move || {
            if let Some(me) = w.upgrade() {
                me.fire_messages();
            }
        });
        self.st().msg_timer = Some(h);
    }

    fn fire_messages(&self) {
        let msgs = self.st().messages.clone();
        self.emit_agent("agent:messages", "messages", Value::Array(msgs));
    }

    // ---------- process ----------

    async fn spawn_spec(&self) -> Result<Spec, String> {
        let project = self.project();
        let host = self.host(&project);
        let def = self.agent_def();
        let configured = s(get(&project, "acpCommands"), &self.acp_agent).to_string();
        let cmd = if def.custom { def.bin.clone() } else if !configured.is_empty() { configured } else { def.bin.clone() };
        if cmd.is_empty() {
            return Err("No ACP command configured. Set it in the project settings (type \"Other ACP agent\").".into());
        }
        let dir = connect::project_dir(&project, host.as_ref());
        let ptype = s(&project, "type");

        if ptype == "local" {
            let cwd = if dir.is_empty() { connect::home() } else { connect::expand_home(&dir) };
            let mut bin = cmd.clone();
            if self.acp_agent == "opencode" && cmd == "opencode" {
                let conf = self.core().map(|c| termclaw_opencode::configured_path(&c)).unwrap_or_default();
                let found = tokio::task::spawn_blocking(move || termclaw_opencode::find_opencode(Some(&conf).filter(|x| !x.is_empty()).map(|x| x.as_str())))
                    .await
                    .ok()
                    .flatten();
                bin = found.unwrap_or(cmd);
            }
            #[cfg(not(windows))]
            let unix_path = {
                let path_env = tokio::task::spawn_blocking(local_unix_path).await.unwrap_or_default();
                bin = resolve_local_bin(&bin, &path_env);
                Some(path_env)
            };
            let mut launch_args = def.args.clone();
            if self.acp_agent == "copilot" && !def.custom {
                launch_args.extend(copilot_local_mcp_args(&cwd));
            }
            // Bare command names on Windows may be .cmd/.ps1 shims: start them through the shell.
            let via_shell = IS_WIN && !bin.to_lowercase().ends_with(".exe");
            let mut spec = if via_shell {
                let mut args = vec!["/d".to_string(), "/s".into(), "/c".into(), bin];
                args.extend(launch_args);
                Spec::new("cmd.exe", args)
            } else {
                Spec::new(bin, launch_args)
            };
            #[cfg(not(windows))]
            if let Some(p) = unix_path.filter(|p| !p.is_empty()) {
                spec = spec.with_env(Some(vec![("PATH".into(), p)]));
            }
            spec.cwd = Some(cwd);
            return Ok(spec);
        }

        // Remote: resolve the binary with the user's PATH, refuse Windows binaries in WSL, then exec it.
        let t = termclaw_coding_agents::Target::new(&project, host.as_ref());
        let d = connect::posix_dir(&dir);
        let exec_line = if self.acp_agent == "copilot" && !def.custom {
            copilot_remote_exec_line(&def.args)
        } else {
            format!("exec \"$BIN\" {}", def.args.iter().map(|a| shq(a)).collect::<Vec<_>>().join(" "))
        };
        let script = [
            t.preamble(),
            if d.is_empty() { ":".into() } else { format!("cd {d} 2>/dev/null") },
            format!("BIN=$(command -v {} 2>/dev/null)", shq(&cmd)),
            "case \"$BIN\" in '') echo \"@@ACP_ERR notfound\" >&2; exit 127 ;; /mnt/[a-z]/*) echo \"@@ACP_ERR windows $BIN\" >&2; exit 127 ;; esac".into(),
            exec_line,
        ]
        .join("\n");
        if ptype == "wsl" {
            let mut args = vec![];
            if !s(&project, "wslDistro").is_empty() {
                args.extend(["-d".to_string(), s(&project, "wslDistro").to_string()]);
            }
            args.extend(["--".to_string(), "sh".into(), "-c".into(), script]);
            let mut spec = Spec::new("wsl.exe", args);
            spec.cwd = Some(connect::home());
            return Ok(spec);
        }
        let target = connect::resolve_target(&project, host.as_ref());
        let mut args = vec!["-T".to_string()];
        args.extend(connect::batch_opts(&project, host.as_ref()));
        args.extend(["-o".to_string(), "ConnectTimeout=10".into()]);
        args.extend(connect::ssh_base_args(&project, &target));
        args.push(connect::ssh_dest(&target)?);
        args.push(format!("sh -c {}", shq(&script)));
        let mut spec = Spec::new(SSH_BIN, args).with_env(connect::auth_env(&project, host.as_ref()));
        spec.cwd = Some(connect::home());
        Ok(spec)
    }

    fn do_start(&self) {
        if self.base.state().disconnected {
            return;
        }
        let name = self.agent_def().name;
        self.base.set_status("starting", "");
        self.set_activity("connecting", &format!("Starting {name} via ACP…"), json!({}));
        self.base.state().error = Value::Null;
        let gen = {
            let mut st = self.st();
            st.closed = false;
            st.gen += 1;
            st.gen
        };
        let Some(me) = self.me.upgrade() else { return };
        spawn(async move {
            if let Err(e) = me.start_async(gen).await {
                me.idle();
                let msg = match e.exit_code {
                    Some(code) => me.exit_message(code),
                    None => me.explain(&e),
                };
                me.fail(&msg);
            }
        });
    }

    async fn start_async(self: &Arc<Self>, gen: u64) -> Result<(), RpcError> {
        let project = self.project();
        let name = self.agent_def().name;
        if s(&project, "type") != "local" && self.st().remote_home.is_none() {
            // ACP needs an absolute working directory; resolve ~ on the target first.
            let host = self.host(&project);
            let r = termclaw_coding_agents::Target::new(&project, host.as_ref()).run("printf \"@@HOME %s\\n\" \"$HOME\"", 30000).await;
            static HOME: OnceLock<Regex> = OnceLock::new();
            let Some(m) = re(&HOME, r"@@HOME (\S+)").captures(&r.out) else {
                let src = if r.err.is_empty() { &r.out } else { &r.err };
                return Err(RpcError::msg(format!("Could not connect: {}", head(src.trim(), 300))));
            };
            self.st().remote_home = Some(m[1].to_string());
        }
        let spec = self.spawn_spec().await.map_err(RpcError::msg)?;
        let (wn, wr, we) = (self.me.clone(), self.me.clone(), self.me.clone());
        let conn = AcpConnection::spawn(
            spec.tokio_command(),
            Box::new(move |method, params| {
                if let Some(me) = wn.upgrade() {
                    me.on_notification(method, params);
                }
            }),
            Box::new(move |method, params| {
                if method != "session/request_permission" {
                    return None;
                }
                wr.upgrade().map(|me| me.ask_permission(params))
            }),
            Box::new(move |code| {
                if let Some(me) = we.upgrade() {
                    let stale = {
                        let st = me.st();
                        st.closed || st.gen != gen
                    };
                    if !stale {
                        let msg = me.exit_message(code);
                        me.fail(&msg);
                    }
                }
            }),
        );
        let conn = match conn {
            Ok(c) => c,
            Err(e) => {
                self.idle();
                self.fail(&format!("Could not start {name}: {e}"));
                return Ok(());
            }
        };
        {
            let mut st = self.st();
            if st.closed || st.gen != gen {
                drop(st);
                conn.kill();
                return Ok(());
            }
            st.conn = Some(conn.clone());
        }
        let version = self.core().map(|c| c.version.clone()).unwrap_or_default();
        let init = conn
            .request(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientCapabilities": { "fs": { "readTextFile": false, "writeTextFile": false }, "terminal": false },
                    "clientInfo": { "name": "termclaw", "version": version },
                }),
                60000,
            )
            .await?;
        {
            let mut st = self.st();
            st.agent_caps = if truthy(get(&init, "agentCapabilities")) { get(&init, "agentCapabilities").clone() } else { json!({}) };
            st.auth_methods = if truthy(get(&init, "authMethods")) { get(&init, "authMethods").clone() } else { json!([]) };
        }
        self.log(&format!("connected to {name} via ACP (protocol {})", js_string(get(&init, "protocolVersion"))));
        self.open_session(&conn).await?;
        self.idle();
        self.base.set_status("waiting", "ready");
        self.emit_updated();
        Ok(())
    }

    /// Why the agent process ended: "not found" markers from the start script, else its last stderr lines.
    fn exit_message(&self, code: Option<i32>) -> String {
        let stderr = self.st().conn.as_ref().map(|c| c.stderr()).unwrap_or_default();
        static ERR: OnceLock<Regex> = OnceLock::new();
        static NF: OnceLock<Regex> = OnceLock::new();
        if let Some(m) = re(&ERR, r"@@ACP_ERR (\S+)\s*(.*)").captures(&stderr) {
            return self.start_error(&m[1], m[2].trim());
        }
        if code == Some(127) || re(&NF, r"(?i)not (be )?found|ENOENT").is_match(&stderr) {
            return self.start_error("notfound", "");
        }
        let lines: Vec<&str> = stderr.trim().split('\n').collect();
        let tail = lines[lines.len().saturating_sub(3)..].join(" | ");
        let name = self.agent_def().name;
        let code = crate::acp_conn::code_str(code);
        if tail.is_empty() {
            format!("{name} exited ({code})")
        } else {
            format!("{name} exited ({code}): {tail}")
        }
    }

    fn start_error(&self, kind: &str, extra: &str) -> String {
        let def = self.agent_def();
        let where_ = if s(&self.project(), "type") == "wsl" { "in WSL" } else { "on the remote host" };
        if kind == "windows" {
            return format!("Only the Windows {} was found ({extra}). Install the Linux version inside WSL (Agents ▾ → Install).", def.name);
        }
        if def.custom {
            return format!("\"{}\" was not found {where_}. Install it there or fix the ACP command in the project settings.", def.bin);
        }
        let what = if def.name == "GitHub Copilot" { "GitHub Copilot CLI".to_string() } else { def.name.clone() };
        format!("\"{}\" was not found {where_}. Install it with Agents ▾ → Install {what}.", def.bin)
    }

    /// Authentication errors get a hint to the login button.
    fn explain(&self, e: &RpcError) -> String {
        let name = self.agent_def().name;
        static AUTH: OnceLock<Regex> = OnceLock::new();
        if e.code == Some(-32000) || re(&AUTH, r"(?i)auth|login|unauthor").is_match(&e.message) {
            let methods = arr(&self.st().auth_methods);
            let how: Vec<String> = methods.iter().map(|m| first_str(m, &["description", "name"], "")).filter(|x| !x.is_empty()).collect();
            let how = how.join("; ");
            let how = if how.is_empty() { String::new() } else { format!(" ({how})") };
            return format!("{name}: {}. Use “Login” to sign in{how}.", e.message);
        }
        format!("{name}: {}", e.message)
    }

    async fn open_session(self: &Arc<Self>, conn: &Arc<AcpConnection>) -> Result<(), RpcError> {
        let cwd = self.cwd_for_agent();
        let (sid, load) = {
            let st = self.st();
            (st.acp_session_id.clone(), truthy(get(&st.agent_caps, "loadSession")))
        };
        if let (Some(sid), true) = (sid, load) {
            self.st().messages.clear();
            match conn.request("session/load", json!({ "sessionId": sid, "cwd": cwd, "mcpServers": [] }), 60000).await {
                Ok(r) => {
                    self.apply_session_info(&r);
                    self.log("conversation restored");
                    self.apply_chosen_model().await;
                    self.emit_messages(true);
                    return Ok(());
                }
                Err(e) => self.log(&format!("could not restore conversation: {}", e.message)),
            }
        }
        let r = conn.request("session/new", json!({ "cwd": cwd, "mcpServers": [] }), 60000).await?;
        {
            let mut st = self.st();
            st.acp_session_id = r.get("sessionId").filter(|v| !v.is_null()).map(js_string);
            st.messages.clear();
        }
        self.apply_session_info(&r);
        self.flush_early();
        self.persist_open();
        self.apply_chosen_model().await;
        self.emit_messages(true);
        Ok(())
    }

    /// The agent needs the working directory in its own path format.
    fn cwd_for_agent(&self) -> String {
        let project = self.project();
        let host = self.host(&project);
        let dir = connect::project_dir(&project, host.as_ref());
        if s(&project, "type") == "local" {
            let p = if dir.is_empty() { connect::home() } else { connect::expand_home(&dir) };
            return p.to_string_lossy().into_owned();
        }
        let home = self.st().remote_home.clone();
        let rest = || dir.chars().skip(1).collect::<String>();
        if let Some(h) = &home {
            if dir.starts_with('~') {
                return format!("{h}{}", rest());
            }
        }
        if !dir.is_empty() && !dir.starts_with('~') {
            return dir;
        }
        format!("{}{}", home.unwrap_or_else(|| "/tmp".into()), if dir.is_empty() { String::new() } else { rest() })
    }

    fn apply_session_info(&self, r: &Value) {
        let mut st = self.st();
        if truthy(get(r, "configOptions")) {
            st.config_options = arr(get(r, "configOptions"));
        }
        if truthy(get(r, "models")) {
            st.models = get(r, "models").clone();
        }
        if truthy(get(r, "modes")) {
            st.modes = get(r, "modes").clone();
        }
    }

    fn model_option_index(st: &AcpState) -> Option<usize> {
        st.config_options.iter().position(|o| s(o, "category") == "model" || s(o, "id") == "model")
    }

    /// Agent settings other than the model (e.g. Copilot "Mode": agent / plan / autopilot), from
    /// config options and session modes. Shown as dropdowns in the UI.
    fn agent_options(st: &AcpState) -> Value {
        let mi = Self::model_option_index(st);
        let mut out: Vec<Value> = st
            .config_options
            .iter()
            .enumerate()
            .filter(|(i, o)| s(o, "type") == "select" && Some(*i) != mi)
            .map(|(_, o)| {
                json!({
                    "id": format!("config:{}", js_string(get(o, "id"))),
                    "name": if truthy(get(o, "name")) { get(o, "name").clone() } else { get(o, "id").clone() },
                    "description": first_str(o, &["description"], ""),
                    "current": get(o, "currentValue"),
                    "options": arr(get(o, "options")).iter().map(|x| json!({ "value": get(x, "value"), "name": if truthy(get(x, "name")) { get(x, "name").clone() } else { get(x, "value").clone() } })).collect::<Vec<_>>(),
                })
            })
            .collect();
        let modes = arr(get(&st.modes, "availableModes"));
        static MODE: OnceLock<Regex> = OnceLock::new();
        if !modes.is_empty() && !out.iter().any(|o| re(&MODE, "(?i)mode").is_match(&js_string(get(o, "name")))) {
            out.push(json!({
                "id": "mode", "name": "Mode", "description": "",
                "current": get(&st.modes, "currentModeId"),
                "options": modes.iter().map(|m| json!({ "value": get(m, "id"), "name": if truthy(get(m, "name")) { get(m, "name").clone() } else { get(m, "id").clone() } })).collect::<Vec<_>>(),
            }));
        }
        Value::Array(out)
    }

    fn connected(&self) -> Result<(Arc<AcpConnection>, String), String> {
        let st = self.st();
        match (&st.conn, &st.acp_session_id) {
            (Some(c), Some(sid)) => Ok((c.clone(), sid.clone())),
            _ => Err(format!("Agent {} is not connected", self.base.name())),
        }
    }

    pub async fn set_agent_option(&self, id: &str, value: Value) -> Result<(), String> {
        let (conn, sid) = self.connected()?;
        if id == "mode" {
            conn.request("session/set_mode", json!({ "sessionId": sid, "modeId": value }), 30000).await.map_err(|e| e.message)?;
            let mut st = self.st();
            if st.modes.is_object() {
                st.modes["currentModeId"] = value.clone();
            }
        } else {
            let config_id = id.strip_prefix("config:").unwrap_or(id).to_string();
            let r = conn
                .request("session/set_config_option", json!({ "sessionId": sid, "configId": config_id, "value": value }), 30000)
                .await
                .map_err(|e| e.message)?;
            let mut st = self.st();
            if truthy(get(&r, "configOptions")) {
                st.config_options = arr(get(&r, "configOptions"));
            } else if let Some(o) = st.config_options.iter_mut().find(|x| js_string(get(x, "id")) == config_id) {
                o["currentValue"] = value.clone();
            }
        }
        self.log(&format!("{id} set to {}", js_string(&value)));
        self.emit_updated();
        Ok(())
    }

    /// Approval policy for permission requests: 'ask' (default), 'reads' (read-only tools are approved
    /// automatically) or 'all' (everything is approved). Every automatic answer is shown in the chat.
    pub fn set_approval(&self, policy: &Value) {
        self.st().approval = approval_policy(policy);
        self.persist_open();
        self.emit_updated();
        let auto = {
            let st = self.st();
            st.permission.as_ref().and_then(|(p, _)| auto_answer(&st.approval, s(p, "kind"), get(p, "options")))
        };
        if let Some(a) = auto {
            let _ = self.answer_permission(&a);
        }
    }

    pub fn approval(&self) -> String {
        self.st().approval.clone()
    }

    fn fail(&self, message: &str) {
        {
            let mut b = self.base.state();
            if b.disconnected {
                return;
            }
            if b.status == "error" && b.error.as_str() == Some(message) {
                return;
            }
            b.error = json!(message);
        }
        self.log(&format!("error: {message}"));
        self.base.set_status("error", message);
        self.emit_updated();
    }

    // ---------- updates ----------

    fn flush_early(&self) {
        let (early, sid) = {
            let mut st = self.st();
            (std::mem::take(&mut st.early), st.acp_session_id.clone())
        };
        for p in early {
            if get(&p, "sessionId").as_str() == sid.as_deref() {
                self.on_notification("session/update", &p);
            }
        }
    }

    fn on_notification(&self, method: &str, p: &Value) {
        if method != "session/update" {
            return;
        }
        let psid = get(p, "sessionId");
        {
            let mut st = self.st();
            // Updates sent right after the session/new answer (e.g. the command list) can be read in the same chunk,
            // before the awaiting code has stored the new session id: keep them until it has.
            if truthy(psid) && st.acp_session_id.is_none() {
                st.early.push(p.clone());
                return;
            }
            if truthy(psid) && Some(js_string(psid)) != st.acp_session_id {
                return;
            }
        }
        let u = get(p, "update");
        self.base.state().last_output_at = util::now_ms();
        match s(u, "sessionUpdate") {
            "agent_thought_chunk" => self.append_thought(get(u, "content")),
            "agent_message_chunk" => self.append_text("assistant", get(u, "content")),
            "user_message_chunk" => self.append_text("user", get(u, "content")),
            "tool_call" => self.tool_call(u),
            "tool_call_update" => self.tool_update(u),
            "plan" => self.plan_update(u),
            "session_info_update" => {
                if u.get("title").is_some() {
                    self.st().title = s(u, "title").to_string();
                }
                self.emit_usage(true);
            }
            "available_commands_update" => self.st().commands = arr(get(u, "availableCommands")),
            "config_option_update" => {
                {
                    let mut st = self.st();
                    if truthy(get(u, "configOptions")) {
                        st.config_options = arr(get(u, "configOptions"));
                    }
                }
                self.update_model_label();
            }
            "current_model_update" => {
                {
                    let mut st = self.st();
                    if st.models.is_object() {
                        let v = util::or(get(u, "modelId"), get(u, "currentModelId")).clone();
                        set_or_remove(&mut st.models, "currentModelId", v);
                    }
                }
                self.update_model_label();
            }
            "current_mode_update" => {
                {
                    let mut st = self.st();
                    if st.modes.is_object() {
                        let v = util::or(get(u, "currentModeId"), get(u, "modeId")).clone();
                        set_or_remove(&mut st.modes, "currentModeId", v);
                    }
                }
                self.emit_updated();
            }
            "usage_update" => {
                // Context usage, sent while the agent works: shown live in the status bar.
                {
                    let mut st = self.st();
                    let prev = st.usage.clone();
                    let mut next = prev.as_object().cloned().unwrap_or_default();
                    let uu = get(u, "usage");
                    if truthy(uu) {
                        for k in ["inputTokens", "outputTokens", "thoughtTokens", "cachedReadTokens", "cachedWriteTokens", "totalTokens"] {
                            let v = get(uu, k);
                            if !v.is_null() {
                                next.insert(k.into(), v.clone());
                            } else if prev.is_null() {
                                next.insert(k.into(), Value::Null);
                            } else if let Some(pv) = prev.get(k) {
                                next.insert(k.into(), pv.clone());
                            } else {
                                next.remove(k);
                            }
                        }
                    }
                    for k in ["used", "size"] {
                        match u.get(k) {
                            Some(v) => {
                                next.insert(k.into(), v.clone());
                            }
                            None => {
                                next.remove(k);
                            }
                        }
                    }
                    if truthy(get(u, "cost")) {
                        next.insert("cost".into(), get(u, "cost").clone());
                    } else if let Some(c) = prev.get("cost") {
                        next.insert("cost".into(), c.clone());
                    } else {
                        next.remove("cost");
                    }
                    st.usage = Value::Object(next);
                }
                self.emit_usage(false);
            }
            _ => {}
        }
    }

    fn append_thought(&self, content: &Value) {
        let txt = content_to_text(content);
        if txt.is_empty() {
            return;
        }
        {
            let mut st = self.st();
            if let Some(last) = open_assistant(&mut st.messages) {
                if !s(last, "text").is_empty() || has_tools(last) {
                    last["done"] = json!(true);
                }
            }
            let i = current(&mut st.messages, "assistant");
            let m = &mut st.messages[i];
            m["thought"] = json!(format!("{}{txt}", s(m, "thought")));
        }
        self.set_activity("reasoning", "Reasoning…", json!({}));
        self.emit_messages(false);
    }

    fn append_text(&self, role: &str, content: &Value) {
        let txt = content_to_text(content);
        if txt.is_empty() {
            return;
        }
        {
            let mut st = self.st();
            if role == "assistant" {
                if let Some(last) = open_assistant(&mut st.messages) {
                    if has_tools(last) {
                        last["done"] = json!(true);
                    }
                }
            }
            let i = current(&mut st.messages, role);
            let m = &mut st.messages[i];
            m["text"] = json!(format!("{}{txt}", s(m, "text")));
        }
        if role == "assistant" {
            self.set_activity("responding", "Writing response…", json!({}));
        }
        self.emit_messages(false);
    }

    fn tool_call(&self, u: &Value) {
        let label = {
            let mut st = self.st();
            if truthy(get(u, "kind")) {
                st.tool_kinds.insert(js_string(get(u, "toolCallId")), js_string(get(u, "kind")));
            }
            if let Some(last) = open_assistant(&mut st.messages) {
                if !s(last, "text").is_empty() {
                    last["done"] = json!(true);
                }
            }
            let i = current(&mut st.messages, "assistant");
            let locations = normalize_locations(get(u, "locations"));
            let (text, diffs) = extract_content(get(u, "content"), get(u, "rawOutput"));
            let mut tool = json!({
                "id": get(u, "toolCallId"),
                "name": first_str(u, &["title", "kind"], "tool"),
                "kind": first_str(u, &["kind"], ""),
                "status": first_str(u, &["status"], "pending"),
                "locations": locations,
                "diffs": diffs,
                "result": text,
                "startedAt": util::now_ms(),
            });
            if let Some(input) = u.get("rawInput") {
                tool["input"] = input.clone();
            }
            let label = tool_label(&tool);
            let m = &mut st.messages[i];
            if !m["tools"].is_array() {
                m["tools"] = json!([]);
            }
            m["tools"].as_array_mut().unwrap().push(tool);
            label
        };
        self.set_activity("tool", &label, json!({}));
        self.emit_messages(false);
    }

    fn tool_update(&self, u: &Value) {
        let activity: Option<(&str, String)> = {
            let mut st = self.st();
            let id = get(u, "toolCallId").clone();
            let mut found: Option<Value> = None;
            let mut kind_update = None;
            for m in st.messages.iter_mut().rev() {
                let Some(t) = m.get_mut("tools").and_then(Value::as_array_mut).and_then(|a| a.iter_mut().find(|x| get(x, "id") == &id)) else {
                    continue;
                };
                if truthy(get(u, "status")) {
                    t["status"] = get(u, "status").clone();
                }
                if truthy(get(u, "title")) {
                    t["name"] = get(u, "title").clone();
                }
                if truthy(get(u, "kind")) {
                    t["kind"] = get(u, "kind").clone();
                    kind_update = Some(js_string(get(u, "kind")));
                }
                if let Some(input) = u.get("rawInput") {
                    t["input"] = input.clone();
                }
                if truthy(get(u, "locations")) {
                    t["locations"] = normalize_locations(get(u, "locations"));
                }
                let (text, diffs) = extract_content(get(u, "content"), get(u, "rawOutput"));
                if !text.is_empty() {
                    t["result"] = json!(text);
                }
                if !diffs.is_empty() {
                    let mut list = arr(get(t, "diffs"));
                    for d in diffs {
                        let idx = if truthy(get(&d, "path")) { list.iter().position(|x| get(x, "path") == get(&d, "path")) } else { None };
                        match idx {
                            Some(i) => list[i] = d,
                            None => list.push(d),
                        }
                    }
                    t["diffs"] = Value::Array(list);
                }
                if is_done_status(s(t, "status")) && !truthy(get(t, "completedAt")) {
                    t["completedAt"] = json!(util::now_ms());
                }
                found = Some(t.clone());
                break;
            }
            if let Some(k) = kind_update {
                st.tool_kinds.insert(js_string(&id), k);
            }
            found.map(|f| {
                if is_done_status(s(&f, "status")) {
                    let active = st
                        .messages
                        .last()
                        .and_then(|m| get(m, "tools").as_array())
                        .and_then(|a| a.iter().find(|x| matches!(s(x, "status"), "pending" | "running" | "in_progress")).cloned());
                    match active {
                        Some(a) => ("tool", tool_label(&a)),
                        None => ("thinking", "Processing tool result…".to_string()),
                    }
                } else {
                    ("tool", tool_label(&f))
                }
            })
        };
        if let Some((phase, detail)) = activity {
            self.set_activity(phase, &detail, json!({}));
        }
        self.emit_messages(false);
    }

    fn plan_update(&self, u: &Value) {
        let plan: Vec<Value> = arr(get(u, "entries"))
            .iter()
            .map(|e| json!({ "content": first_str(e, &["content"], ""), "status": first_str(e, &["status"], "pending"), "priority": first_str(e, &["priority"], "") }))
            .collect();
        self.st().plan = Value::Array(plan);
        self.emit_usage(true);
    }

    // ---------- permissions ----------

    fn ask_permission(&self, p: &Value) -> Reply {
        let tc = get(p, "toolCall");
        let options = Value::Array(arr(get(p, "options")).iter().map(|o| json!({ "id": get(o, "optionId"), "name": get(o, "name"), "kind": get(o, "kind") })).collect());
        let title = first_str(tc, &["title", "kind"], "Tool call");
        let (kind, approval) = {
            let st = self.st();
            // The tool kind (read, edit, execute, ...) comes with the request or with the earlier tool_call update.
            let kind = Some(s(tc, "kind").to_string())
                .filter(|k| !k.is_empty())
                .or_else(|| st.tool_kinds.get(&js_string(get(tc, "toolCallId"))).cloned().filter(|k| !k.is_empty()))
                .unwrap_or_else(|| "other".into());
            (kind, st.approval.clone())
        };
        if let Some(auto) = auto_answer(&approval, &kind, &options) {
            let opt_name = arr(&options).iter().find(|o| get(o, "id") == &auto).map(|o| js_string(get(o, "name"))).unwrap_or_else(|| js_string(&auto));
            let which = if approval == "all" { "all" } else { "read-only" };
            self.st().messages.push(system_msg("a", format!("Auto-approved ({which}): {title} → {opt_name}")));
            self.emit_messages(true);
            self.log(&format!("auto-approved {kind}: {title}"));
            return Reply::Now(Ok(json!({ "outcome": { "outcome": "selected", "optionId": auto } })));
        }
        let (tx, rx) = oneshot::channel();
        let mut info = json!({ "id": format!("perm{}", util::now_ms()), "title": title, "kind": kind, "options": options });
        if let Some(input) = tc.get("rawInput") {
            info["input"] = input.clone();
        }
        self.st().permission = Some((info.clone(), tx));
        self.base.set_status("waiting", "permission");
        self.set_activity("permission", &format!("Waiting for permission: {title}"), json!({}));
        self.emit_updated();
        self.emit_agent("agent:permission", "permission", info);
        Reply::Later(rx)
    }

    pub fn permission_info(&self) -> Value {
        self.st().permission.as_ref().map(|(p, _)| p.clone()).unwrap_or(Value::Null)
    }

    pub fn answer_permission(&self, option_id: &Value) -> Result<(), String> {
        let Some((_, tx)) = self.st().permission.take() else { return Err("No pending permission request".into()) };
        let _ = tx.send(Ok(if truthy(option_id) {
            json!({ "outcome": { "outcome": "selected", "optionId": option_id } })
        } else {
            json!({ "outcome": { "outcome": "cancelled" } })
        }));
        self.base.set_status("working", "permission answered");
        self.set_activity("thinking", "Continuing…", json!({}));
        self.emit_updated();
        self.emit_agent("agent:permission", "permission", Value::Null);
        Ok(())
    }

    // ---------- interface shared with the OpenCode HTTP agent session ----------

    pub async fn send_text(self: &Arc<Self>, text: &str) -> ApiResult {
        self.connected()?;
        static SLASH: OnceLock<Regex> = OnceLock::new();
        if re(&SLASH, r"^[/]\S").is_match(text.trim()) {
            let r = self.run_slash(text).await?;
            if s(&r, "handled") == "ui" {
                return Err(format!("/{} needs the app window and cannot be sent", s(&r, "name")));
            }
            return Ok(Value::Null);
        }
        self.prompt(text);
        Ok(Value::Null)
    }

    fn prompt(&self, text: &str) {
        self.base.state().had_input = true;
        let (n, prev, done_tx) = {
            let mut st = self.st();
            if let Some(last) = st.messages.last_mut() {
                if !truthy(get(last, "done")) {
                    last["done"] = json!(true);
                }
            }
            let now = util::now_ms();
            st.messages.push(json!({ "id": format!("u{now}"), "role": "user", "text": text, "time": now, "done": true }));
            st.in_flight += 1;
            let (tx, rx) = oneshot::channel::<()>();
            (st.in_flight, st.queue.replace(rx), tx)
        };
        self.emit_messages(true);
        self.base.set_status("working", "input");
        if n == 1 {
            self.set_activity("thinking", "Waiting for model…", json!({}));
        } else {
            self.emit_usage(true);
        }
        let Some(me) = self.me.upgrade() else { return };
        let text = text.to_string();
        // ACP runs one turn at a time; further prompts wait for the current one.
        spawn(async move {
            if let Some(p) = prev {
                let _ = p.await;
            }
            me.run_turn(&text).await;
            let _ = done_tx.send(());
        });
    }

    async fn run_turn(&self, text: &str) {
        self.set_activity("thinking", "Waiting for model…", json!({}));
        let (conn, sid) = {
            let st = self.st();
            (st.conn.clone(), st.acp_session_id.clone())
        };
        let r = match conn {
            Some(c) => c.request("session/prompt", json!({ "sessionId": sid, "prompt": [{ "type": "text", "text": text }] }), 0).await,
            None => Err(RpcError::msg(format!("Agent {} is not connected", self.base.name()))),
        };
        match r {
            Ok(r) => {
                let has_usage = truthy(get(&r, "usage"));
                {
                    let mut st = self.st();
                    if let Some(cur) = st.messages.last_mut() {
                        if !truthy(get(cur, "done")) {
                            cur["done"] = json!(true);
                        }
                    }
                    if has_usage {
                        // Token counts of the finished turn, summed up for the session.
                        let t = st.usage.clone();
                        let u = get(&r, "usage");
                        let n = |v: &Value, k: &str| util::js_number(get(v, k)).filter(|f| *f != 0.0 && !f.is_nan()).unwrap_or(0.0);
                        let total = if n(u, "totalTokens") != 0.0 { n(u, "totalTokens") } else { n(u, "inputTokens") + n(u, "outputTokens") + n(u, "thoughtTokens") };
                        st.usage = util::spread(
                            &t,
                            &json!({
                                "inputTokens": num(n(&t, "inputTokens") + n(u, "inputTokens")),
                                "outputTokens": num(n(&t, "outputTokens") + n(u, "outputTokens")),
                                "thoughtTokens": num(n(&t, "thoughtTokens") + n(u, "thoughtTokens")),
                                "cachedReadTokens": num(n(&t, "cachedReadTokens") + n(u, "cachedReadTokens")),
                                "cachedWriteTokens": num(n(&t, "cachedWriteTokens") + n(u, "cachedWriteTokens")),
                                "totalTokens": num(n(&t, "totalTokens") + total),
                                "turns": num(n(&t, "turns") + 1.0),
                            }),
                        );
                    }
                }
                if has_usage {
                    self.emit_usage(true);
                }
                let stop = get(&r, "stopReason");
                if truthy(stop) && stop.as_str() != Some("end_turn") {
                    self.st().messages.push(system_msg("s", format!("Stopped: {}", js_string(stop))));
                }
                self.emit_messages(true);
                if self.turn_finished() {
                    self.idle();
                    self.base.set_status("waiting", &if truthy(stop) { js_string(stop) } else { String::new() });
                } else {
                    self.emit_usage(true);
                }
            }
            Err(e) => {
                let text = self.explain(&e);
                self.st().messages.push(system_msg("e", text));
                self.emit_messages(true);
                if self.turn_finished() {
                    self.idle();
                    self.base.set_status("waiting", "error");
                } else {
                    self.emit_usage(true);
                }
            }
        }
    }

    /// Decrements the in-flight count; true when no turn is left.
    fn turn_finished(&self) -> bool {
        let mut st = self.st();
        st.in_flight = (st.in_flight - 1).max(0);
        st.in_flight == 0
    }

    pub fn interrupt(&self) {
        if self.st().permission.is_some() {
            let _ = self.answer_permission(&Value::Null);
        }
        if let Ok((conn, sid)) = self.connected() {
            conn.notify("session/cancel", json!({ "sessionId": sid }));
        }
    }

    pub fn messages(&self) -> Value {
        Value::Array(self.st().messages.clone())
    }

    pub fn read_output_text(&self, lines: usize) -> Value {
        let st = self.st();
        let start = st.messages.len().saturating_sub(lines);
        let text = st.messages[start..]
            .iter()
            .map(|m| {
                let mut out = format!("[{}] {}", js_string(get(m, "role")), s(m, "text"));
                for t in arr(get(m, "tools")) {
                    out.push_str(&format!("\n  (tool {}: {})", js_string(get(&t, "name")), js_string(get(&t, "status"))));
                }
                out
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        json!({ "text": text, "marker": st.messages.len() })
    }

    pub fn last_assistant_text(&self) -> String {
        self.st().messages.iter().rev().find(|m| s(m, "role") == "assistant" && !s(m, "text").is_empty()).map(|m| s(m, "text").to_string()).unwrap_or_default()
    }

    pub fn slash_commands(&self) -> Value {
        let commands: Vec<Value> = self
            .st()
            .commands
            .iter()
            .map(|c| {
                let mut o = json!({ "name": get(c, "name"), "description": first_str(c, &["description"], "") });
                let hint = get(get(c, "input"), "hint");
                if truthy(hint) {
                    o["args"] = json!(format!("<{}>", js_string(hint)));
                }
                o
            })
            .collect();
        json!({ "builtin": builtins(), "commands": commands, "skills": [] })
    }

    pub async fn run_slash(self: &Arc<Self>, input: &str) -> ApiResult {
        let input = input.trim();
        // "!cmd" is not an ACP feature: hand it to the agent as text (some agents run it as shell).
        if input.starts_with('!') {
            self.prompt(input);
            return Ok(json!({ "ok": true }));
        }
        static CMD: OnceLock<Regex> = OnceLock::new();
        let Some(m) = re(&CMD, r"^/(\S+)\s*([\s\S]*)$").captures(input) else { return Err("Not a slash command".into()) };
        let name = m[1].to_string();
        if matches!(name.as_str(), "model" | "login" | "help") {
            return Ok(json!({ "handled": "ui", "name": name }));
        }
        if name == "stop" {
            self.interrupt();
            return Ok(json!({ "ok": true }));
        }
        if name == "new" {
            let conn = self.st().conn.clone().ok_or_else(|| format!("Agent {} is not connected", self.base.name()))?;
            self.st().acp_session_id = None;
            let r = conn.request("session/new", json!({ "cwd": self.cwd_for_agent(), "mcpServers": [] }), 60000).await.map_err(|e| e.message)?;
            {
                let mut st = self.st();
                st.acp_session_id = r.get("sessionId").filter(|v| !v.is_null()).map(js_string);
                st.messages.clear();
                st.usage = Value::Null;
                st.plan = json!([]);
                st.title.clear();
            }
            self.idle();
            self.apply_session_info(&r);
            self.flush_early();
            self.apply_chosen_model().await;
            self.persist_open();
            self.emit_messages(true);
            self.emit_updated();
            return Ok(json!({ "ok": true }));
        }
        // Agent commands are invoked by sending the command as prompt text.
        self.prompt(input);
        Ok(json!({ "ok": true }))
    }

    pub fn list_models(&self) -> Value {
        let st = self.st();
        let mut models: Vec<Value> = vec![];
        let mut current: Option<Value> = None;
        if let Some(i) = Self::model_option_index(&st) {
            let opt = &st.config_options[i];
            static PFX: OnceLock<Regex> = OnceLock::new();
            models = arr(get(opt, "options"))
                .iter()
                .map(|o| {
                    let value = js_string(get(o, "value"));
                    let label = if truthy(get(o, "name")) { js_string(get(o, "name")) } else { value.clone() };
                    let mut parts = value.split('/');
                    let provider = parts.next().unwrap_or("").to_string();
                    let rest: Vec<&str> = parts.collect();
                    if !rest.is_empty() {
                        json!({ "providerID": provider, "id": rest.join("/"), "name": re(&PFX, r"^[^/]+/").replace(&label, "").into_owned(), "value": get(o, "value"), "variants": [] })
                    } else {
                        json!({ "providerID": self.acp_agent, "id": get(o, "value"), "name": if truthy(get(o, "name")) { get(o, "name").clone() } else { get(o, "value").clone() }, "value": get(o, "value"), "variants": [] })
                    }
                })
                .collect();
            current = models.iter().find(|x| get(x, "value") == get(opt, "currentValue")).cloned();
        } else if st.models.is_object() {
            models = arr(get(&st.models, "availableModels"))
                .iter()
                .map(|x| json!({ "providerID": self.acp_agent, "id": get(x, "modelId"), "name": if truthy(get(x, "name")) { get(x, "name").clone() } else { get(x, "modelId").clone() }, "value": get(x, "modelId"), "variants": [] }))
                .collect();
            current = models.iter().find(|x| get(x, "value") == get(&st.models, "currentModelId")).cloned();
        }
        let current = current.map(|c| json!({ "providerID": get(&c, "providerID"), "id": get(&c, "id"), "variant": "" })).unwrap_or(Value::Null);
        json!({ "current": current, "models": models })
    }

    pub async fn change_model(&self, provider_id: &str, id: &str) -> Result<(), String> {
        let models = arr(get(&self.list_models(), "models"));
        let m = models.iter().find(|x| js_string(get(x, "providerID")) == provider_id && js_string(get(x, "id")) == id).ok_or("Unknown model")?;
        let value = get(m, "value").clone();
        self.set_model_value(&value).await.map_err(|e| e.message)?;
        self.st().chosen_model = json!({ "value": value });
        self.persist_open();
        self.log(&format!("model set to {}", js_string(&value)));
        Ok(())
    }

    async fn set_model_value(&self, value: &Value) -> Result<(), RpcError> {
        let (conn, sid, opt_id) = {
            let st = self.st();
            (st.conn.clone(), st.acp_session_id.clone(), Self::model_option_index(&st).map(|i| get(&st.config_options[i], "id").clone()))
        };
        let conn = conn.ok_or_else(|| RpcError::msg(format!("Agent {} is not connected", self.base.name())))?;
        if let Some(opt_id) = opt_id {
            let r = conn.request("session/set_config_option", json!({ "sessionId": sid, "configId": opt_id, "value": value }), 30000).await?;
            let mut st = self.st();
            if truthy(get(&r, "configOptions")) {
                st.config_options = arr(get(&r, "configOptions"));
            } else if let Some(i) = Self::model_option_index(&st) {
                st.config_options[i]["currentValue"] = value.clone();
            }
        } else {
            conn.request("session/set_model", json!({ "sessionId": sid, "modelId": value }), 30000).await?;
            let mut st = self.st();
            if st.models.is_object() {
                st.models["currentModelId"] = value.clone();
            }
        }
        self.update_model_label();
        Ok(())
    }

    async fn apply_chosen_model(&self) {
        let v = get(&self.st().chosen_model, "value").clone();
        if truthy(&v) {
            if let Err(e) = self.set_model_value(&v).await {
                self.log(&format!("could not apply model {}: {}", js_string(&v), e.message));
            }
        }
        self.update_model_label();
    }

    fn update_model_label(&self) {
        {
            let mut st = self.st();
            if let Some(i) = Self::model_option_index(&st) {
                let cv = get(&st.config_options[i], "currentValue").clone();
                st.model = if truthy(&cv) { js_string(&cv) } else { String::new() };
            } else if st.models.is_object() {
                let cur = get(&st.models, "currentModelId").clone();
                let x = arr(get(&st.models, "availableModels")).into_iter().find(|y| get(y, "modelId") == &cur);
                st.model = match x {
                    Some(x) => js_string(get(&x, "name")),
                    None if truthy(&cur) => js_string(&cur),
                    None => String::new(),
                };
            }
        }
        self.emit_updated();
    }

    pub fn login_command(&self) -> Result<String, String> {
        let def = self.agent_def();
        let Some(login) = def.login else { return Err(format!("No login command is known for {}; log in from a terminal.", def.name)) };
        let p = self.project();
        let configured = s(get(&p, "acpCommands"), &self.acp_agent);
        let mut bin = if configured.is_empty() { def.bin.clone() } else { configured.to_string() };
        let local = s(&p, "type") == "local";
        if local && self.acp_agent == "opencode" && bin == "opencode" {
            let conf = self.core().map(|c| termclaw_opencode::configured_path(&c)).unwrap_or_default();
            bin = termclaw_opencode::find_opencode(Some(conf.as_str()).filter(|x| !x.is_empty())).unwrap_or(bin);
        }
        let login = login.join(" ");
        if local && IS_WIN {
            return Ok(format!("& '{}' {login}", bin.replace('\'', "''")));
        }
        let quoted = if bin.contains(|c: char| c.is_whitespace() || c == '\'' || c == '"') { shq(&bin) } else { bin };
        Ok(format!("{quoted} {login}"))
    }

    pub fn acp_session_id(&self) -> Option<String> {
        self.st().acp_session_id.clone()
    }
    pub fn usage(&self) -> Value {
        self.st().usage.clone()
    }
    pub fn activity(&self) -> Value {
        self.st().activity.clone()
    }

    fn close_conn(&self) {
        let pending = {
            let mut st = self.st();
            st.closed = true;
            abort(&mut st.usage_timer);
            abort(&mut st.msg_timer);
            st.permission.is_some()
        };
        if pending {
            let _ = self.answer_permission(&Value::Null);
        }
        if let Some(c) = self.st().conn.take() {
            c.kill();
        }
    }
}

fn set_or_remove(target: &mut Value, key: &str, v: Value) {
    if v.is_null() {
        if let Some(m) = target.as_object_mut() {
            m.remove(key);
        }
    } else {
        target[key] = v;
    }
}

impl Session for AcpSession {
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
        let name = self.agent_def().name;
        let st = self.st();
        util::spread(
            &base,
            &json!({
                "acpAgent": self.acp_agent,
                "agentName": name,
                "agentSessionId": st.acp_session_id,
                "model": st.model,
                "title": st.title,
                "permission": st.permission.as_ref().map(|(p, _)| p.clone()),
                "usage": if truthy(&st.usage) { st.usage.clone() } else { Value::Null },
                "activity": st.activity,
                "plan": if st.plan.is_array() { st.plan.clone() } else { json!([]) },
                "queuedCount": (st.in_flight - 1).max(0),
                "approval": st.approval,
                "agentOptions": Self::agent_options(&st),
            }),
        )
    }
    fn persist_extra(&self) -> Value {
        let st = self.st();
        json!({
            "acpAgent": self.acp_agent,
            "acpSessionId": st.acp_session_id,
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
    fn close(&self, _kill_tmux: bool) {
        self.close_conn();
    }
    /// Stops the agent process and starts it again; the conversation is resumed.
    fn reconnect(&self) {
        self.close_conn();
        self.base.state().disconnected = false;
        self.do_start();
    }
    /// Stops the agent process; reconnect() starts it again and resumes the conversation.
    fn disconnect(&self) {
        if self.base.state().disconnected {
            return;
        }
        self.close_conn();
        self.base.set_disconnected();
    }
    fn is_running(&self) -> bool {
        self.st().conn.is_some()
    }
    fn agent_call(self: Arc<Self>, method: &str, a: Args) -> Option<BoxFuture<'static, ApiResult>> {
        let me = self;
        let f: BoxFuture<'static, ApiResult> = match method {
            "refresh" | "messages" => async move { Ok(me.messages()) }.boxed(),
            "interrupt" => async move {
                me.interrupt();
                Ok(Value::Null)
            }
            .boxed(),
            "refreshModel" => async move {
                me.update_model_label();
                Ok(Value::Null)
            }
            .boxed(),
            "getLog" => async move { Ok(json!(me.get_log())) }.boxed(),
            "setApproval" => async move {
                me.set_approval(a.get(0));
                Ok(Value::Null)
            }
            .boxed(),
            "setAgentOption" => async move { me.set_agent_option(&a.str(0), a.value(1)).await.map(|_| Value::Null) }.boxed(),
            "answerPermission" => async move { me.answer_permission(a.get(0)).map(|_| Value::Null) }.boxed(),
            "slashCommands" => async move { Ok(me.slash_commands()) }.boxed(),
            "runSlash" => async move { me.run_slash(&a.str(0)).await }.boxed(),
            "listModels" => async move { Ok(me.list_models()) }.boxed(),
            "changeModel" => async move { me.change_model(&a.str(0), &a.str(1)).await.map(|_| Value::Null) }.boxed(),
            "lastAssistantText" => async move { Ok(json!(me.last_assistant_text())) }.boxed(),
            "loginCommand" => async move {
                tokio::task::spawn_blocking(move || me.login_command()).await.map_err(|e| e.to_string())?.map(Value::String)
            }
            .boxed(),
            _ => return None,
        };
        Some(f)
    }
}

/// Enriched `PATH` for local Unix ACP spawns: macOS/Linux GUI apps inherit a minimal `PATH`
/// (`/usr/bin:/bin:/usr/sbin:/sbin`) and miss user-installed CLIs like `~/.local/bin/copilot`
/// or Homebrew tools. Cached once per process.
#[cfg(not(windows))]
fn local_unix_path() -> String {
    static CACHED: OnceLock<String> = OnceLock::new();
    CACHED
        .get_or_init(|| {
            let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
            let login_path = std::process::Command::new(&shell)
                .args(["-lc", "printf '@@PATH=%s@@' \"$PATH\""])
                .stdin(std::process::Stdio::null())
                .output()
                .ok()
                .and_then(|o| {
                    let out = String::from_utf8_lossy(&o.stdout);
                    let start = out.find("@@PATH=")? + 7;
                    let end = out[start..].find("@@")? + start;
                    Some(out[start..end].to_string())
                })
                .unwrap_or_default();
            let current = std::env::var("PATH").unwrap_or_default();
            let home = connect::home();
            let extras = [
                home.join(".local/bin").to_string_lossy().to_string(),
                home.join(".opencode/bin").to_string_lossy().to_string(),
                home.join(".cargo/bin").to_string_lossy().to_string(),
                home.join(".npm-global/bin").to_string_lossy().to_string(),
                "/opt/homebrew/bin".into(),
                "/opt/homebrew/sbin".into(),
                "/usr/local/bin".into(),
                "/usr/bin".into(),
                "/bin".into(),
                "/usr/sbin".into(),
                "/sbin".into(),
            ];
            merge_unix_paths(&[login_path.as_str(), current.as_str()], &extras)
        })
        .clone()
}

#[cfg(not(windows))]
fn merge_unix_paths(sources: &[&str], extras: &[String]) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for src in sources {
        for part in src.split(':') {
            let p = part.trim();
            if !p.is_empty() && seen.insert(p.to_string()) {
                out.push(p.to_string());
            }
        }
    }
    for part in extras {
        let p = part.trim();
        if !p.is_empty() && seen.insert(p.to_string()) {
            out.push(p.to_string());
        }
    }
    out.join(":")
}

/// Resolves a bare command name against `path_env` (or expands `~` for explicit paths).
#[cfg(not(windows))]
fn resolve_local_bin(cmd: &str, path_env: &str) -> String {
    use std::os::unix::fs::PermissionsExt;
    if cmd.contains('/') {
        return connect::expand_home(cmd).to_string_lossy().to_string();
    }
    for dir in path_env.split(':').filter(|d| !d.is_empty()) {
        let cand = std::path::Path::new(dir).join(cmd);
        if let Ok(meta) = std::fs::metadata(&cand) {
            if meta.is_file() && (meta.permissions().mode() & 0o111 != 0) {
                return cand.to_string_lossy().to_string();
            }
        }
    }
    cmd.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(not(windows))]
    #[test]
    fn unix_path_resolution() {
        let merged = merge_unix_paths(&["/a:/b:/a", "/b:/c"], &["/c".into(), "/d".into()]);
        assert_eq!(merged, "/a:/b:/c:/d");
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("copilot");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let path_env = format!("/nonexistent:{}", dir.path().display());
        assert_eq!(resolve_local_bin("copilot", &path_env), bin.to_string_lossy());
        assert_eq!(resolve_local_bin("definitely-missing-bin", &path_env), "definitely-missing-bin");
    }

    #[test]
    fn content_and_tools() {
        assert_eq!(content_to_text(&json!({ "type": "resource_link", "uri": "file:///a" })), "[file:///a]");
        assert_eq!(content_to_text(&json!({ "type": "image", "mimeType": "image/png" })), "[image: image/png]");
        let (text, diffs) = extract_content(&json!([{ "type": "content", "content": { "type": "text", "text": "ok" } }, { "type": "diff", "path": "a", "newText": "x" }]), &Value::Null);
        assert_eq!(text, "ok");
        assert_eq!(diffs, vec![json!({ "path": "a", "oldText": "", "newText": "x" })]);
        let (text, _) = extract_content(&json!([]), &json!({ "a": 1 }));
        assert_eq!(text, "{\n  \"a\": 1\n}");
        assert_eq!(tool_subject_text(&json!({}), &json!([{ "path": "x.txt", "line": 12 }])), "x.txt:12");
        assert_eq!(normalize_locations(&json!([{ "path": "a" }, { "line": 2 }])), json!([{ "path": "a", "line": null }]));
    }

    #[test]
    fn auto_answers() {
        let opts = json!([{ "id": "no", "kind": "reject_once" }, { "id": "ok", "kind": "allow_once" }]);
        assert_eq!(auto_answer("reads", "read", &opts), Some(json!("ok")));
        assert_eq!(auto_answer("reads", "edit", &opts), None);
        assert_eq!(auto_answer("all", "edit", &opts), Some(json!("ok")));
        assert_eq!(auto_answer("ask", "read", &opts), None);
    }

    #[test]
    fn current_message() {
        let mut msgs = vec![];
        let i = current(&mut msgs, "assistant");
        assert_eq!(i, 0);
        assert_eq!(current(&mut msgs, "assistant"), 0);
        assert_eq!(current(&mut msgs, "user"), 1);
        assert_eq!(msgs[0]["done"], json!(true));
    }

    #[test]
    fn copilot_project_mcp_config_detection() {
        let dir = tempfile::tempdir().unwrap();
        assert!(copilot_local_mcp_args(dir.path()).is_empty());

        std::fs::write(dir.path().join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();
        assert_eq!(copilot_local_mcp_args(dir.path()), vec!["--additional-mcp-config", "@.mcp.json"]);

        let remote = copilot_remote_exec_line(&["--acp".into()]);
        assert!(remote.contains("--additional-mcp-config \"@$f\""));
        assert!(remote.contains(".mcp.json"));
    }
}

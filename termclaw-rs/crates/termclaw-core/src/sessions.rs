//! Session manager (port of `src/main/sessions.js` plus the session part of main.js):
//! owns all terminal sessions (portable-pty + vt100 mirror) and agent sessions, tracks their
//! status (starting | working | waiting | exited | error | disconnected), persists open sessions and
//! sends the renderer events (`session:opened|closed|updated|status`, `sessions:reordered`).
//!
//! Agent / ACP sessions live in the agent crate: it implements [`Session`] and registers a
//! [`Factory`] for kind "agent" / "acp" with [`register_factory`].
use crate::api::{self, ApiResult, Args, Registry};
use crate::connect;
use crate::core::Core;
use crate::pty::{Pty, SpawnOptions};
use crate::store::HOSTS_PROJECT_ID;
use crate::terminal::Terminal;
use crate::utf8::Utf8Decoder;
use crate::util::{self, get, s, truthy};
use futures::future::BoxFuture;
use regex::Regex;
use serde_json::{json, Value};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock, Weak};
use std::time::Duration;

const RAW_LIMIT: usize = 512 * 1024;
const BELL_GRACE_MS: i64 = 1000;
const RESIZE_GRACE_MS: i64 = 800;
const DISCONNECTED_MSG: &str = "\r\n\x1b[33m[termclaw] Disconnected. Reconnect to continue\x1b[0m\r\n";

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).expect("regex"))
}
fn osc_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)")
}

/// True when the data holds a BEL that is not the terminator of an OSC sequence.
pub fn contains_bell(data: &str) -> bool {
    data.contains('\x07') && osc_re().replace_all(data, "").contains('\x07')
}

/// Plain text of terminal output: escape sequences removed, carriage returns emulated.
pub fn strip_ansi(text: &str) -> String {
    static CSI: OnceLock<Regex> = OnceLock::new();
    static DCS: OnceLock<Regex> = OnceLock::new();
    static CHARSET: OnceLock<Regex> = OnceLock::new();
    static SINGLE: OnceLock<Regex> = OnceLock::new();
    let t = osc_re().replace_all(text, "");
    let t = re(&CSI, r"\x1b\[[0-9;?<>=!]*[ -/]*[@-~]").replace_all(&t, "");
    let t = re(&DCS, r"(?s)\x1b[PX^_].*?\x1b\\").replace_all(&t, "");
    let t = re(&CHARSET, r"\x1b[()*+][0-9A-Za-z]").replace_all(&t, "");
    let t = re(&SINGLE, r"\x1b[=>78DEHMNOZc]").replace_all(&t, "");
    let t = t.replace('\x07', "");
    t.split('\n')
        .map(|line| {
            let l = line.strip_suffix('\r').unwrap_or(line);
            l.rsplit('\r').next().unwrap_or("").to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// ssh's password prompt ("user@host's password:", keyboard-interactive "Password:") ends the output.
pub fn is_password_prompt(text: &str) -> bool {
    static R: OnceLock<Regex> = OnceLock::new();
    re(&R, r"(?i)password[^\n]*:\s*$").is_match(&strip_ansi(text))
}

// ---------------------------------------------------------------------------------------------
// Session trait and shared state

/// Fields every session has (BaseSession in sessions.js).
pub struct Base {
    pub id: String,
    pub project_id: String,
    pub kind: String,
    pub created_at: i64,
    pub core: Weak<Core>,
    pub st: Mutex<BaseState>,
}

#[derive(Clone, Debug)]
pub struct BaseState {
    pub name: String,
    pub command: String,
    pub shared: bool,
    pub status: String,
    pub disconnected: bool,
    pub last_output_at: i64,
    pub had_input: bool,
    pub exit_code: Value,
    pub error: Value,
}

impl Base {
    /// `opts` as in sessions.js (`id`, `name`, `command`, `kind`, `shared`, `disconnected`).
    pub fn new(core: &Arc<Core>, project_id: &str, opts: &Value) -> Base {
        let now = util::now_ms();
        let id = Some(s(opts, "id")).filter(|v| !v.is_empty()).map(str::to_string).unwrap_or_else(util::uid);
        let kind = Some(s(opts, "kind")).filter(|v| !v.is_empty()).unwrap_or("terminal").to_string();
        Base {
            id,
            project_id: project_id.into(),
            kind,
            created_at: now,
            core: Arc::downgrade(core),
            st: Mutex::new(BaseState {
                name: s(opts, "name").into(),
                command: s(opts, "command").into(),
                shared: opts.get("shared").filter(|v| !v.is_null()).is_none_or(truthy),
                status: "starting".into(),
                disconnected: truthy(get(opts, "disconnected")),
                last_output_at: now,
                had_input: false,
                exit_code: Value::Null,
                error: Value::Null,
            }),
        }
    }

    pub fn state(&self) -> std::sync::MutexGuard<'_, BaseState> {
        self.st.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn name(&self) -> String {
        self.state().name.clone()
    }
    pub fn status(&self) -> String {
        self.state().status.clone()
    }
    pub fn core(&self) -> Option<Arc<Core>> {
        self.core.upgrade()
    }
    pub fn project(&self) -> Option<Value> {
        self.core()?.store().get_session_project(&self.project_id)
    }

    /// Changes the status and tells the renderer (and maybe the user, see [`on_status`]).
    pub fn set_status(&self, status: &str, reason: &str) {
        let prev = {
            let mut st = self.state();
            if st.status == status {
                return;
            }
            std::mem::replace(&mut st.status, status.to_string())
        };
        if let Some(core) = self.core() {
            on_status(&core, self, &prev, reason);
        }
    }

    /// The common part of `info()`.
    pub fn info(&self) -> Value {
        let p = self.project();
        let st = self.state().clone();
        json!({
            "id": self.id,
            "projectId": self.project_id,
            "project": p.as_ref().map(|p| s(p, "name").to_string()).unwrap_or_else(|| "?".into()),
            "name": st.name,
            "kind": self.kind,
            "command": st.command,
            "status": st.status,
            "shared": st.shared,
            "lastOutputAt": st.last_output_at,
            "createdAt": self.created_at,
            "exitCode": st.exit_code,
            "error": st.error,
            "hostId": p.as_ref().map(|p| get(p, "hostId").clone()).unwrap_or(json!("")),
            "type": p.as_ref().map(|p| get(p, "type").clone()).unwrap_or(json!("")),
        })
    }

    /// Marks the session disconnected; implementations close their connection first.
    pub fn set_disconnected(&self) {
        {
            let mut st = self.state();
            st.disconnected = true;
            st.error = Value::Null;
        }
        self.set_status("disconnected", "user");
        if let Some(core) = self.core() {
            emit_exit(&core, &self.id);
        }
    }

    pub fn threshold_ms(&self) -> i64 {
        let Some(core) = self.core() else { return 5000 };
        let p = self.project();
        let sec = p
            .as_ref()
            .map(|p| get(p, "thresholdSec").clone())
            .filter(truthy)
            .or_else(|| Some(get(core.store().settings(), "defaultThresholdSec").clone()).filter(truthy))
            .and_then(|v| util::js_number(&v))
            .unwrap_or(5.0);
        (sec * 1000.0) as i64
    }
}

/// A session in the session list. The agent crate implements it for agent / ACP sessions;
/// the optional `agent_*` capabilities default to "not supported".
pub trait Session: Send + Sync + 'static {
    fn base(&self) -> &Base;
    fn as_any(&self) -> &dyn Any;

    /// Starts the session after it was added to the list (spawn, connect).
    fn start(&self) {}
    fn info(&self) -> Value {
        self.base().info()
    }
    /// Extra fields stored in `openSessions` (shell, hostId, tmux, agent session ids, ...).
    fn persist_extra(&self) -> Value {
        json!({})
    }
    fn write(&self, _data: &str, _internal: bool) {}
    /// Sends a prompt (followed by Enter); errors when the session is not running.
    fn send(self: Arc<Self>, text: String, enter: bool) -> BoxFuture<'static, ApiResult>;
    fn resize(&self, _cols: i64, _rows: i64) {}
    fn serialize(&self) -> String {
        String::new()
    }
    /// `readOutput({lines, since})` → `{text, marker, truncated?}`.
    fn read_output(&self, _lines: usize, _since: Option<i64>) -> Value {
        json!({ "text": "", "marker": 0 })
    }
    fn close(&self, _kill_tmux: bool) {}
    fn reconnect(&self) {}
    fn disconnect(&self) {}
    /// True while a process / connection is alive (`s.pty` in JS).
    fn is_running(&self) -> bool {
        false
    }
    /// Directory the shell reported (OSC 7).
    fn cwd(&self) -> Option<String> {
        None
    }
    /// Agent capabilities (`agentInterrupt`, `agentSetModel`, ...); `None` = not supported.
    fn agent_call(self: Arc<Self>, _method: &str, _args: Args) -> Option<BoxFuture<'static, ApiResult>> {
        None
    }
}

pub type SessionRef = Arc<dyn Session>;
/// Creates an agent / ACP session: (core, project, opts with the final name) → session.
pub type Factory = Arc<dyn Fn(&Arc<Core>, &Value, &Value) -> Result<SessionRef, String> + Send + Sync>;

// ---------------------------------------------------------------------------------------------
// Events (main.js wiring)

fn send_info(core: &Arc<Core>, channel: &str, id: &str) {
    if let Some(sess) = manager(core).get(id) {
        core.send(channel, sess.info());
    }
}

/// `mgr.emit('updated', s)`.
pub fn emit_updated(core: &Arc<Core>, id: &str) {
    send_info(core, "session:updated", id);
    core.fire("session:updated", &json!({ "id": id }));
}

/// `mgr.emit('exit', s)`: renderer update plus the "session:exit" hook.
pub fn emit_exit(core: &Arc<Core>, id: &str) {
    send_info(core, "session:updated", id);
    core.fire("session:exit", &json!({ "id": id }));
}

/// Agent events (`agent:messages|live|log|permission|question`) as `{id, <field>: value}`.
pub fn emit_agent(core: &Arc<Core>, channel: &str, id: &str, field: &str, value: Value) {
    let mut m = serde_json::Map::new();
    m.insert("id".into(), json!(id));
    m.insert(field.into(), value);
    core.send(channel, Value::Object(m));
}

fn on_status(core: &Arc<Core>, b: &Base, prev: &str, reason: &str) {
    let st = b.state().clone();
    core.send(
        "session:status",
        json!({ "id": b.id, "status": st.status, "prev": prev, "reason": reason, "lastOutputAt": st.last_output_at }),
    );
    core.fire("session:status", &json!({ "id": b.id, "status": st.status, "prev": prev, "reason": reason }));
    // Notify when an agent switches to "waiting", but not for the first prompt of a fresh shell.
    if st.status == "waiting" && prev == "working" && (st.had_input || b.kind != "terminal") {
        let active = core.active_session.lock().unwrap().as_deref() == Some(b.id.as_str());
        let focused = active && core.platform.is_session_focused(&b.id);
        if !focused {
            let pname = b.project().map(|p| s(&p, "name").to_string()).unwrap_or_default();
            let body = if reason == "bell" { "Waiting for input (bell)" } else { "Agent is waiting / finished" };
            core.notify(&format!("{pname} / {}", st.name), body, Some(("focus-session".into(), json!({ "id": b.id }))));
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Terminal session

struct TermState {
    cols: u16,
    rows: u16,
    term: Terminal,
    /// Tail of the output (at most RAW_LIMIT bytes); `raw_offset` counts every byte ever received.
    raw: String,
    raw_offset: usize,
    pty: Option<Arc<Pty>>,
    /// Bumped on every spawn: callbacks of an older process are ignored.
    gen: u64,
    user_closed: bool,
    reconnect_attempts: u32,
    /// Bumped to cancel a pending auto-reconnect.
    reconnect_token: u64,
    bell_at: i64,
    resized_at: i64,
    tmux_name: Option<String>,
    closed: bool,
}

pub struct TerminalSession {
    base: Base,
    me: Weak<TerminalSession>,
    /// Local shell on this computer instead of the project's connection: {id, dir}.
    shell: Option<Value>,
    /// Another dev host than the project's connection (host directory id).
    host_id: String,
    /// Per-session tmux override.
    tmux: Option<bool>,
    /// Explicit tmux session name override (e.g. attaching to an existing tmux session).
    custom_tmux_name: String,
    t: Mutex<TermState>,
}

impl TerminalSession {
    pub fn new(core: &Arc<Core>, project_id: &str, opts: &Value) -> Arc<TerminalSession> {
        let shell = opts
            .get("shell")
            .filter(|v| v.get("id").is_some_and(Value::is_string))
            .map(|v| json!({ "id": s(v, "id"), "dir": s(v, "dir") }));
        let host_id = if shell.is_none() { s(opts, "hostId").to_string() } else { String::new() };
        let custom_tmux_name = if shell.is_none() { s(opts, "tmuxName").to_string() } else { String::new() };
        let cols = util::js_number(get(opts, "cols")).filter(|n| *n > 0.0).unwrap_or(120.0) as u16;
        let rows = util::js_number(get(opts, "rows")).filter(|n| *n > 0.0).unwrap_or(30.0) as u16;
        Arc::new_cyclic(|me| TerminalSession {
            base: Base::new(core, project_id, opts),
            me: me.clone(),
            shell,
            host_id,
            tmux: get(opts, "tmux").as_bool(),
            custom_tmux_name,
            t: Mutex::new(TermState {
                cols,
                rows,
                term: Terminal::new(cols, rows),
                raw: String::new(),
                raw_offset: 0,
                pty: None,
                gen: 0,
                user_closed: false,
                reconnect_attempts: 0,
                reconnect_token: 0,
                bell_at: 0,
                resized_at: 0,
                tmux_name: None,
                closed: false,
            }),
        })
    }

    fn ts(&self) -> std::sync::MutexGuard<'_, TermState> {
        self.t.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Project and host this session connects with: the project's own, or the session's dev host.
    fn target(&self) -> Result<(Value, Option<Value>), String> {
        let core = self.base.core().ok_or("shutting down")?;
        let project = self.base.project().ok_or("Unknown project")?;
        let with_tmux = |p: Value| match self.tmux {
            Some(t) => util::spread(&p, &json!({ "tmux": t })),
            None => p,
        };
        if !self.host_id.is_empty() {
            let host = core
                .store()
                .get_host(&self.host_id)
                .cloned()
                .ok_or("The host of this session is no longer in the host directory")?;
            let hp = connect::host_session_project(&project, &host);
            return Ok((with_tmux(hp), Some(host)));
        }
        let hid = s(&project, "hostId").to_string();
        let host = if hid.is_empty() { None } else { core.store().get_host(&hid).cloned() };
        Ok((with_tmux(project), host))
    }

    fn spawn(&self) {
        let gen = {
            let mut t = self.ts();
            if t.closed {
                return;
            }
            t.gen += 1;
            t.gen
        };
        let (project, host) = match self.target() {
            Ok(v) => v,
            Err(e) => return self.fail(&e),
        };
        let (name, command) = {
            let st = self.base.state();
            (st.name.clone(), st.command.clone())
        };
        let session = json!({
            "id": self.base.id,
            "name": name,
            "command": command,
            "shell": self.shell.clone().unwrap_or(Value::Null),
            "tmuxName": self.custom_tmux_name,
        });
        let spec = match connect::build_spawn(&project, host.as_ref(), &session) {
            Ok(s) => s,
            Err(e) => return self.fail(&e),
        };
        {
            let mut st = self.base.state();
            st.exit_code = Value::Null;
            st.error = Value::Null;
            st.status = "starting".into();
        }
        if let Some(core) = self.base.core() {
            on_status(&core, &self.base, "exited", "spawn");
        }
        let (cols, rows) = {
            let mut t = self.ts();
            t.tmux_name = spec.tmux_name.clone();
            (t.cols, t.rows)
        };
        let wslenv = [std::env::var("WSLENV").unwrap_or_default(), "TERMCLAW_SID/u".into()]
            .into_iter()
            .filter(|v| !v.is_empty())
            .collect::<Vec<_>>()
            .join(":");
        let mut env = vec![
            ("TERM".to_string(), "xterm-256color".to_string()),
            ("COLORTERM".into(), "truecolor".into()),
            ("TERMCLAW_SESSION".into(), name.clone()),
            ("TERMCLAW_SID".into(), self.base.id.clone()),
            ("WSLENV".into(), wslenv),
        ];
        env.extend(spec.env.clone().unwrap_or_default());
        let opts = SpawnOptions { program: spec.file.clone(), args: spec.args.clone(), cwd: spec.cwd.clone(), env, cols, rows };

        let me = self.me.clone();
        let mut decoder = Utf8Decoder::new();
        let mut pending_post = spec.post_start.clone();
        // A stored password is typed once at ssh's password prompt within the first minute.
        let mut pw_until = if spec.password_fill { util::now_ms() + 60_000 } else { 0 };
        let mut pw_tail = String::new();
        let on_data = move |bytes: &[u8]| {
            let Some(me) = me.upgrade() else { return };
            if me.ts().gen != gen {
                return;
            }
            let data = decoder.decode(bytes);
            if data.is_empty() {
                return;
            }
            me.on_data(&data, false);
            if pw_until > 0 {
                pw_tail.push_str(&data);
                if pw_tail.len() > 400 {
                    let mut cut = pw_tail.len() - 400;
                    while !pw_tail.is_char_boundary(cut) {
                        cut += 1;
                    }
                    pw_tail.drain(..cut);
                }
                if util::now_ms() > pw_until {
                    pw_until = 0;
                } else if is_password_prompt(&pw_tail) {
                    pw_until = 0;
                    let pw = connect::ssh_password(&project, host.as_ref());
                    if !pw.is_empty() {
                        me.write(&format!("{pw}\r"), true);
                    }
                }
            }
            if !pending_post.is_empty() {
                let cmd = std::mem::take(&mut pending_post);
                let w = Arc::downgrade(&me);
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(400));
                    if let Some(me) = w.upgrade() {
                        if me.ts().gen == gen {
                            me.write(&format!("{cmd}\r"), true);
                        }
                    }
                });
            }
        };
        let me2 = self.me.clone();
        let on_exit = move |code: Option<u32>| {
            let Some(me) = me2.upgrade() else { return };
            // An old process that ends after a reconnect must not touch the new one.
            if me.ts().gen != gen {
                return;
            }
            me.on_exit(code.map(i64::from));
        };
        match Pty::spawn(opts, on_data, on_exit) {
            Ok(p) => {
                let mut t = self.ts();
                if t.gen == gen {
                    t.pty = Some(Arc::new(p));
                } else {
                    p.kill();
                }
            }
            Err(e) => return self.fail(&format!("Could not start {}: {e}", spec.file)),
        }
        if let Some(core) = self.base.core() {
            core.fire("session:spawned", &json!({ "id": self.base.id }));
        }
    }

    fn fail(&self, message: &str) {
        {
            let mut st = self.base.state();
            st.error = json!(message);
            st.exit_code = json!(-1);
        }
        self.on_data(&format!("\r\n\x1b[31m[termclaw] {message}\x1b[0m\r\n"), true);
        self.base.set_status("error", message);
        if let Some(core) = self.base.core() {
            emit_exit(&core, &self.base.id);
        }
    }

    fn on_data(&self, data: &str, internal: bool) {
        let now = util::now_ms();
        // On Windows, ConPTY (CreatePseudoConsole with PSEUDOCONSOLE_INHERIT_CURSOR) and PSReadLine
        // send DSR (`\x1b[6n`) before rendering; background/unmounted tabs don't have an active
        // xterm.js to answer it, which stalls OpenConsole and leaves restored tabs blank.
        // Answer it directly from the backend vt100 mirror and strip it so xterm.js doesn't double-reply.
        let mut dsr_replies: Vec<String> = vec![];
        let mut cleaned: Option<String> = None;
        let decision = {
            let mut t = self.ts();
            if t.closed {
                return;
            }
            if cfg!(windows) && !internal && data.contains("\x1b[6n") {
                let mut rest = data;
                let mut out = String::with_capacity(data.len());
                while let Some(pos) = rest.find("\x1b[6n") {
                    let before = &rest[..pos];
                    if !before.is_empty() {
                        t.term.write(before);
                        out.push_str(before);
                    }
                    let (r, c) = t.term.cursor_position();
                    dsr_replies.push(format!("\x1b[{};{}R", r + 1, c + 1));
                    rest = &rest[pos + 4..];
                }
                if !rest.is_empty() {
                    t.term.write(rest);
                    out.push_str(rest);
                }
                cleaned = Some(out);
            } else {
                t.term.write(data);
            }
            let data = cleaned.as_deref().unwrap_or(data);
            t.raw.push_str(data);
            t.raw_offset += data.len();
            if t.raw.len() > RAW_LIMIT {
                let mut cut = t.raw.len() - RAW_LIMIT;
                while !t.raw.is_char_boundary(cut) {
                    cut += 1;
                }
                t.raw.drain(..cut);
            }
            if internal {
                None
            } else if contains_bell(data) {
                t.bell_at = now;
                Some(("waiting", "bell"))
            } else {
                let status = self.base.status();
                if status == "working"
                    || (status == "waiting" && t.bell_at > 0 && now - t.bell_at < BELL_GRACE_MS)
                    || (t.resized_at > 0 && now - t.resized_at < RESIZE_GRACE_MS)
                {
                    // Output that follows a bell (prompt redraw) or a resize is not new work.
                    Some(("", ""))
                } else {
                    Some(("working", "output"))
                }
            }
        };
        for reply in dsr_replies {
            self.write(&reply, true);
        }
        let forward = cleaned.as_deref().unwrap_or(data);
        if !forward.is_empty() {
            if let Some(core) = self.base.core() {
                core.events.data(&self.base.id, forward.to_string());
            }
        }
        if let Some((status, reason)) = decision {
            self.base.state().last_output_at = now;
            if !status.is_empty() {
                self.base.set_status(status, reason);
            }
        }
    }

    fn on_exit(&self, code: Option<i64>) {
        let attempts = {
            let mut t = self.ts();
            t.pty = None;
            let mut st = self.base.state();
            st.exit_code = code.map_or(Value::Null, Value::from);
            if t.user_closed || st.disconnected {
                return;
            }
            t.reconnect_attempts
        };
        let msg = if code == Some(0) {
            "Session ended".to_string()
        } else {
            format!("Connection closed (exit code {})", code.map_or("null".into(), |c| c.to_string()))
        };
        self.on_data(&format!("\r\n\x1b[33m[termclaw] {msg}\x1b[0m\r\n"), true);
        if code != Some(0) {
            self.base.state().error = json!(msg);
        }
        self.base.set_status(if code == Some(0) { "exited" } else { "error" }, &msg);
        let Some(core) = self.base.core() else { return };
        emit_exit(&core, &self.base.id);
        let auto = self.base.project().is_some_and(|p| truthy(get(&p, "autoReconnect")));
        if auto && code != Some(0) && attempts < 20 {
            let delay = 30_000u64.min(2000 * 2u64.pow(attempts));
            let token = {
                let mut t = self.ts();
                t.reconnect_attempts += 1;
                t.reconnect_token += 1;
                t.reconnect_token
            };
            self.on_data(&format!("\x1b[33m[termclaw] Reconnecting in {} s...\x1b[0m\r\n", (delay as f64 / 1000.0).round()), true);
            let w = self.me.clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(delay));
                if let Some(me) = w.upgrade() {
                    let go = {
                        let t = me.ts();
                        t.reconnect_token == token && t.pty.is_none() && !t.user_closed && !t.closed
                    };
                    if go {
                        me.spawn();
                    }
                }
            });
        }
    }

    fn take_pty(&self) -> Option<Arc<Pty>> {
        let mut t = self.ts();
        t.reconnect_token += 1;
        t.pty.take()
    }

    fn pty(&self) -> Option<Arc<Pty>> {
        self.ts().pty.clone()
    }

    fn lines(&self, n: usize) -> Vec<String> {
        self.ts().term.lines(n)
    }

    /// Output since a marker (byte offset) as plain text; returns the next marker.
    fn read_since(&self, marker: i64) -> Value {
        let t = self.ts();
        let base = t.raw_offset - t.raw.len();
        let marker = marker.max(0) as usize;
        let mut start = marker.max(base) - base;
        while start < t.raw.len() && !t.raw.is_char_boundary(start) {
            start += 1;
        }
        let chunk = &t.raw[start.min(t.raw.len())..];
        json!({ "text": strip_ansi(chunk), "marker": t.raw_offset, "truncated": marker < base })
    }

    pub fn tmux_name(&self) -> Option<String> {
        self.ts().tmux_name.clone()
    }
}

impl Session for TerminalSession {
    fn base(&self) -> &Base {
        &self.base
    }
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn start(&self) {
        if self.base.state().disconnected {
            self.base.state().status = "disconnected".into();
            self.on_data(DISCONNECTED_MSG, true);
        } else {
            self.spawn();
        }
    }

    fn persist_extra(&self) -> Value {
        let mut m = serde_json::Map::new();
        if let Some(sh) = &self.shell {
            m.insert("shell".into(), sh.clone());
        } else if !self.host_id.is_empty() {
            m.insert("hostId".into(), json!(self.host_id));
        }
        if let Some(t) = self.tmux {
            m.insert("tmux".into(), json!(t));
        }
        if !self.custom_tmux_name.is_empty() {
            m.insert("tmuxName".into(), json!(self.custom_tmux_name));
        }
        Value::Object(m)
    }

    fn info(&self) -> Value {
        let mut i = self.base.info();
        if let Some(t) = self.tmux {
            i["tmux"] = json!(t);
        }
        if let Some(tn) = self.tmux_name() {
            i["tmuxName"] = json!(tn);
        }
        if let Some(sh) = &self.shell {
            i["shell"] = util::spread(sh, &json!({ "label": connect::local_shell_label(s(sh, "id")) }));
            return i;
        }
        if self.host_id.is_empty() {
            return i;
        }
        let hname = self
            .base
            .core()
            .and_then(|c| c.store().get_host(&self.host_id).map(|h| s(h, "name").to_string()))
            .unwrap_or_else(|| "(deleted host)".into());
        i["hostId"] = json!(self.host_id);
        i["type"] = json!("ssh");
        i["host"] = json!({ "id": self.host_id, "name": hname });
        i
    }

    fn write(&self, data: &str, internal: bool) {
        if !internal {
            self.base.state().had_input = true;
        }
        if let Some(p) = self.pty() {
            let _ = p.write(data.as_bytes());
        }
    }

    /// Text and Enter are sent separately so TUIs treat it as typed input.
    fn send(self: Arc<Self>, text: String, enter: bool) -> BoxFuture<'static, ApiResult> {
        Box::pin(async move {
            self.base.state().had_input = true;
            let p = self.pty().ok_or_else(|| format!("Session {} is not running", self.base.name()))?;
            p.write(text.as_bytes())?;
            if enter {
                tokio::time::sleep(Duration::from_millis(120)).await;
                if let Some(p) = self.pty() {
                    let _ = p.write(b"\r");
                }
            }
            // Sending input means the agent should start working again.
            self.base.state().last_output_at = util::now_ms();
            self.base.set_status("working", "input");
            api::ok()
        })
    }

    fn resize(&self, cols: i64, rows: i64) {
        let cols = cols.clamp(10, u16::MAX as i64) as u16;
        let rows = rows.clamp(3, u16::MAX as i64) as u16;
        let p = {
            let mut t = self.ts();
            if t.cols == cols && t.rows == rows {
                return;
            }
            t.cols = cols;
            t.rows = rows;
            t.resized_at = util::now_ms();
            t.term.resize(cols, rows);
            t.pty.clone()
        };
        if let Some(p) = p {
            let _ = p.resize(cols, rows);
        }
    }

    fn serialize(&self) -> String {
        self.ts().term.serialize()
    }

    fn read_output(&self, lines: usize, since: Option<i64>) -> Value {
        if let Some(m) = since {
            return self.read_since(m);
        }
        let text = self.lines(lines).join("\n");
        json!({ "text": text, "marker": self.ts().raw_offset })
    }

    fn close(&self, kill_tmux: bool) {
        self.ts().user_closed = true;
        if let Some(p) = self.take_pty() {
            p.kill();
        }
        if let (true, Some(name)) = (kill_tmux, self.tmux_name()) {
            if let Ok((project, host)) = self.target() {
                if let Ok(Some(k)) = connect::build_tmux_kill(&project, host.as_ref(), &name) {
                    let mut cmd = k.command();
                    cmd.stdin(std::process::Stdio::null()).stdout(std::process::Stdio::null()).stderr(std::process::Stdio::null());
                    if let Ok(mut child) = cmd.spawn() {
                        std::thread::spawn(move || {
                            let _ = child.wait();
                        });
                    }
                }
            }
        }
        self.ts().closed = true;
    }

    fn reconnect(&self) {
        if let Some(p) = self.take_pty() {
            p.kill();
        }
        self.base.state().disconnected = false;
        self.ts().reconnect_attempts = 0;
        self.spawn();
    }

    fn disconnect(&self) {
        if self.base.state().disconnected {
            return;
        }
        let p = self.take_pty();
        self.base.state().disconnected = true;
        if let Some(p) = p {
            p.kill();
        }
        self.on_data(DISCONNECTED_MSG, true);
        self.base.set_disconnected();
    }

    fn is_running(&self) -> bool {
        self.pty().is_some()
    }

    fn cwd(&self) -> Option<String> {
        self.ts().term.events().cwd.clone()
    }
}

// ---------------------------------------------------------------------------------------------
// Manager

#[derive(Default)]
pub struct Sessions {
    list: Mutex<Vec<SessionRef>>,
    factories: RwLock<HashMap<String, Factory>>,
    shutting_down: AtomicBool,
    started: AtomicBool,
    ticks: AtomicU64,
}

/// The session manager of this core.
pub fn manager(core: &Core) -> Arc<Sessions> {
    core.ext(Sessions::default)
}

/// Registers the factory for kind "agent" or "acp".
pub fn register_factory(core: &Core, kind: &str, f: Factory) {
    manager(core).factories.write().unwrap().insert(kind.into(), f);
}

impl Sessions {
    pub fn get(&self, id: &str) -> Option<SessionRef> {
        self.list.lock().unwrap().iter().find(|s| s.base().id == id).cloned()
    }

    /// All sessions (of one project), in tab order.
    pub fn list(&self, project_id: Option<&str>) -> Vec<SessionRef> {
        self.list
            .lock()
            .unwrap()
            .iter()
            .filter(|s| project_id.is_none_or(|p| s.base().project_id == p))
            .cloned()
            .collect()
    }

    /// By id, "project/name" or name (optionally within `project_ref`).
    pub fn find(&self, core: &Core, r: &str, project_ref: Option<&str>) -> Option<SessionRef> {
        if r.is_empty() {
            return None;
        }
        if let Some(s) = self.get(r) {
            return Some(s);
        }
        let pid = |name: &str| core.store().find_project(name).map(|p| s(p, "id").to_string());
        if let Some((pn, sn)) = r.split_once('/') {
            let sn = sn.split('/').next().unwrap_or("");
            if let Some(p) = pid(pn) {
                if let Some(hit) = self.list(Some(&p)).into_iter().find(|x| x.base().name() == sn) {
                    return Some(hit);
                }
            }
        }
        let list = match project_ref.filter(|p| !p.is_empty()) {
            Some(pr) => match pid(pr) {
                Some(p) => self.list(Some(&p)),
                None => vec![],
            },
            None => self.list(None),
        };
        list.into_iter().find(|x| x.base().name() == r)
    }

    pub fn unique_name(&self, project_id: &str, base: &str, numbered: bool) -> String {
        let names: HashSet<String> = self.list(Some(project_id)).iter().map(|s| s.base().name()).collect();
        if !numbered && !names.contains(base) {
            return base.into();
        }
        (if numbered { 1 } else { 2 }..).map(|i| format!("{base}-{i}")).find(|n| !names.contains(n)).unwrap()
    }

    /// `sessions.open(projectId, opts)`.
    pub fn open(&self, core: &Arc<Core>, project_id: &str, opts: &Value) -> Result<SessionRef, String> {
        let project = core.store().get_session_project(project_id).ok_or_else(|| format!("Unknown project {project_id}"))?;
        let has_shell = truthy(get(opts, "shell"));
        let host_id = s(opts, "hostId").to_string();
        if project_id == HOSTS_PROJECT_ID && host_id.is_empty() && !has_shell {
            return Err("A host session needs a host".into());
        }
        // A local shell does not use the project's default session (command, kind); neither does a
        // session on another dev host (a terminal named after the host).
        let on_host = if !has_shell && !host_id.is_empty() {
            Some(core.store().get_host(&host_id).cloned().ok_or_else(|| format!("Unknown host {host_id}"))?)
        } else {
            None
        };
        let tpl = if has_shell {
            let shell_id = s(get(opts, "shell"), "id");
            let t = util::spread(&json!({ "name": connect::local_shell_name(shell_id) }), opts);
            util::spread(&t, &json!({ "kind": "terminal" }))
        } else if let Some(h) = &on_host {
            let t = util::spread(&json!({ "command": "" }), opts);
            let name = Some(s(opts, "name")).filter(|n| !n.is_empty()).map(str::to_string).unwrap_or_else(|| connect::host_session_name(h));
            util::spread(&t, &json!({ "name": name, "kind": "terminal" }))
        } else {
            util::spread(get(&project, "defaultSession"), opts)
        };
        let kind = s(&tpl, "kind").to_string();
        if connect::windows_target(&project) && !has_shell && on_host.is_none() && !kind.is_empty() && kind != "terminal" {
            return Err("Agent sessions need a Linux or macOS shell; on Windows machines run the agent in a terminal.".into());
        }
        let base_name = Some(s(&tpl, "name")).filter(|n| !n.is_empty()).unwrap_or("shell").to_string();
        let name = if truthy(get(opts, "exactName")) {
            s(opts, "name").to_string()
        } else {
            self.unique_name(project_id, &base_name, base_name == "shell")
        };
        let o = util::spread(&tpl, &json!({ "name": name }));
        let sess: SessionRef = if kind == "agent" || kind == "acp" {
            let f = self.factories.read().unwrap().get(&kind).cloned().ok_or_else(|| format!("{kind} sessions are not available"))?;
            f(core, &project, &o)?
        } else {
            TerminalSession::new(core, project_id, &o)
        };
        self.list.lock().unwrap().push(sess.clone());
        core.send("session:opened", sess.info());
        core.fire("session:opened", &json!({ "id": sess.base().id, "projectId": project_id }));
        sess.start();
        self.persist_open(core, project_id);
        Ok(sess)
    }

    /// Moves a session before another session of the same project (or to the end of the project).
    pub fn move_session_to(&self, core: &Arc<Core>, id: &str, before_id: &str) -> Result<(), String> {
        let Some(sess) = self.get(id) else { return Ok(()) };
        if id == before_id {
            return Ok(());
        }
        let pid = sess.base().project_id.clone();
        {
            let mut list = self.list.lock().unwrap();
            let before = list.iter().find(|x| x.base().id == before_id && !before_id.is_empty()).cloned();
            if before.as_ref().is_some_and(|b| b.base().project_id != pid) {
                return Err("Sessions can only be moved within their project".into());
            }
            list.retain(|x| x.base().id != id);
            let idx = before
                .and_then(|b| list.iter().position(|x| Arc::ptr_eq(x, &b)))
                .unwrap_or_else(|| list.iter().rposition(|x| x.base().project_id == pid).map_or(list.len(), |i| i + 1));
            list.insert(idx, sess);
        }
        self.persist_open(core, &pid);
        let ids: Vec<String> = self.list(Some(&pid)).iter().map(|x| x.base().id.clone()).collect();
        core.send("sessions:reordered", json!({ "projectId": pid, "ids": ids }));
        Ok(())
    }

    pub fn move_session(&self, core: &Arc<Core>, id: &str, delta: i64) -> Result<(), String> {
        let Some(sess) = self.get(id) else { return Ok(()) };
        let ids: Vec<String> = self.list(Some(&sess.base().project_id)).iter().map(|x| x.base().id.clone()).collect();
        let Some(i) = ids.iter().position(|x| x == id) else { return Ok(()) };
        let j = i as i64 + delta;
        if j < 0 || j >= ids.len() as i64 {
            return Ok(());
        }
        let j = j as usize;
        if delta < 0 {
            self.move_session_to(core, id, &ids[j])
        } else {
            self.move_session_to(core, id, ids.get(j + 1).map_or("", String::as_str))
        }
    }

    pub fn rename(&self, core: &Arc<Core>, id: &str, name: &str) {
        let Some(sess) = self.get(id) else { return };
        if name.is_empty() {
            return;
        }
        let pid = sess.base().project_id.clone();
        let before = sess.base().name();
        let unique = self.unique_name(&pid, name, false);
        sess.base().state().name = unique.clone();
        emit_updated(core, id);
        self.persist_open(core, &pid);
        if unique != before {
            core.fire("session:renamed", &json!({ "id": id, "projectId": pid, "before": before, "after": unique }));
        }
    }

    pub fn set_flags(&self, core: &Arc<Core>, id: &str, flags: &Value) {
        let Some(sess) = self.get(id) else { return };
        if let Some(v) = flags.get("shared") {
            sess.base().state().shared = truthy(v);
        }
        emit_updated(core, id);
        self.persist_open(core, &sess.base().project_id);
    }

    pub fn reconnect(&self, core: &Arc<Core>, id: &str) {
        if let Some(sess) = self.get(id) {
            sess.reconnect();
            self.persist_open(core, &sess.base().project_id);
        }
    }

    pub fn disconnect(&self, core: &Arc<Core>, id: &str) {
        if let Some(sess) = self.get(id) {
            sess.disconnect();
            self.persist_open(core, &sess.base().project_id);
        }
    }

    pub fn disconnect_project(&self, core: &Arc<Core>, project_id: &str) {
        for sess in self.list(Some(project_id)) {
            sess.disconnect();
        }
        self.persist_open(core, project_id);
    }

    /// Reconnects the sessions that are not running (disconnected, failed or ended).
    pub fn reconnect_project(&self, core: &Arc<Core>, project_id: &str) {
        for sess in self.list(Some(project_id)) {
            if matches!(sess.base().status().as_str(), "disconnected" | "error" | "exited") {
                sess.reconnect();
            }
        }
        self.persist_open(core, project_id);
    }

    pub fn close(&self, core: &Arc<Core>, id: &str, kill_tmux: bool) {
        let Some(sess) = self.get(id) else { return };
        sess.close(kill_tmux);
        self.list.lock().unwrap().retain(|x| x.base().id != id);
        let pid = sess.base().project_id.clone();
        core.send("session:closed", json!({ "id": id, "projectId": pid }));
        core.fire("session:closed", &json!({ "id": id, "projectId": pid }));
        self.persist_open(core, &pid);
    }

    /// Remembers open sessions per project so they come back (tmux re-attach) after a restart.
    pub fn persist_open(&self, core: &Arc<Core>, project_id: &str) {
        if self.shutting_down.load(Ordering::SeqCst) {
            return;
        }
        let list: Vec<Value> = self
            .list(Some(project_id))
            .iter()
            .map(|x| {
                let st = x.base().state().clone();
                let mut o = json!({ "name": st.name, "command": st.command, "kind": x.base().kind, "shared": st.shared });
                if st.disconnected {
                    o["disconnected"] = json!(true);
                }
                util::spread(&o, &x.persist_extra())
            })
            .collect();
        let mut store = core.store();
        if project_id == HOSTS_PROJECT_ID {
            store.data["hostSessions"] = Value::Array(list);
            store.save();
            return;
        }
        let Some(p) = store.get_project_mut(project_id) else { return };
        p["openSessions"] = Value::Array(list);
        store.save();
    }

    pub fn restore_all(&self, core: &Arc<Core>) {
        let (projects, host_sessions) = {
            let st = core.store();
            let projects: Vec<(String, Vec<Value>)> = st
                .projects()
                .iter()
                .map(|p| (s(p, "id").to_string(), get(p, "openSessions").as_array().cloned().unwrap_or_default()))
                .collect();
            (projects, get(&st.data, "hostSessions").as_array().cloned().unwrap_or_default())
        };
        let exact = json!({ "exactName": true });
        for (pid, list) in projects {
            for o in list {
                if let Err(e) = self.open(core, &pid, &util::spread(&o, &exact)) {
                    eprintln!("restore failed: {e}");
                }
            }
        }
        for o in host_sessions {
            if let Err(e) = self.open(core, HOSTS_PROJECT_ID, &util::spread(&o, &exact)) {
                eprintln!("restore host session failed: {e}");
            }
        }
    }

    /// Terminal sessions that were quiet longer than their threshold become "waiting".
    pub fn tick(&self) {
        self.ticks.fetch_add(1, Ordering::Relaxed);
        let now = util::now_ms();
        for sess in self.list(None) {
            let b = sess.base();
            if b.kind != "terminal" {
                continue;
            }
            let (status, last) = {
                let st = b.state();
                (st.status.clone(), st.last_output_at)
            };
            if (status == "working" || status == "starting") && now - last > b.threshold_ms() {
                b.set_status("waiting", "quiet");
            }
        }
    }

    fn start_ticker(self: &Arc<Self>) {
        if self.started.swap(true, Ordering::SeqCst) {
            return;
        }
        let w = Arc::downgrade(self);
        let _ = std::thread::Builder::new().name("sessions-tick".into()).spawn(move || loop {
            std::thread::sleep(Duration::from_millis(500));
            let Some(m) = w.upgrade() else { return };
            if m.shutting_down.load(Ordering::SeqCst) {
                return;
            }
            m.tick();
        });
    }

    pub fn shutdown(&self) {
        self.shutting_down.store(true, Ordering::SeqCst);
        let all: Vec<SessionRef> = self.list.lock().unwrap().drain(..).collect();
        for sess in all {
            sess.close(false);
        }
    }
}

// ---------------------------------------------------------------------------------------------
// API

fn sess_or(core: &Core, id: &str, err: &str) -> Result<SessionRef, String> {
    manager(core).get(id).ok_or_else(|| err.to_string())
}

/// Machine identity key for matching open TermClaw sessions against listed tmux sessions.
fn target_key(project: &Value, host: Option<&Value>) -> String {
    let ptype = s(project, "type");
    if ptype == "ssh" || (ptype.is_empty() && host.is_some()) {
        let t = connect::resolve_target(project, host);
        return format!("ssh:{}:{}", t.hostname.to_lowercase(), util::js_string(&t.port));
    }
    if ptype == "wsl" {
        return format!("wsl:{}", s(project, "wslDistro").to_lowercase());
    }
    "local".into()
}

/// Resolves a tmux API target ref (`{ projectId?, hostId? }` or plain `projectId` string)
/// into `(project, host, display_label, project_for_prefix)`.
fn resolve_tmux_ref(core: &Core, arg: &Value) -> Result<(Value, Option<Value>, String, Option<Value>), String> {
    let (project_id, host_id) = match arg {
        Value::String(pid) => (pid.clone(), String::new()),
        Value::Object(_) => (s(arg, "projectId").to_string(), s(arg, "hostId").to_string()),
        _ => (String::new(), String::new()),
    };
    let st = core.store();
    if !host_id.is_empty() {
        let host = st.get_host(&host_id).cloned().ok_or_else(|| format!("Unknown host {host_id}"))?;
        let label = s(&host, "name").to_string();
        let proj = json!({ "type": "ssh", "hostId": host_id, "keepAlive": false });
        return Ok((proj, Some(host), label, None));
    }
    let project = st.get_session_project(&project_id).ok_or_else(|| format!("Unknown project {project_id}"))?;
    let hid = s(&project, "hostId").to_string();
    let host = if hid.is_empty() { None } else { st.get_host(&hid).cloned() };
    let label = if let Some(h) = &host {
        format!("{} ({})", s(&project, "name"), s(h, "name"))
    } else if s(&project, "type") == "ssh" {
        format!("{} ({})", s(&project, "name"), s(&project, "host"))
    } else if s(&project, "type") == "wsl" {
        let d = s(&project, "wslDistro");
        if d.is_empty() { format!("{} (WSL)", s(&project, "name")) } else { format!("{} (WSL: {d})", s(&project, "name")) }
    } else {
        format!("{} (local)", s(&project, "name"))
    };
    let prefix_proj = if project_id == HOSTS_PROJECT_ID { None } else { Some(project.clone()) };
    Ok((project, host, label, prefix_proj))
}

/// Runs an agent capability; `missing` is the result when the session lacks it.
async fn agent_op(core: Arc<Core>, a: Args, method: &'static str, missing: Result<Value, String>) -> ApiResult {
    let Some(sess) = manager(&core).get(&a.str(0)) else { return missing };
    let rest = Args(a.0.into_iter().skip(1).collect());
    match sess.agent_call(method, rest) {
        Some(f) => f.await,
        None => missing,
    }
}

pub fn register(core: &Arc<Core>, r: &mut Registry) {
    let m = manager(core);
    m.start_ticker();
    core.state_part("sessions", |c| Value::Array(manager(c).list(None).iter().map(|s| s.info()).collect()));
    core.on("shutdown", |c, _| manager(c).shutdown());

    r.blocking("openSession", |c, a| Ok(manager(c).open(c, &a.str(0), &a.obj(1))?.info()));
    r.blocking("localShells", |_, _| Ok(connect::detect_local_shells()));
    r.blocking("startAll", |c, a| {
        let pid = a.str(0);
        let mgr = manager(c);
        let (list, named) = {
            let st = c.store();
            let p = st.get_project(&pid).ok_or_else(|| format!("Unknown project {pid}"))?;
            let terms = get(p, "terminals").as_array().cloned().unwrap_or_default();
            let list = if terms.is_empty() { vec![get(p, "defaultSession").clone()] } else { terms };
            // A row on another dev host without a name is named after the host.
            let named: Vec<Value> = list
                .iter()
                .map(|t| match (s(t, "name").is_empty(), st.get_host(s(t, "hostId"))) {
                    (true, Some(h)) if !s(t, "hostId").is_empty() => util::spread(t, &json!({ "name": connect::host_session_name(h) })),
                    _ => t.clone(),
                })
                .collect();
            (list, named)
        };
        let _ = list;
        let existing: HashSet<String> = mgr.list(Some(&pid)).iter().map(|s| s.base().name()).collect();
        let mut out = vec![];
        for t in named.into_iter().filter(|t| !existing.contains(s(t, "name"))) {
            out.push(mgr.open(c, &pid, &util::spread(&t, &json!({ "exactName": false })))?.info());
        }
        Ok(Value::Array(out))
    });
    r.sync("closeSession", |c, a| {
        let (c2, id, kill) = (c.clone(), a.str(0), a.bool(1));
        // killing a pty and running `tmux kill-session` must not block the caller
        std::thread::spawn(move || manager(&c2).close(&c2, &id, kill));
        api::ok()
    });
    r.sync("renameSession", |c, a| {
        manager(c).rename(c, &a.str(0), &a.str(1));
        api::ok()
    });
    r.sync("setSessionFlags", |c, a| {
        manager(c).set_flags(c, &a.str(0), &a.obj(1));
        api::ok()
    });
    r.sync("write", |c, a| {
        if let Some(sess) = manager(c).get(&a.str(0)) {
            sess.write(&a.str(1), false);
        }
        api::ok()
    });
    r.sync("resize", |c, a| {
        if let Some(sess) = manager(c).get(&a.str(0)) {
            sess.resize(a.i64(1), a.i64(2));
        }
        api::ok()
    });
    r.blocking("reconnect", |c, a| {
        manager(c).reconnect(c, &a.str(0));
        api::ok()
    });
    r.blocking("disconnect", |c, a| {
        manager(c).disconnect(c, &a.str(0));
        api::ok()
    });
    // All sessions of a project; the Docker / Monitor / Git connections are closed as well.
    r.blocking("disconnectProject", |c, a| {
        let id = a.str(0);
        manager(c).disconnect_project(c, &id);
        for h in ["docker:reset", "monitor:reset", "git:reset"] {
            c.fire(h, &json!(id));
        }
        api::ok()
    });
    r.blocking("reconnectProject", |c, a| {
        manager(c).reconnect_project(c, &a.str(0));
        api::ok()
    });
    r.sync("serialize", |c, a| Ok(json!(manager(c).get(&a.str(0)).map(|s| s.serialize()).unwrap_or_default())));
    r.r#async("runCommand", |c, a| async move {
        match manager(&c).get(&a.str(0)) {
            Some(sess) => sess.send(a.str(1), true).await.map(|_| Value::Null),
            None => api::ok(),
        }
    });
    r.sync("moveSessionTo", |c, a| {
        manager(c).move_session_to(c, &a.str(0), &a.str(1))?;
        api::ok()
    });
    r.sync("moveSession", |c, a| {
        manager(c).move_session(c, &a.str(0), a.i64(1))?;
        api::ok()
    });
    r.r#async("tmuxList", |c, a| async move {
        let (project, host, label, prefix_proj) = resolve_tmux_ref(&c, a.get(0))?;
        let Some(spec) = connect::build_tmux_list(&project, host.as_ref())? else {
            return Ok(json!({ "supported": false, "available": false, "target": label, "sessions": [] }));
        };
        let out = crate::proc::run(&spec, None, 15_000).await;
        if !out.ok() {
            return Err(format!("Could not list tmux sessions: {}", out.message()));
        }
        let (available, mut list) = connect::parse_tmux_list(&out.out, prefix_proj.as_ref());
        let want_key = target_key(&project, host.as_ref());
        let mut open_by_tmux: HashMap<String, (String, String, String, String)> = HashMap::new();
        for sess in manager(&c).list(None) {
            let Some(ts) = sess.as_any().downcast_ref::<TerminalSession>() else { continue };
            let Some(tn) = ts.tmux_name() else { continue };
            if let Ok((sp, sh)) = ts.target() {
                if target_key(&sp, sh.as_ref()) == want_key {
                    let info = ts.info();
                    open_by_tmux.insert(
                        tn,
                        (
                            ts.base.id.clone(),
                            s(&info, "name").to_string(),
                            s(&info, "project").to_string(),
                            s(&info, "status").to_string(),
                        ),
                    );
                }
            }
        }
        for item in &mut list {
            let name = s(item, "name").to_string();
            if let Some((sid, sname, proj, status)) = open_by_tmux.get(&name) {
                item["openSessionId"] = json!(sid);
                item["openSessionName"] = json!(sname);
                item["openSessionProject"] = json!(proj);
                item["openSessionStatus"] = json!(status);
            }
        }
        list.sort_by(|a, b| {
            let rank = |v: &Value| -> u8 {
                let belongs = truthy(get(v, "belongsToProject"));
                let open = !get(v, "openSessionId").is_null();
                let oc = truthy(get(v, "opencode"));
                if belongs && !open {
                    0
                } else if belongs {
                    1
                } else if !oc {
                    2
                } else {
                    3
                }
            };
            rank(a).cmp(&rank(b)).then_with(|| s(a, "name").cmp(s(b, "name")))
        });
        Ok(json!({ "supported": true, "available": available, "target": label, "sessions": list }))
    });
    r.r#async("tmuxKill", |c, a| async move {
        let name = a.str(1);
        if name.trim().is_empty() {
            return Err("tmux session name is missing".into());
        }
        let (project, host, label, _) = resolve_tmux_ref(&c, a.get(0))?;
        let Some(spec) = connect::build_tmux_kill(&project, host.as_ref(), &name)? else {
            return Err("tmux is not supported on this target".into());
        };
        let out = crate::proc::run(&spec, None, 15_000).await;
        if !out.ok() {
            return Err(format!("Could not kill tmux session: {}", out.message()));
        }
        c.audit.add(json!({ "source": "app", "action": "tmux.kill", "detail": format!("{label}: {name}") }));
        Ok(json!({ "ok": true }))
    });

    r.r#async("agentSend", |c, a| async move {
        let sess = sess_or(&c, &a.str(0), "no session")?;
        sess.send(a.str(1), true).await
    });
    r.r#async("agentMessages", |c, a| agent_op(c, a, "refresh", Ok(json!([]))));
    r.r#async("agentInterrupt", |c, a| agent_op(c, a, "interrupt", api::ok()));
    r.r#async("agentRefreshModel", |c, a| agent_op(c, a, "refreshModel", api::ok()));
    r.r#async("agentLog", |c, a| agent_op(c, a, "getLog", Ok(json!([]))));
    for (name, method, err) in [
        ("agentSetApproval", "setApproval", "approval policy not supported by this session"),
        ("agentSetOption", "setAgentOption", "options not supported by this session"),
        ("agentPermission", "answerPermission", "permissions not supported by this session"),
        ("agentQuestionReply", "answerQuestion", "questions not supported by this session"),
        ("agentQuestionReject", "rejectQuestion", "questions not supported by this session"),
        ("agentSlashCommands", "slashCommands", "not an agent session"),
        ("agentRunSlash", "runSlash", "not an agent session"),
        ("agentModels", "listModels", "not an agent session"),
        ("agentSetModel", "changeModel", "not an agent session"),
    ] {
        r.r#async(name, move |c, a| agent_op(c, a, method, Err(err.to_string())));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bells_and_ansi() {
        assert!(contains_bell("x\x07"));
        assert!(!contains_bell("\x1b]0;title\x07"));
        assert!(contains_bell("\x1b]0;title\x07\x07"));
        assert_eq!(strip_ansi("\x1b[31mred\x1b[0m\r\nab\rcd\n\x1b(Bx"), "red\ncd\nx");
        assert_eq!(strip_ansi("\x1bP1$r\x1b\\ok\x07"), "ok");
        assert!(is_password_prompt("\x1b[1muser@host's password: "));
        assert!(is_password_prompt("Password:"));
        assert!(!is_password_prompt("password: ok\n$ "));
    }

    #[cfg(unix)]
    #[test]
    fn local_shell_session_lifecycle() {
        std::env::set_var("TERMCLAW_SECRETS", "plain");
        std::env::set_var("TERMCLAW_NO_DESKTOP_NOTIFICATIONS", "1");
        let dir = tempfile::tempdir().unwrap();
        let core = Core::new(dir.path().into(), Arc::new(crate::platform::HeadlessPlatform::default()), Default::default(), &[]);
        let mgr = manager(&core);
        let p = core.store().save_project(&json!({ "name": "p", "type": "local", "dir": dir.path().to_string_lossy() }));
        let pid = s(&p, "id").to_string();
        let sess = mgr
            .open(&core, &pid, &json!({ "name": "t", "kind": "terminal", "shell": { "id": "/bin/sh", "dir": dir.path().to_string_lossy() } }))
            .unwrap();
        assert_eq!(sess.info()["name"], json!("t"));
        let wait = |pred: &dyn Fn() -> bool| {
            for _ in 0..100 {
                if pred() {
                    return true;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            false
        };
        assert!(wait(&|| sess.is_running()));
        sess.write("echo hello-$((40+2))\r", false);
        assert!(wait(&|| sess.read_output(50, Some(0))["text"].as_str().unwrap_or("").contains("hello-42")));
        // persisted
        let open = core.store().get_project(&pid).unwrap()["openSessions"].clone();
        assert_eq!(open[0]["name"], json!("t"));
        assert_eq!(open[0]["shell"]["id"], json!("/bin/sh"));
        // unique names
        assert_eq!(mgr.unique_name(&pid, "t", false), "t-2");
        assert_eq!(mgr.unique_name(&pid, "shell", true), "shell-1");
        assert!(mgr.find(&core, "p/t", None).is_some());
        // disconnect / reconnect
        mgr.disconnect(&core, &sess.base().id);
        assert_eq!(sess.base().status(), "disconnected");
        assert!(!sess.is_running());
        mgr.reconnect(&core, &sess.base().id);
        assert!(wait(&|| sess.is_running()));
        // exit
        sess.write("exit 3\r", false);
        assert!(wait(&|| sess.base().status() == "error"));
        assert_eq!(sess.info()["exitCode"], json!(3));
        mgr.close(&core, &sess.base().id, false);
        assert!(mgr.list(None).is_empty());
        assert_eq!(core.store().get_project(&pid).unwrap()["openSessions"], json!([]));
    }
}

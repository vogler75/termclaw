//! The MCP endpoint (port of `src/main/mcp.js`): Streamable HTTP transport (JSON-RPC over POST with
//! SSE responses, a GET SSE stream for notifications, DELETE to end a session), bearer tokens
//! (stored API tokens, OAuth, in-memory orchestrator tokens), the TermClaw tools and the
//! `session://{project}/{name}/status` resources.
//!
//! The wire format follows the MCP TypeScript SDK 1.32 (`McpServer` + `StreamableHTTPServerTransport`)
//! that the Electron app uses: same texts, JSON shapes, key order and HTTP status codes.
use crate::oauth;
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use futures::StreamExt;
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};
use termclaw_core::api::Args;
use termclaw_core::core::Core;
use termclaw_core::sessions::{self, SessionRef};
use termclaw_core::util::{get, js_number, js_string, now_ms, s, truthy};
use termclaw_core::web::{percent_decode, percent_encode};
use tokio::sync::{broadcast, mpsc, watch};

/// Sent to MCP clients on initialize; most clients put it into the model's context.
pub const SERVER_INSTRUCTIONS: &str = r#"TermClaw: control coding agents and terminals running in projects.

Session kinds (see list_sessions):
- "agent" (OpenCode server API) and "acp" (Agent Client Protocol, e.g. OpenCode or GitHub Copilot): agent sessions. Prefer these when you delegate work to an agent: send_to_session sends a prompt, the status comes from the agent itself (working until the turn is done), and read_output returns structured messages including tool calls. Slash commands like "/compact" can be sent as text.
- "terminal": a text terminal. It can run a plain shell or an agent TUI (e.g. Claude Code). send_to_session types the text and presses Enter, read_output returns the screen text. Its status is guessed: "waiting" means no output for a few seconds (or a terminal bell), so a long silent command can look idle. Use terminals for shell commands, or for agents that only run in a terminal.

Typical loop: list_sessions -> send_to_session -> wait_until_idle (or wait_for_any_idle for several sessions) -> read_output. Read the output before deciding; do not assume a result.
If a session reports waiting_for a permission, the user must answer it in the app."#;

/// Protocol versions the SDK transport accepts (`SUPPORTED_PROTOCOL_VERSIONS`).
pub const SUPPORTED_PROTOCOL_VERSIONS: [&str; 5] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05", "2024-10-07"];
pub const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";

/// Tool list as the SDK serializes it (zod schemas converted to JSON Schema).
const TOOLS_JSON: &str = include_str!("tools.json");
const WRITE_TOOLS: [&str; 5] = ["send_to_session", "open_session", "run_command", "create_directory", "create_project"];
/// The SDK's `MAXIMUM_MESSAGE_SIZE`.
const MAX_BODY: usize = 4 * 1024 * 1024;
const KEEPALIVE: Duration = Duration::from_secs(15);

fn tools() -> &'static Vec<Value> {
    static T: OnceLock<Vec<Value>> = OnceLock::new();
    T.get_or_init(|| serde_json::from_str(TOOLS_JSON).expect("tools.json"))
}

/// Tools exposed on a session-scoped endpoint (`/mcp/<slug>`): always bound to the single
/// configured session, so `session` and `project` arguments are not needed.
fn scoped_tools() -> &'static Vec<Value> {
    static T: OnceLock<Vec<Value>> = OnceLock::new();
    T.get_or_init(|| {
        const SCOPED_NAMES: [&str; 5] = ["list_sessions", "send_to_session", "read_output", "wait_until_idle", "run_command"];
        tools()
            .iter()
            .filter(|t| SCOPED_NAMES.contains(&s(t, "name")))
            .map(|t| {
                let mut t = t.clone();
                let name = s(&t, "name").to_string();
                if let Some(schema) = t.get_mut("inputSchema").and_then(Value::as_object_mut) {
                    if let Some(props) = schema.get_mut("properties").and_then(Value::as_object_mut) {
                        props.remove("session");
                        props.remove("project");
                        if name == "send_to_session" {
                            props.insert(
                                "sender".into(),
                                json!({
                                    "type": "string",
                                    "description": "Optional sender label (used when X-TermClaw-Sender header is not set)"
                                }),
                            );
                        }
                    }
                    if let Some(req) = schema.get_mut("required").and_then(Value::as_array_mut) {
                        req.retain(|v| v.as_str() != Some("session") && v.as_str() != Some("project"));
                        if req.is_empty() {
                            schema.remove("required");
                        }
                    }
                }
                t
            })
            .collect()
    })
}

/// Configured session-scoped MCP endpoint (`settings.mcp.endpoints[]`).
#[derive(Clone, Debug)]
struct EndpointCfg {
    slug: String,
    project_id: String,
    session: String,
    tag_sender: bool,
}

fn normalize_slug(raw: &str) -> String {
    raw.trim().trim_matches('/').to_string()
}

fn find_endpoint(core: &Core, slug: &str) -> Option<EndpointCfg> {
    let want = normalize_slug(slug);
    if want.is_empty() || want.contains('/') {
        return None;
    }
    let st = core.store();
    let list = get(get(st.settings(), "mcp"), "endpoints").as_array()?;
    for e in list {
        let p = normalize_slug(&js_string(get(e, "path")));
        if p == want {
            let project_id = js_string(get(e, "projectId"));
            let session = js_string(get(e, "session"));
            if project_id.is_empty() || session.is_empty() {
                return None;
            }
            let tag_sender = e.get("tagSender").and_then(Value::as_bool).unwrap_or(true);
            return Some(EndpointCfg { slug: p, project_id, session, tag_sender });
        }
    }
    None
}

fn sender_header(headers: &HeaderMap) -> Option<String> {
    for name in ["x-termclaw-sender", "x-sender"] {
        if let Some(v) = headers.get(name).and_then(|v| v.to_str().ok()) {
            let t = v.trim();
            if !t.is_empty() {
                return Some(t.to_string());
            }
        }
    }
    None
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("termclaw-mcp")
            .enable_all()
            .build()
            .expect("mcp runtime")
    })
}

fn sha256(s: &str) -> String {
    Sha256::digest(s.as_bytes()).iter().map(|b| format!("{b:02x}")).collect()
}

fn random_secret(prefix: &str) -> String {
    let mut b = [0u8; 24];
    rand::thread_rng().fill_bytes(&mut b);
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(b))
}

// ---------------------------------------------------------------------------------------------
// State

/// The scope of an orchestrator token (`createInternalToken`): memory only, limited to the
/// sessions in `keys` (`"<projectId>/<name>"` or session ids).
pub struct InternalCtx {
    pub name: String,
    keys: Mutex<HashSet<String>>,
}

impl InternalCtx {
    pub fn session_keys(&self) -> Vec<String> {
        self.keys.lock().unwrap().iter().cloned().collect()
    }
}

/// The authenticated caller (`ctx` in mcp.js).
#[derive(Clone)]
struct AuthCtx {
    token_id: String,
    token_name: String,
    read_only: bool,
    /// Set for orchestrator tokens (`ctx.internal` / `ctx.base.sessionKeys`).
    internal: Option<Arc<InternalCtx>>,
}

/// One MCP session (`clients` map value in mcp.js).
struct Client {
    ctx: AuthCtx,
    external: bool,
    /// If connected via `/mcp/<slug>`, the configured endpoint slug; `None` for `/mcp`.
    endpoint: Option<String>,
    /// Sender identity from `X-TermClaw-Sender` / `X-Sender` captured at `initialize`.
    default_sender: Option<String>,
    subs: Mutex<HashSet<String>>,
    /// The standalone GET SSE stream (server-initiated notifications).
    stream: Mutex<Option<mpsc::UnboundedSender<String>>>,
    closed: watch::Sender<bool>,
    /// Running requests by JSON id, for `notifications/cancelled`.
    cancels: Mutex<HashMap<String, watch::Sender<bool>>>,
}

impl Client {
    fn close(&self) {
        let _ = self.closed.send(true);
        self.stream.lock().unwrap().take();
        for (_, c) in self.cancels.lock().unwrap().drain() {
            let _ = c.send(true);
        }
    }
    fn notify(&self, msg: &Value) {
        if let Some(tx) = self.stream.lock().unwrap().as_ref() {
            let _ = tx.send(sse_event(&msg.to_string()));
        }
    }
}

struct Running {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// The server state kept in a Core ext.
pub struct McpServer {
    clients: Mutex<HashMap<String, Arc<Client>>>,
    internal: Mutex<HashMap<String, Arc<InternalCtx>>>,
    status: Mutex<Value>,
    running: Mutex<Option<Running>>,
    /// (session id, status) of every `session:status` hook, for the wait tools.
    status_tx: broadcast::Sender<(String, String)>,
    list_changed_gen: AtomicU64,
}

fn srv(core: &Core) -> Arc<McpServer> {
    core.ext(|| McpServer {
        clients: Mutex::new(HashMap::new()),
        internal: Mutex::new(HashMap::new()),
        status: Mutex::new(json!({"running": false, "error": null, "url": null})),
        running: Mutex::new(None),
        status_tx: broadcast::channel(256).0,
        list_changed_gen: AtomicU64::new(0),
    })
}

fn drop_clients(core: &Core, pred: impl Fn(&Client) -> bool) {
    let dropped: Vec<Arc<Client>> = {
        let srv = srv(core);
        let mut m = srv.clients.lock().unwrap();
        let ids: Vec<String> = m.iter().filter(|(_, c)| pred(c)).map(|(k, _)| k.clone()).collect();
        ids.iter().filter_map(|k| m.remove(k)).collect()
    };
    for c in dropped {
        c.close();
    }
}

// ---------------------------------------------------------------------------------------------
// Tokens

fn tokens_mut(data: &mut Value) -> &mut Vec<Value> {
    if !data["tokens"].is_array() {
        data["tokens"] = json!([]);
    }
    data["tokens"].as_array_mut().unwrap()
}

fn public_token(t: &Value) -> Value {
    let mut t = t.clone();
    if let Some(o) = t.as_object_mut() {
        o.remove("hash");
    }
    t
}

fn with_secret(t: &Value, secret: String) -> Value {
    let mut p = public_token(t);
    if let Some(o) = p.as_object_mut() {
        o.insert("secret".into(), Value::String(secret));
    }
    p
}

/// `listTokens()`: the stored tokens without their hash.
pub fn list_tokens(core: &Core) -> Value {
    let st = core.store();
    Value::Array(get(&st.data, "tokens").as_array().map(|a| a.iter().map(public_token).collect()).unwrap_or_default())
}

/// `createToken({name, readOnly})` → the public token plus `secret` (shown once).
pub fn create_token(core: &Core, name: &str, read_only: bool) -> Value {
    let secret = random_secret("termclaw_");
    let name = if name.is_empty() { "token" } else { name };
    let t = json!({
        "id": uuid::Uuid::new_v4().to_string(),
        "name": name,
        "readOnly": read_only,
        "prefix": &secret[..10],
        "hash": sha256(&secret),
        "created": now_ms(),
        "revoked": false,
        "lastUsed": null,
    });
    {
        let mut st = core.store();
        tokens_mut(&mut st.data).push(t.clone());
        st.save();
    }
    core.audit.add(json!({"source": "app", "action": "token.create", "detail": format!("{name}{}", if read_only { " (read-only)" } else { "" })}));
    with_secret(&t, secret)
}

/// `renewToken(id)`: new secret, un-revokes, drops the connected clients of the token.
pub fn renew_token(core: &Core, id: &str) -> Result<Value, String> {
    let secret = random_secret("termclaw_");
    let t = {
        let mut st = core.store();
        let Some(t) = tokens_mut(&mut st.data).iter_mut().find(|x| s(x, "id") == id) else {
            return Err("unknown token".into());
        };
        t["hash"] = json!(sha256(&secret));
        t["prefix"] = json!(&secret[..10]);
        t["revoked"] = json!(false);
        t["renewed"] = json!(now_ms());
        let t = t.clone();
        st.save();
        t
    };
    drop_clients(core, |c| c.ctx.token_id == id);
    core.audit.add(json!({"source": "app", "action": "token.renew", "detail": js_string(get(&t, "name"))}));
    Ok(with_secret(&t, secret))
}

/// `revokeToken(id)`; unknown ids are ignored.
pub fn revoke_token(core: &Core, id: &str) {
    let name = {
        let mut st = core.store();
        let Some(t) = tokens_mut(&mut st.data).iter_mut().find(|x| s(x, "id") == id) else { return };
        t["revoked"] = json!(true);
        let name = js_string(get(t, "name"));
        st.save();
        name
    };
    drop_clients(core, |c| c.ctx.token_id == id);
    core.audit.add(json!({"source": "app", "action": "token.revoke", "detail": name}));
}

/// `deleteToken(id)`: revokes, then removes the token.
pub fn delete_token(core: &Core, id: &str) {
    revoke_token(core, id);
    let mut st = core.store();
    tokens_mut(&mut st.data).retain(|x| s(x, "id") != id);
    st.save();
}

/// `createInternalToken(name, sessionKeys)`: an orchestrator token, limited to its sessions and never
/// persisted. Returns the secret and the scope (pass it to [`update_internal_scope`]).
pub fn create_internal_token(core: &Core, name: &str, session_keys: impl IntoIterator<Item = String>) -> (String, Arc<InternalCtx>) {
    let secret = random_secret("atmi_");
    let ctx = Arc::new(InternalCtx { name: name.to_string(), keys: Mutex::new(session_keys.into_iter().collect()) });
    srv(core).internal.lock().unwrap().insert(sha256(&secret), ctx.clone());
    (secret, ctx)
}

/// `dropInternalToken(secret)`: forgets the token and disconnects its clients.
pub fn drop_internal_token(core: &Core, secret: &str) {
    let ctx = srv(core).internal.lock().unwrap().remove(&sha256(secret));
    if let Some(ctx) = ctx {
        drop_clients(core, |c| c.ctx.internal.as_ref().is_some_and(|i| Arc::ptr_eq(i, &ctx)));
    }
}

/// `updateInternalScope(ctx, sessionKeys)`: replaces the sessions an orchestrator token may see.
pub fn update_internal_scope(ctx: &InternalCtx, session_keys: impl IntoIterator<Item = String>) {
    *ctx.keys.lock().unwrap() = session_keys.into_iter().collect();
}

/// `localUrl()`: the URL local clients (orchestrators) connect to.
pub fn local_url(core: &Core) -> String {
    let (port, bind) = config(core);
    let actual = srv(core).status.lock().unwrap().get("port").and_then(Value::as_u64).map(|p| p as u16);
    let port = if port == 0 { actual.unwrap_or(0) } else { port };
    let host = if bind == "0.0.0.0" || bind == "::" { "127.0.0.1".to_string() } else { bind };
    format!("http://{host}:{port}/mcp")
}

fn bearer(headers: &HeaderMap) -> Option<String> {
    let h = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()).unwrap_or("");
    let head = h.get(..6)?;
    if !head.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let tail = &h[6..];
    // /^Bearer\s+(.+)$/: at least one whitespace, then at least one character.
    if tail.chars().count() < 2 || !tail.starts_with(char::is_whitespace) {
        return None;
    }
    Some(tail.trim().to_string())
}

async fn authenticate(core: &Arc<Core>, headers: &HeaderMap, remote: Option<&str>) -> Option<AuthCtx> {
    let token = bearer(headers)?;
    if let Some(o) = oauth::server(core).authenticate(&token, remote).await {
        return Some(AuthCtx { token_id: o.token_id, token_name: o.token_name, read_only: o.read_only, internal: None });
    }
    let hash = sha256(&token);
    if let Some(i) = srv(core).internal.lock().unwrap().get(&hash).cloned() {
        return Some(AuthCtx { token_id: format!("internal:{}", i.name), token_name: i.name.clone(), read_only: false, internal: Some(i) });
    }
    let mut st = core.store();
    let t = tokens_mut(&mut st.data).iter_mut().find(|x| s(x, "hash") == hash && !truthy(get(x, "revoked")))?;
    t["lastUsed"] = json!(now_ms());
    Some(AuthCtx { token_id: js_string(get(t, "id")), token_name: js_string(get(t, "name")), read_only: truthy(get(t, "readOnly")), internal: None })
}

// ---------------------------------------------------------------------------------------------
// Server lifecycle

fn config(core: &Core) -> (u16, String) {
    let st = core.store();
    let cfg = get(st.settings(), "mcp");
    let port = js_number(get(cfg, "port")).filter(|n| *n >= 0.0 && *n <= 65535.0).map(|n| n as u16).unwrap_or(47900);
    let bind = js_string(get(cfg, "bind"));
    (port, if bind.trim().is_empty() { "127.0.0.1".into() } else { bind.trim().to_string() })
}

fn set_status(core: &Arc<Core>, v: Value) -> Value {
    *srv(core).status.lock().unwrap() = v.clone();
    core.send("mcp:status", v.clone());
    v
}

/// The status object (`{running, error, url}`) as returned by `mcpStatus`.
pub fn status(core: &Core) -> Value {
    let mut v = srv(core).status.lock().unwrap().clone();
    if let Some(o) = v.as_object_mut() {
        o.remove("port");
    }
    v
}

/// mcp.js `start()`: listens on `settings.mcp.bind:port` when enabled. Binds synchronously, so the
/// returned status is final. Sends `mcp:status`.
pub fn start(core: &Arc<Core>) -> Value {
    let enabled = truthy(get(get(core.store().settings(), "mcp"), "enabled"));
    if !enabled {
        set_status(core, json!({"running": false, "error": null, "url": null}));
        return status(core);
    }
    if srv(core).running.lock().unwrap().is_some() {
        return status(core);
    }
    let (port, bind) = config(core);
    let host = if bind.contains(':') && !bind.starts_with('[') { format!("[{bind}]") } else { bind.clone() };
    let fail = |core: &Arc<Core>, e: String| {
        set_status(core, json!({"running": false, "error": e, "url": null}));
        status(core)
    };
    let listener = match std::net::TcpListener::bind(format!("{host}:{port}")).and_then(|l| l.set_nonblocking(true).map(|_| l)) {
        Ok(l) => l,
        Err(e) => return fail(core, e.to_string()),
    };
    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let (tx, rx) = watch::channel(false);
    let app = Router::new().fallback(handle).with_state(Ctx { core: Arc::downgrade(core), shutdown: rx.clone() });
    let rt = runtime();
    let task = {
        let _g = rt.enter();
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(e) => return fail(core, e.to_string()),
        };
        let mut rx2 = rx;
        rt.spawn(async move {
            let _ = axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>())
                .with_graceful_shutdown(async move {
                    let _ = rx2.wait_for(|v| *v).await;
                })
                .await;
        })
    };
    *srv(core).running.lock().unwrap() = Some(Running { shutdown: tx, task });
    // The URL shows the configured port; with port 0 (tests) the one actually bound.
    let shown = if port == 0 { actual } else { port };
    set_status(core, json!({"running": true, "error": null, "url": format!("http://{bind}:{shown}/mcp"), "port": actual}));
    status(core)
}

/// mcp.js `stop()`: disconnects all clients and closes the listener. Sends `mcp:status`.
pub fn stop(core: &Arc<Core>) {
    drop_clients(core, |_| true);
    if let Some(r) = srv(core).running.lock().unwrap().take() {
        let _ = r.shutdown.send(true);
        let task = r.task;
        runtime().spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            task.abort();
        });
    }
    set_status(core, json!({"running": false, "error": null, "url": null}));
}

pub fn restart(core: &Arc<Core>) -> Value {
    stop(core);
    start(core)
}

/// Hook targets (wired in `register`).
pub(crate) fn on_session_status(core: &Arc<Core>, p: &Value) {
    let id = s(p, "id").to_string();
    let _ = srv(core).status_tx.send((id.clone(), s(p, "status").to_string()));
    notify_status(core, &id);
}

pub(crate) fn on_oauth_revoked(core: &Core, grant: &Value) {
    let tid = format!("oauth:{}", s(grant, "id"));
    drop_clients(core, |c| c.ctx.token_id == tid);
}

/// `_notifyStatus(s)`: `notifications/resources/updated` to clients subscribed to the session.
fn notify_status(core: &Arc<Core>, id: &str) {
    let Some(sess) = sessions::manager(core).get(id) else { return };
    let uri = status_uri(&sess);
    let clients: Vec<Arc<Client>> = srv(core).clients.lock().unwrap().values().cloned().collect();
    let restrict = restrict_to_shared(core);
    for c in clients {
        if c.subs.lock().unwrap().contains(&uri) && can_see_client(core, &c, &sess, restrict) {
            c.notify(&json!({"jsonrpc": "2.0", "method": "notifications/resources/updated", "params": {"uri": uri}}));
        }
    }
}

/// `_notifyListChanged()`: debounced (200 ms) `notifications/resources/list_changed` to all clients.
pub(crate) fn notify_list_changed(core: &Arc<Core>) {
    let srv = srv(core);
    let gen = srv.list_changed_gen.fetch_add(1, Ordering::SeqCst) + 1;
    let weak = Arc::downgrade(core);
    runtime().spawn(async move {
        tokio::time::sleep(Duration::from_millis(200)).await;
        let Some(core) = weak.upgrade() else { return };
        let srv = self::srv(&core);
        if srv.list_changed_gen.load(Ordering::SeqCst) != gen {
            return;
        }
        let clients: Vec<Arc<Client>> = srv.clients.lock().unwrap().values().cloned().collect();
        for c in clients {
            c.notify(&json!({"jsonrpc": "2.0", "method": "notifications/resources/list_changed"}));
        }
    });
}

// ---------------------------------------------------------------------------------------------
// HTTP

#[derive(Clone)]
struct Ctx {
    core: Weak<Core>,
    shutdown: watch::Receiver<bool>,
}

fn is_loopback(addr: Option<&str>) -> bool {
    matches!(addr, None | Some("127.0.0.1") | Some("::1") | Some("::ffff:127.0.0.1"))
}

fn empty(status: u16) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
    r
}

/// The transport's JSON error responses (`{"jsonrpc":"2.0","error":{...},"id":null}`).
fn rpc_http_error(status: u16, code: i64, message: &str) -> Response {
    let body = json!({"jsonrpc": "2.0", "error": {"code": code, "message": message}, "id": null}).to_string();
    let mut r = Response::new(Body::from(body));
    *r.status_mut() = StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST);
    r.headers_mut().insert(header::CONTENT_TYPE, HeaderValue::from_static("application/json"));
    r
}

fn sse_event(data: &str) -> String {
    format!("event: message\ndata: {data}\n\n")
}

fn sse_response(sid: &str, body: Body) -> Response {
    let mut r = Response::new(body);
    let h = r.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"));
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
    h.insert(header::CONNECTION, HeaderValue::from_static("keep-alive"));
    h.insert("x-accel-buffering", HeaderValue::from_static("no"));
    if let Ok(v) = HeaderValue::from_str(sid) {
        h.insert("mcp-session-id", v);
    }
    r
}

fn header_str<'a>(h: &'a HeaderMap, name: &str) -> &'a str {
    h.get(name).and_then(|v| v.to_str().ok()).unwrap_or("")
}

async fn handle(State(ctx): State<Ctx>, req: Request) -> Response {
    let Some(core) = ctx.core.upgrade() else { return empty(503) };
    let remote = req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string());
    let fwd = Some(header_str(req.headers(), "x-forwarded-for").to_string()).filter(|f| !f.is_empty());
    let external = !is_loopback(remote.as_deref()) || fwd.is_some();
    let who = fwd.clone().or(remote.clone());
    // OAuth metadata, registration, sign-in and token endpoints need no bearer token.
    let req = match oauth::server(&core).handle(req, who.clone()).await {
        Ok(r) => return r,
        Err(req) => req,
    };
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let Some(auth) = authenticate(&core, req.headers(), who.as_deref()).await else {
        core.audit.add(json!({"source": if external { "external" } else { "mcp" }, "action": "auth.denied", "detail": format!("{method} {path}"), "remote": who}));
        let mut r = empty(401);
        if let Ok(v) = HeaderValue::from_str(&oauth::server(&core).challenge(req.headers())) {
            r.headers_mut().insert(header::WWW_AUTHENTICATE, v);
        }
        return r;
    };
    if external && !auth.token_id.is_empty() {
        core.audit.add(json!({"source": "external", "action": "request", "token": auth.token_name, "detail": format!("{method} {path}"), "remote": who}));
    }
    let endpoint = if path == "/mcp" {
        None
    } else if let Some(slug) = path.strip_prefix("/mcp/").filter(|s| !s.is_empty() && !s.contains('/')) {
        match find_endpoint(&core, slug) {
            Some(ep) => Some(ep.slug),
            None => return empty(404),
        }
    } else {
        return empty(404);
    };

    let headers = req.headers().clone();
    let req_sender = sender_header(&headers);
    let mut body: Option<Value> = None;
    if method == Method::POST {
        let raw: Bytes = match axum::body::to_bytes(req.into_body(), MAX_BODY).await {
            Ok(b) => b,
            Err(_) => return rpc_http_error(413, -32000, "Payload Too Large"),
        };
        let text = String::from_utf8_lossy(&raw);
        if !text.is_empty() {
            match serde_json::from_str::<Value>(&text) {
                Ok(v) => body = Some(v),
                Err(_) => {
                    let mut r = Response::new(Body::from("invalid json"));
                    *r.status_mut() = StatusCode::BAD_REQUEST;
                    return r;
                }
            }
        }
    }

    let sid = Some(header_str(&headers, "mcp-session-id").to_string()).filter(|s| !s.is_empty());
    let client = sid.as_ref().and_then(|id| srv(&core).clients.lock().unwrap().get(id).cloned());
    if let Some(c) = &client {
        if c.ctx.token_id != auth.token_id {
            return empty(403);
        }
        if c.endpoint != endpoint {
            return empty(404);
        }
    }
    let target = match client {
        Some(c) => Target::Existing(sid.clone().unwrap_or_default(), c),
        None => {
            let has_init = match &body {
                Some(Value::Array(a)) => a.iter().any(is_initialize_request),
                Some(v) => is_initialize_request(v),
                None => false,
            };
            if method != Method::POST || !has_init {
                return rpc_http_error(
                    if sid.is_some() { 404 } else { 400 },
                    -32000,
                    if sid.is_some() { "Unknown session" } else { "No session; send initialize first" },
                );
            }
            core.audit.add(json!({
                "source": if external { "external" } else { "mcp" },
                "action": "connect",
                "token": auth.token_name,
                "detail": endpoint.as_ref().map(|e| format!("/mcp/{e}")).unwrap_or_default(),
                "remote": who,
            }));
            Target::New(auth, external, endpoint, req_sender.clone())
        }
    };
    transport(&core, &ctx.shutdown, method, &headers, body, target, req_sender).await
}

enum Target {
    New(AuthCtx, bool, Option<String>, Option<String>),
    Existing(String, Arc<Client>),
}

fn check_version(headers: &HeaderMap) -> Option<Response> {
    let v = header_str(headers, "mcp-protocol-version");
    if v.is_empty() || SUPPORTED_PROTOCOL_VERSIONS.contains(&v) {
        return None;
    }
    Some(rpc_http_error(
        400,
        -32000,
        &format!("Bad Request: Unsupported protocol version: {v} (supported versions: {})", SUPPORTED_PROTOCOL_VERSIONS.join(", ")),
    ))
}

/// `StreamableHTTPServerTransport.handleRequest` (stateful mode, SSE responses).
async fn transport(
    core: &Arc<Core>,
    shutdown: &watch::Receiver<bool>,
    method: Method,
    headers: &HeaderMap,
    body: Option<Value>,
    target: Target,
    req_sender: Option<String>,
) -> Response {
    let accept = header_str(headers, "accept").to_string();
    match method {
        Method::GET => {
            if !accept.contains("text/event-stream") {
                return rpc_http_error(406, -32000, "Not Acceptable: Client must accept text/event-stream");
            }
            let Target::Existing(sid, client) = target else {
                return rpc_http_error(400, -32000, "Bad Request: Server not initialized");
            };
            if let Some(r) = check_version(headers) {
                return r;
            }
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            {
                let mut slot = client.stream.lock().unwrap();
                if slot.as_ref().is_some_and(|t| !t.is_closed()) {
                    return rpc_http_error(409, -32000, "Conflict: Only one SSE stream is allowed per session");
                }
                *slot = Some(tx);
            }
            let msgs = tokio_stream::wrappers::UnboundedReceiverStream::new(rx);
            let ticks = tokio_stream::wrappers::IntervalStream::new(tokio::time::interval_at(tokio::time::Instant::now() + KEEPALIVE, KEEPALIVE))
                .map(|_| ": keepalive\n\n".to_string());
            let stream = futures::stream::select(msgs, ticks)
                .map(|s| Ok::<_, std::convert::Infallible>(Bytes::from(s)))
                .take_until(ended(client.closed.subscribe(), shutdown.clone()));
            sse_response(&sid, Body::from_stream(stream))
        }
        Method::DELETE => {
            let Target::Existing(sid, client) = target else {
                return rpc_http_error(400, -32000, "Bad Request: Server not initialized");
            };
            if let Some(r) = check_version(headers) {
                return r;
            }
            srv(core).clients.lock().unwrap().remove(&sid);
            client.close();
            empty(200)
        }
        Method::POST => {
            if !accept.contains("application/json") || !accept.contains("text/event-stream") {
                return rpc_http_error(406, -32000, "Not Acceptable: Client must accept both application/json and text/event-stream");
            }
            if !header_str(headers, "content-type").contains("application/json") {
                return rpc_http_error(415, -32000, "Unsupported Media Type: Content-Type must be application/json");
            }
            let Some(body) = body else {
                return rpc_http_error(400, -32700, "Parse error: Invalid JSON");
            };
            let messages: Vec<Value> = match body {
                Value::Array(a) => a,
                v => vec![v],
            };
            if !messages.iter().all(is_jsonrpc_message) {
                return rpc_http_error(400, -32700, "Parse error: Invalid JSON-RPC message");
            }
            let has_init = messages.iter().any(is_initialize_request);
            let (sid, client) = match target {
                Target::Existing(sid, client) => {
                    if has_init {
                        return rpc_http_error(400, -32600, "Invalid Request: Server already initialized");
                    }
                    if let Some(r) = check_version(headers) {
                        return r;
                    }
                    (sid, client)
                }
                Target::New(auth, external, endpoint, default_sender) => {
                    if messages.len() > 1 {
                        return rpc_http_error(400, -32600, "Invalid Request: Only one initialization request is allowed");
                    }
                    let sid = uuid::Uuid::new_v4().to_string();
                    let client = Arc::new(Client {
                        ctx: auth,
                        external,
                        endpoint,
                        default_sender,
                        subs: Mutex::new(HashSet::new()),
                        stream: Mutex::new(None),
                        closed: watch::channel(false).0,
                        cancels: Mutex::new(HashMap::new()),
                    });
                    srv(core).clients.lock().unwrap().insert(sid.clone(), client.clone());
                    (sid, client)
                }
            };
            let mut requests = vec![];
            for m in messages {
                if m.get("method").is_some() && m.get("id").is_some() {
                    requests.push(m);
                } else if s(&m, "method") == "notifications/cancelled" {
                    let rid = get(get(&m, "params"), "requestId").to_string();
                    if let Some(c) = client.cancels.lock().unwrap().remove(&rid) {
                        let _ = c.send(true);
                    }
                }
            }
            if requests.is_empty() {
                return empty(202);
            }
            let (tx, rx) = mpsc::unbounded_channel::<String>();
            let n = requests.len();
            for m in requests {
                let key = get(&m, "id").to_string();
                let (ctx_tx, cancel) = watch::channel(false);
                client.cancels.lock().unwrap().insert(key.clone(), ctx_tx);
                let (core, client, tx, req_sender) = (core.clone(), client.clone(), tx.clone(), req_sender.clone());
                tokio::spawn(async move {
                    let out = handle_message(&core, &client, &m, cancel, req_sender).await;
                    client.cancels.lock().unwrap().remove(&key);
                    let _ = tx.send(sse_event(&out.to_string()));
                });
            }
            drop(tx);
            let stream = tokio_stream::wrappers::UnboundedReceiverStream::new(rx)
                .take(n)
                .map(|s| Ok::<_, std::convert::Infallible>(Bytes::from(s)))
                .take_until(ended(client.closed.subscribe(), shutdown.clone()));
            sse_response(&sid, Body::from_stream(stream))
        }
        _ => {
            let mut r = rpc_http_error(405, -32000, "Method not allowed.");
            r.headers_mut().insert(header::ALLOW, HeaderValue::from_static("GET, POST, DELETE"));
            r
        }
    }
}

/// Resolves when the client is closed or the server shuts down.
async fn ended(mut closed: watch::Receiver<bool>, mut shutdown: watch::Receiver<bool>) {
    tokio::select! {
        _ = wait_true(&mut closed) => {}
        _ = wait_true(&mut shutdown) => {}
    }
}

/// Waits until the flag is set; never resolves when the sender is gone without setting it.
async fn wait_true(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        futures::future::pending::<()>().await;
    }
}

// ---------------------------------------------------------------------------------------------
// JSON-RPC message validation (the SDK's zod schemas)

fn is_id(v: &Value) -> bool {
    v.is_string() || v.as_i64().is_some() || v.as_u64().is_some() || v.as_f64().is_some_and(|f| f.fract() == 0.0)
}

fn only_keys(o: &Map<String, Value>, allowed: &[&str]) -> bool {
    o.keys().all(|k| allowed.contains(&k.as_str()))
}

fn is_jsonrpc_message(v: &Value) -> bool {
    let Some(o) = v.as_object() else { return false };
    if o.get("jsonrpc") != Some(&json!("2.0")) {
        return false;
    }
    let params_ok = o.get("params").is_none_or(Value::is_object);
    if let Some(m) = o.get("method") {
        if !m.is_string() || !params_ok {
            return false;
        }
        return match o.get("id") {
            Some(id) => is_id(id) && only_keys(o, &["jsonrpc", "id", "method", "params"]),
            None => only_keys(o, &["jsonrpc", "method", "params"]),
        };
    }
    if let Some(r) = o.get("result") {
        return r.is_object() && o.get("id").is_some_and(is_id) && only_keys(o, &["jsonrpc", "id", "result"]);
    }
    if let Some(e) = o.get("error").and_then(Value::as_object) {
        let code_ok = e.get("code").is_some_and(|c| c.as_i64().is_some());
        let msg_ok = e.get("message").is_some_and(Value::is_string);
        return code_ok && msg_ok && o.get("id").is_none_or(is_id) && only_keys(o, &["jsonrpc", "id", "error"]);
    }
    false
}

fn is_initialize_request(v: &Value) -> bool {
    if !is_jsonrpc_message(v) || s(v, "method") != "initialize" || v.get("id").is_none() {
        return false;
    }
    let p = get(v, "params");
    let ci = get(p, "clientInfo");
    get(p, "protocolVersion").is_string() && get(p, "capabilities").is_object() && get(ci, "name").is_string() && get(ci, "version").is_string()
}

fn type_name(v: Option<&Value>) -> &'static str {
    match v {
        None => "undefined",
        Some(Value::Null) => "null",
        Some(Value::Bool(_)) => "boolean",
        Some(Value::Number(_)) => "number",
        Some(Value::String(_)) => "string",
        Some(Value::Array(_)) => "array",
        Some(Value::Object(_)) => "object",
    }
}

/// A request params validation error as the SDK reports it (`-32603`, the zod issues as JSON).
fn params_error(issues: Vec<(&str, Vec<&str>, Option<&Value>)>) -> (i64, String) {
    let list: Vec<Value> = issues
        .into_iter()
        .map(|(expected, path, got)| {
            json!({
                "expected": expected,
                "code": "invalid_type",
                "path": path,
                "message": format!("Invalid input: expected {expected}, received {}", type_name(got)),
            })
        })
        .collect();
    (-32603, serde_json::to_string_pretty(&Value::Array(list)).unwrap_or_default())
}

// ---------------------------------------------------------------------------------------------
// JSON-RPC dispatch

fn rpc_result(id: &Value, result: Value) -> Value {
    json!({"result": result, "jsonrpc": "2.0", "id": id})
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

async fn handle_message(core: &Arc<Core>, client: &Arc<Client>, m: &Value, cancel: watch::Receiver<bool>, req_sender: Option<String>) -> Value {
    let id = get(m, "id");
    match dispatch(core, client, s(m, "method"), m.get("params"), cancel, req_sender).await {
        Ok(v) => rpc_result(id, v),
        Err((code, msg)) => rpc_error(id, code, &msg),
    }
}

type RpcResult = Result<Value, (i64, String)>;

fn require_params(params: Option<&Value>) -> Result<&Value, (i64, String)> {
    match params {
        Some(p) if p.is_object() => Ok(p),
        _ => Err(params_error(vec![("object", vec!["params"], params)])),
    }
}

fn scoped_instructions(core: &Core, slug: &str) -> String {
    let target = find_endpoint(core, slug)
        .map(|ep| {
            let pname = core.store().find_project(&ep.project_id).map(|p| s(p, "name").to_string()).unwrap_or_else(|| ep.project_id.clone());
            format!("{pname}/{}", ep.session)
        })
        .unwrap_or_else(|| slug.to_string());
    format!(
        "TermClaw session-scoped endpoint (/mcp/{slug}) bound to session \"{target}\".\n\
         All tools (send_to_session, read_output, wait_until_idle, list_sessions, run_command) automatically target this session — no session or project argument is needed."
    )
}

async fn dispatch(
    core: &Arc<Core>,
    client: &Arc<Client>,
    method: &str,
    params: Option<&Value>,
    cancel: watch::Receiver<bool>,
    req_sender: Option<String>,
) -> RpcResult {
    match method {
        "initialize" => {
            let p = require_params(params)?;
            let ci = get(p, "clientInfo");
            let mut issues = vec![];
            if !get(p, "protocolVersion").is_string() {
                issues.push(("string", vec!["params", "protocolVersion"], p.get("protocolVersion")));
            }
            if !get(p, "capabilities").is_object() {
                issues.push(("object", vec!["params", "capabilities"], p.get("capabilities")));
            }
            if !ci.is_object() {
                issues.push(("object", vec!["params", "clientInfo"], p.get("clientInfo")));
            } else {
                if !get(ci, "name").is_string() {
                    issues.push(("string", vec!["params", "clientInfo", "name"], ci.get("name")));
                }
                if !get(ci, "version").is_string() {
                    issues.push(("string", vec!["params", "clientInfo", "version"], ci.get("version")));
                }
            }
            if !issues.is_empty() {
                return Err(params_error(issues));
            }
            let requested = s(p, "protocolVersion");
            let version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) { requested } else { LATEST_PROTOCOL_VERSION };
            let instructions = match &client.endpoint {
                Some(slug) => scoped_instructions(core, slug),
                None => SERVER_INSTRUCTIONS.to_string(),
            };
            Ok(json!({
                "protocolVersion": version,
                "capabilities": {"resources": {"subscribe": true, "listChanged": true}, "logging": {}, "tools": {"listChanged": true}},
                "serverInfo": {"name": "termclaw", "version": core.version},
                "instructions": instructions,
            }))
        }
        "ping" | "logging/setLevel" => Ok(json!({})),
        "tools/list" => Ok(json!({"tools": visible_tools(client)})),
        "tools/call" => {
            let p = require_params(params)?;
            let mut issues = vec![];
            if !get(p, "name").is_string() {
                issues.push(("string", vec!["params", "name"], p.get("name")));
            }
            if let Some(a) = p.get("arguments").filter(|a| !a.is_object()) {
                issues.push(("record", vec!["params", "arguments"], Some(a)));
            }
            if !issues.is_empty() {
                return Err(params_error(issues));
            }
            Ok(call_tool(core, client, s(p, "name"), p.get("arguments").cloned().unwrap_or_else(|| json!({})), cancel, req_sender).await)
        }
        "resources/list" => {
            let restrict = restrict_to_shared(core);
            let list: Vec<Value> = visible_for_client(core, client, restrict)
                .iter()
                .map(|x| {
                    json!({
                        "description": format!("Status of session {}", x.base().name()),
                        "mimeType": "application/json",
                        "uri": status_uri(x),
                        "name": format!("{}/{}", project_name(x), x.base().name()),
                    })
                })
                .collect();
            Ok(json!({"resources": list}))
        }
        "resources/templates/list" => Ok(json!({"resourceTemplates": [{
            "name": "session-status",
            "uriTemplate": "session://{project}/{name}/status",
            "description": "Status of a session (working / waiting / ...)",
            "mimeType": "application/json",
        }]})),
        "resources/read" => {
            let p = require_params(params)?;
            let Some(uri) = p.get("uri").and_then(Value::as_str) else {
                return Err(params_error(vec![("string", vec!["params", "uri"], p.get("uri"))]));
            };
            let href = url::Url::parse(uri).map_err(|_| (-32603, "Invalid URL".to_string()))?.to_string();
            let Some((project, name)) = match_status_uri(&href) else {
                return Err((-32602, format!("MCP error -32602: Resource {href} not found")));
            };
            let sess = resolve_resource(core, client, &percent_decode(&name, false), Some(&percent_decode(&project, false))).map_err(|e| (-32603, e))?;
            let text = session_info(&sess).to_string();
            Ok(json!({"contents": [{"uri": href, "mimeType": "application/json", "text": text}]}))
        }
        "resources/subscribe" | "resources/unsubscribe" => {
            let p = require_params(params)?;
            let Some(uri) = p.get("uri").and_then(Value::as_str) else {
                return Err(params_error(vec![("string", vec!["params", "uri"], p.get("uri"))]));
            };
            let mut subs = client.subs.lock().unwrap();
            if method == "resources/subscribe" {
                subs.insert(uri.to_string());
            } else {
                subs.remove(uri);
            }
            Ok(json!({}))
        }
        _ => Err((-32601, "Method not found".into())),
    }
}

/// `session://{project}/{name}/status` (the SDK `UriTemplate` matches `[^/,]+` per variable).
fn match_status_uri(href: &str) -> Option<(String, String)> {
    let rest = href.strip_prefix("session://")?.strip_suffix("/status")?;
    let (p, n) = rest.split_once('/')?;
    let ok = |x: &str| !x.is_empty() && !x.contains('/') && !x.contains(',');
    (ok(p) && ok(n)).then(|| (p.to_string(), n.to_string()))
}

fn visible_tools(client: &Client) -> Vec<Value> {
    let list = if client.endpoint.is_some() { scoped_tools() } else { tools() };
    list.iter().filter(|t| !(client.ctx.read_only && WRITE_TOOLS.contains(&s(t, "name")))).cloned().collect()
}

// ---------------------------------------------------------------------------------------------
// Access control and session info

fn restrict_to_shared(core: &Core) -> bool {
    truthy(get(get(core.store().settings(), "mcp"), "restrictToShared"))
}

fn can_see(ctx: &AuthCtx, sess: &SessionRef, restrict: bool) -> bool {
    let b = sess.base();
    if let Some(i) = &ctx.internal {
        let keys = i.keys.lock().unwrap();
        return keys.contains(&format!("{}/{}", b.project_id, b.name())) || keys.contains(&b.id);
    }
    !restrict || b.state().shared
}

fn resolve_endpoint_session(core: &Arc<Core>, slug: &str) -> Result<(EndpointCfg, SessionRef), String> {
    let Some(ep) = find_endpoint(core, slug) else {
        return Err(format!("MCP endpoint /mcp/{slug} not found"));
    };
    let found = sessions::manager(core).find(core, &ep.session, Some(&ep.project_id));
    match found {
        Some(sess) => Ok((ep, sess)),
        None => {
            let pname = core.store().find_project(&ep.project_id).map(|p| s(p, "name").to_string()).unwrap_or_else(|| ep.project_id.clone());
            Err(format!("Target session {pname}/{} for endpoint /mcp/{slug} is not running", ep.session))
        }
    }
}

fn can_see_client(core: &Arc<Core>, client: &Client, sess: &SessionRef, restrict: bool) -> bool {
    if let Some(slug) = &client.endpoint {
        return resolve_endpoint_session(core, slug).is_ok_and(|(_, target)| target.base().id == sess.base().id);
    }
    can_see(&client.ctx, sess, restrict)
}

/// `_visible(ctx)` respecting endpoint scoping.
fn visible_for_client(core: &Arc<Core>, client: &Client, restrict: bool) -> Vec<SessionRef> {
    if let Some(slug) = &client.endpoint {
        return resolve_endpoint_session(core, slug).map(|(_, s)| vec![s]).unwrap_or_default();
    }
    sessions::manager(core).list(None).into_iter().filter(|x| can_see(&client.ctx, x, restrict)).collect()
}

/// `_resolve(ctx, ref, project)`.
fn resolve(core: &Arc<Core>, ctx: &AuthCtx, r: &str, project: Option<&str>) -> Result<SessionRef, String> {
    let project = project.filter(|p| !p.is_empty());
    let found = sessions::manager(core).find(core, r, project);
    match found {
        Some(x) if can_see(ctx, &x, restrict_to_shared(core)) => Ok(x),
        _ => Err(format!("Session not found or not shared: {}{r}", project.map(|p| format!("{p}/")).unwrap_or_default())),
    }
}

fn resolve_resource(core: &Arc<Core>, client: &Client, r: &str, project: Option<&str>) -> Result<SessionRef, String> {
    if let Some(slug) = &client.endpoint {
        let (_, target) = resolve_endpoint_session(core, slug)?;
        let found = sessions::manager(core).find(core, r, project.filter(|p| !p.is_empty()));
        return match found {
            Some(x) if x.base().id == target.base().id => Ok(x),
            _ => Err(format!("Session not available on endpoint /mcp/{slug}")),
        };
    }
    resolve(core, &client.ctx, r, project)
}

fn project_name(sess: &SessionRef) -> String {
    sess.base().project().map(|p| s(&p, "name").to_string()).unwrap_or_else(|| "?".into())
}

fn project_name_value(sess: &SessionRef) -> Value {
    sess.base().project().map(|p| get(&p, "name").clone()).unwrap_or(Value::Null)
}

/// `statusUri(s)`.
pub fn status_uri(sess: &SessionRef) -> String {
    format!("session://{}/{}/status", percent_encode(&project_name(sess)), percent_encode(&sess.base().name()))
}

/// `Math.round`.
fn js_round(x: f64) -> i64 {
    (x + 0.5).floor() as i64
}

/// `_sessionInfo(s)`.
fn session_info(sess: &SessionRef) -> Value {
    let i = sess.info();
    let kind = s(&i, "kind").to_string();
    let last = js_number(get(&i, "lastOutputAt")).unwrap_or(0.0);
    let mut r = Map::new();
    r.insert("id".into(), get(&i, "id").clone());
    r.insert("project".into(), get(&i, "project").clone());
    r.insert("name".into(), get(&i, "name").clone());
    r.insert("kind".into(), get(&i, "kind").clone());
    r.insert(
        "interface".into(),
        json!(if kind == "terminal" { "terminal (text screen; status guessed from output pauses)" } else { "agent (structured messages; exact status)" }),
    );
    r.insert("status".into(), get(&i, "status").clone());
    r.insert("idle_seconds".into(), json!(js_round((now_ms() as f64 - last) / 1000.0)));
    r.insert("command".into(), get(&i, "command").clone());
    r.insert("resource".into(), json!(status_uri(sess)));
    if kind == "acp" {
        if let Some(a) = i.get("agentName") {
            r.insert("agent".into(), a.clone());
        }
    }
    if kind == "agent" {
        r.insert("agent".into(), json!("OpenCode"));
    }
    if truthy(get(&i, "model")) {
        r.insert("model".into(), get(&i, "model").clone());
    }
    let host = get(&i, "host");
    if truthy(host) {
        if let Some(n) = host.get("name") {
            r.insert("host".into(), n.clone());
        }
    }
    let perm = get(&i, "permission");
    if truthy(perm) {
        r.insert("waiting_for".into(), json!(format!("permission: {} (answer in the app)", js_string(get(perm, "title")))));
    }
    Value::Object(r)
}

fn require(core: &Core, flag: &str, label: &str) -> Result<(), String> {
    if truthy(get(get(core.store().settings(), "mcp"), flag)) {
        Ok(())
    } else {
        Err(format!("{label} is disabled in the app settings (MCP permissions)"))
    }
}

// ---------------------------------------------------------------------------------------------
// Tools

fn text_result(v: &Value) -> Value {
    let text = match v {
        Value::String(s) => s.clone(),
        v => serde_json::to_string_pretty(v).unwrap_or_default(),
    };
    json!({"content": [{"type": "text", "text": text}]})
}

fn error_result(text: String) -> Value {
    json!({"content": [{"type": "text", "text": text}], "isError": true})
}

/// `summarizeArgs(args)`.
pub fn summarize_args(args: &Value) -> String {
    if !truthy(args) {
        return String::new();
    }
    let s = args.to_string();
    if s.encode_utf16().count() > 300 {
        let cut: Vec<u16> = s.encode_utf16().take(300).collect();
        format!("{}…", String::from_utf16_lossy(&cut))
    } else {
        s
    }
}

/// Validates tool arguments against the tool's JSON schema like zod does; returns the parsed
/// arguments (unknown keys stripped, schema key order) or the issues.
fn validate(schema: &Value, args: &Value) -> Result<Value, Vec<String>> {
    let Some(obj) = args.as_object() else {
        return Err(vec![format!("Invalid input: expected object, received {}", type_name(Some(args)))]);
    };
    let required: Vec<&str> = get(schema, "required").as_array().map(|a| a.iter().filter_map(Value::as_str).collect()).unwrap_or_default();
    let mut out = Map::new();
    let mut issues = vec![];
    let empty = Map::new();
    for (key, prop) in get(schema, "properties").as_object().unwrap_or(&empty) {
        let v = obj.get(key);
        if v.is_none() && !required.contains(&key.as_str()) {
            continue;
        }
        let before = issues.len();
        check_value(prop, v, key.clone(), &mut issues);
        if issues.len() == before {
            if let Some(v) = v {
                out.insert(key.clone(), v.clone());
            }
        }
    }
    if issues.is_empty() {
        Ok(Value::Object(out))
    } else {
        Err(issues)
    }
}

fn check_value(prop: &Value, v: Option<&Value>, path: String, issues: &mut Vec<String>) {
    let at = |msg: String| format!("{msg} at {path}");
    let ty = s(prop, "type");
    if let Some(options) = prop.get("enum").and_then(Value::as_array) {
        if !v.is_some_and(|v| options.contains(v)) {
            let list: Vec<String> = options.iter().map(|o| o.to_string()).collect();
            issues.push(at(format!("Invalid option: expected one of {}", list.join("|"))));
        }
        return;
    }
    let expected = if ty == "integer" { "number" } else { ty };
    let type_ok = matches!(
        (ty, v),
        ("string", Some(Value::String(_))) | ("boolean", Some(Value::Bool(_))) | ("integer", Some(Value::Number(_))) | ("array", Some(Value::Array(_)))
    );
    if !type_ok {
        issues.push(at(format!("Invalid input: expected {expected}, received {}", type_name(v))));
        return;
    }
    let Some(v) = v else { return };
    match ty {
        "integer" => {
            let n = v.as_f64().unwrap_or(f64::NAN);
            if n.fract() != 0.0 || n.abs() > 9007199254740991.0 {
                issues.push(at("Invalid input: expected int, received number".into()));
                return;
            }
            if let Some(min) = js_number(get(prop, "minimum")).filter(|m| n < *m) {
                issues.push(at(format!("Too small: expected number to be >={min}")));
            }
            if let Some(max) = js_number(get(prop, "maximum")).filter(|m| n > *m) {
                issues.push(at(format!("Too big: expected number to be <={max}")));
            }
        }
        "array" => {
            let items = v.as_array().map(Vec::as_slice).unwrap_or(&[]);
            for (i, item) in items.iter().enumerate() {
                check_value(get(prop, "items"), Some(item), format!("{path}[{i}]"), issues);
            }
            if let Some(min) = js_number(get(prop, "minItems")).filter(|m| (items.len() as f64) < *m) {
                issues.push(at(format!("Too small: expected array to have >={min} items")));
            }
        }
        _ => {}
    }
}

async fn call_tool(
    core: &Arc<Core>,
    client: &Arc<Client>,
    name: &str,
    args: Value,
    cancel: watch::Receiver<bool>,
    req_sender: Option<String>,
) -> Value {
    let Some(tool) = visible_tools(client).into_iter().find(|t| s(t, "name") == name) else {
        return error_result(format!("MCP error -32602: Tool {name} not found"));
    };
    let args = match validate(get(&tool, "inputSchema"), &args) {
        Ok(a) => a,
        Err(issues) => {
            return error_result(format!("MCP error -32602: Input validation error: Invalid arguments for tool {name}: {}", issues.join("\n")));
        }
    };
    let started = Instant::now();
    let source = if client.ctx.internal.is_some() {
        "orchestrator"
    } else if client.external {
        "external"
    } else {
        "mcp"
    };
    let call = Call { core, client, ctx: &client.ctx, cancel, req_sender: req_sender.as_deref() };
    let audit_detail = match &client.endpoint {
        Some(slug) => format!("[/mcp/{slug}] {}", summarize_args(&args)),
        None => summarize_args(&args),
    };
    let token_label = match req_sender.as_deref().or(client.default_sender.as_deref()) {
        Some(sender) if !sender.is_empty() && sender != client.ctx.token_name => format!("{} ({sender})", client.ctx.token_name),
        _ => client.ctx.token_name.clone(),
    };
    match run_tool(&call, name, &args).await {
        Ok(v) => {
            core.audit.add(json!({"source": source, "token": token_label, "action": name, "detail": audit_detail, "ms": started.elapsed().as_millis() as u64}));
            text_result(&v)
        }
        Err(e) => {
            core.audit.add(json!({"source": source, "token": token_label, "action": name, "detail": audit_detail, "error": e}));
            error_result(format!("Error: {e}"))
        }
    }
}

struct Call<'a> {
    core: &'a Arc<Core>,
    client: &'a Client,
    ctx: &'a AuthCtx,
    cancel: watch::Receiver<bool>,
    req_sender: Option<&'a str>,
}

impl<'a> Call<'a> {
    fn resolve_target(&self, a: &Value) -> Result<(Option<EndpointCfg>, SessionRef), String> {
        if let Some(slug) = &self.client.endpoint {
            let (ep, sess) = resolve_endpoint_session(self.core, slug)?;
            return Ok((Some(ep), sess));
        }
        let sess = resolve(self.core, self.ctx, arg(a, "session").unwrap_or(""), arg(a, "project"))?;
        Ok((None, sess))
    }

    fn effective_sender(&self, a: &Value) -> Option<String> {
        self.req_sender
            .filter(|s| !s.is_empty())
            .or_else(|| self.client.default_sender.as_deref().filter(|s| !s.is_empty()))
            .or_else(|| arg(a, "sender").map(str::trim).filter(|s| !s.is_empty()))
            .or_else(|| Some(self.ctx.token_name.as_str()).filter(|s| !s.is_empty()))
            .map(String::from)
    }
}

fn arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str)
}

fn arg_num(a: &Value, k: &str) -> Option<i64> {
    a.get(k).and_then(Value::as_f64).map(|n| n as i64)
}

/// Copies `keys` from `src` into a new object; missing keys are left out (JSON.stringify drops undefined).
fn pick(src: &Value, keys: &[(&str, &str)]) -> Map<String, Value> {
    let mut m = Map::new();
    for (to, from) in keys {
        if let Some(v) = src.get(*from) {
            m.insert((*to).to_string(), v.clone());
        }
    }
    m
}

fn is_done(status: &str) -> bool {
    matches!(status, "waiting" | "exited" | "error" | "disconnected")
}

fn add_key(ctx: &AuthCtx, sess: &SessionRef) {
    if let Some(i) = &ctx.internal {
        i.keys.lock().unwrap().insert(format!("{}/{}", sess.base().project_id, sess.base().name()));
    }
}

fn output_text(sess: &SessionRef, lines: usize) -> Value {
    get(&sess.read_output(lines, None), "text").clone()
}

async fn messages_of(sess: &SessionRef) -> Vec<Value> {
    if let Some(f) = sess.clone().agent_call("messages", Args(vec![])) {
        if let Ok(Value::Array(a)) = f.await {
            return a;
        }
    }
    get(&sess.info(), "messages").as_array().cloned().unwrap_or_default()
}

async fn run_tool(call: &Call<'_>, name: &str, a: &Value) -> Result<Value, String> {
    let core = call.core;
    let ctx = call.ctx;
    match name {
        "list_projects" => {
            let st = core.store();
            let list: Vec<Value> = st
                .projects()
                .iter()
                .map(|p| {
                    let mut m = pick(p, &[("id", "id"), ("name", "name"), ("type", "type")]);
                    if truthy(get(p, "hostId")) {
                        if let Some(n) = st.get_host(s(p, "hostId")).and_then(|h| h.get("name")) {
                            m.insert("host".into(), n.clone());
                        }
                    } else if let Some(h) = p.get("host") {
                        m.insert("host".into(), h.clone());
                    }
                    let hosts: Vec<Value> = get(p, "hosts")
                        .as_array()
                        .map(|ids| {
                            ids.iter()
                                .filter_map(|id| st.get_host(&js_string(id)).map(|h| get(h, "name").clone()))
                                .filter(truthy)
                                .collect()
                        })
                        .unwrap_or_default();
                    m.insert("hosts".into(), Value::Array(hosts));
                    if let Some(d) = p.get("directory") {
                        m.insert("directory".into(), d.clone());
                    }
                    let cmds: Vec<Value> = get(p, "commands").as_array().map(|c| c.iter().map(|x| get(x, "name").clone()).collect()).unwrap_or_default();
                    m.insert("commands".into(), Value::Array(cmds));
                    Value::Object(m)
                })
                .collect();
            Ok(Value::Array(list))
        }
        "list_sessions" => {
            let mut list = visible_for_client(core, call.client, restrict_to_shared(core));
            if let Some(project) = arg(a, "project").filter(|p| !p.is_empty()) {
                let pid = core.store().find_project(project).map(|p| s(p, "id").to_string());
                list.retain(|x| pid.as_deref() == Some(x.base().project_id.as_str()));
            }
            Ok(Value::Array(list.iter().map(session_info).collect()))
        }
        "read_output" => {
            let (_, sess) = call.resolve_target(a)?;
            let lines = arg_num(a, "lines").filter(|n| *n != 0);
            let out = sess.read_output(lines.unwrap_or(50) as usize, arg_num(a, "since"));
            let mut r = json!({
                "session": sess.base().name(),
                "project": project_name_value(&sess),
                "status": sess.base().status(),
                "marker": get(&out, "marker"),
                "output": get(&out, "text"),
            });
            if sess.base().kind != "terminal" {
                let msgs = messages_of(&sess).await;
                let n = lines.unwrap_or(20).max(0) as usize;
                r["messages"] = Value::Array(msgs[msgs.len().saturating_sub(n)..].to_vec());
            }
            Ok(r)
        }
        "wait_until_idle" => {
            let (_, sess) = call.resolve_target(a)?;
            let started = Instant::now();
            let timeout = arg_num(a, "timeout_sec").filter(|n| *n != 0).unwrap_or(600);
            let mut rx = srv(core).status_tx.subscribe();
            let mut cancel = call.cancel.clone();
            let timed_out = if is_done(&sess.base().status()) {
                false
            } else {
                let id = sess.base().id.clone();
                let wait = async {
                    loop {
                        match rx.recv().await {
                            Ok((sid, st)) if sid == id && is_done(&st) => return,
                            Err(broadcast::error::RecvError::Lagged(_)) if is_done(&sess.base().status()) => return,
                            Err(broadcast::error::RecvError::Closed) => futures::future::pending::<()>().await,
                            _ => {}
                        }
                    }
                };
                tokio::select! {
                    _ = wait => false,
                    _ = tokio::time::sleep(Duration::from_secs(timeout as u64)) => true,
                    _ = wait_true(&mut cancel) => true,
                }
            };
            let tail = arg_num(a, "tail_lines").unwrap_or(40).max(0) as usize;
            Ok(json!({
                "session": sess.base().name(),
                "project": project_name_value(&sess),
                "status": sess.base().status(),
                "timed_out": timed_out,
                "waited_sec": js_round(started.elapsed().as_secs_f64()),
                "output": output_text(&sess, tail),
            }))
        }
        "wait_for_any_idle" => {
            let refs: Vec<String> = get(a, "sessions").as_array().map(|x| x.iter().map(js_string).collect()).unwrap_or_default();
            let list = refs.iter().map(|r| resolve(core, ctx, r, None)).collect::<Result<Vec<_>, _>>()?;
            let done = |x: &SessionRef| {
                json!({
                    "session": x.base().name(),
                    "project": project_name_value(x),
                    "status": x.base().status(),
                    "timed_out": false,
                    "output": output_text(x, 40),
                })
            };
            let mut rx = srv(core).status_tx.subscribe();
            if !truthy(get(a, "only_new")) {
                if let Some(ready) = list.iter().find(|x| x.base().status() == "waiting") {
                    return Ok(done(ready));
                }
            }
            let timeout = arg_num(a, "timeout_sec").filter(|n| *n != 0).unwrap_or(600);
            let mut cancel = call.cancel.clone();
            let wait = async {
                loop {
                    match rx.recv().await {
                        Ok((sid, st)) if st == "waiting" => {
                            if let Some(x) = list.iter().find(|x| x.base().id == sid) {
                                return x.clone();
                            }
                        }
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            if let Some(x) = list.iter().find(|x| x.base().status() == "waiting") {
                                return x.clone();
                            }
                        }
                        Err(broadcast::error::RecvError::Closed) => futures::future::pending::<()>().await,
                        _ => {}
                    }
                }
            };
            tokio::select! {
                x = wait => Ok(done(&x)),
                _ = tokio::time::sleep(Duration::from_secs(timeout as u64)) => Ok(json!({
                    "timed_out": true,
                    "statuses": list.iter().map(|x| json!({"session": x.base().name(), "status": x.base().status()})).collect::<Vec<_>>(),
                })),
                _ = wait_true(&mut cancel) => Ok(json!({"timed_out": true, "aborted": true})),
            }
        }
        "send_to_session" => {
            require(core, "allowSend", "Sending to sessions")?;
            let (ep, sess) = call.resolve_target(a)?;
            let enter = a.get("enter") != Some(&Value::Bool(false));
            let raw_text = arg(a, "text").unwrap_or("");
            let sender = if ep.as_ref().is_some_and(|e| e.tag_sender) { call.effective_sender(a) } else { None };
            let text = match &sender {
                Some(who) => format!("[from: {who}]\n{raw_text}"),
                None => raw_text.to_string(),
            };
            sess.clone().send(text, enter).await?;
            let mut res = json!({"ok": true, "session": sess.base().name(), "project": project_name_value(&sess)});
            if let Some(who) = sender {
                res["sender"] = json!(who);
            }
            Ok(res)
        }
        "open_session" => {
            require(core, "allowOpenSession", "Opening sessions")?;
            let project = arg(a, "project").unwrap_or("");
            let p = core.store().find_project(project).cloned().ok_or_else(|| format!("Unknown project {project}"))?;
            let kind = arg(a, "kind").unwrap_or("");
            let mut opts = Map::new();
            if let Some(host) = arg(a, "host").filter(|h| !h.is_empty()) {
                if !kind.is_empty() && kind != "terminal" {
                    return Err("Sessions on a further host are terminals".into());
                }
                let st = core.store();
                let ids: Vec<String> = get(&p, "hosts").as_array().map(|x| x.iter().map(js_string).collect()).unwrap_or_default();
                let names: Vec<String> =
                    ids.iter().filter_map(|id| st.get_host(id).map(|h| js_string(get(h, "name")))).filter(|n| !n.is_empty()).collect();
                let h = st.find_host(host).map(|h| s(h, "id").to_string());
                match h {
                    Some(hid) if ids.contains(&hid) => {
                        opts.insert("hostId".into(), json!(hid));
                    }
                    _ => {
                        let avail = if names.is_empty() { "none".to_string() } else { names.join(", ") };
                        return Err(format!("Project {} has no further host \"{host}\". Available: {avail}", js_string(get(&p, "name"))));
                    }
                }
            }
            if let Some(n) = arg(a, "name").filter(|n| !n.is_empty()) {
                opts.insert("name".into(), json!(n));
            }
            if let Some(c) = arg(a, "command") {
                opts.insert("command".into(), json!(c));
            }
            if !kind.is_empty() {
                opts.insert("kind".into(), json!(kind));
            }
            if kind == "acp" {
                opts.insert("acpAgent".into(), json!(arg(a, "acp_agent").filter(|x| !x.is_empty()).unwrap_or("opencode")));
            }
            let sess = sessions::manager(core).open(core, s(&p, "id"), &Value::Object(opts))?;
            add_key(ctx, &sess);
            Ok(session_info(&sess))
        }
        "run_command" => {
            require(core, "allowRunCommand", "Running saved commands")?;
            let (_, sess) = call.resolve_target(a)?;
            let command = arg(a, "command").unwrap_or("");
            let p = sess.base().project().unwrap_or(Value::Null);
            let cmds = get(&p, "commands").as_array().cloned().unwrap_or_default();
            let Some(c) = cmds.iter().find(|x| s(x, "name") == command) else {
                let names: Vec<String> = cmds.iter().map(|x| js_string(get(x, "name"))).collect();
                return Err(format!("No saved command \"{command}\" in project {}. Available: {}", js_string(get(&p, "name")), names.join(", ")));
            };
            let text = js_string(get(c, "command"));
            sess.clone().send(text.clone(), true).await?;
            Ok(json!({"ok": true, "ran": text, "session": sess.base().name()}))
        }
        "list_hosts" => {
            let snap = termclaw_hosts::hosts::snapshot(core);
            let list: Vec<Value> = snap
                .as_array()
                .map(|a| {
                    a.iter()
                        .map(|h| {
                            let mut m = pick(
                                h,
                                &[
                                    ("id", "id"),
                                    ("name", "name"),
                                    ("hostname", "hostname"),
                                    ("port", "port"),
                                    ("user", "user"),
                                    ("workspace", "workspace"),
                                    ("tags", "tags"),
                                    ("reachable", "reachable"),
                                    ("app_sessions", "appSessions"),
                                ],
                            );
                            m.insert("remote_tmux_sessions".into(), get(h, "remoteTmux").clone());
                            Value::Object(m)
                        })
                        .collect()
                })
                .unwrap_or_default();
            Ok(Value::Array(list))
        }
        "find_free_host" => {
            let h = termclaw_hosts::hosts::find_free(core, arg(a, "tag").unwrap_or("")).await;
            if h.is_null() {
                return Err("No reachable host found".into());
            }
            let mut m = pick(&h, &[("id", "id"), ("name", "name"), ("hostname", "hostname"), ("workspace", "workspace"), ("app_sessions", "appSessions")]);
            m.insert("remote_tmux_sessions".into(), get(&h, "remoteTmux").clone());
            Ok(Value::Object(m))
        }
        "create_directory" => {
            require(core, "allowCreateDirectory", "Creating directories")?;
            let host = arg(a, "host").unwrap_or("");
            let h = core.store().find_host(host).cloned().ok_or_else(|| format!("Unknown host {host}"))?;
            termclaw_hosts::hosts::create_directory(&h, arg(a, "path").unwrap_or("")).await
        }
        "create_project" => {
            require(core, "allowCreateProject", "Creating projects")?;
            let name = arg(a, "name").unwrap_or("");
            let host = arg(a, "host").unwrap_or("");
            if core.store().find_project(name).is_some() {
                return Err("A project with this name already exists".into());
            }
            let h = core.store().find_host(host).cloned().ok_or_else(|| format!("Unknown host {host}"))?;
            let dir = match arg(a, "directory").filter(|d| !d.is_empty()) {
                Some(d) => d.to_string(),
                None => {
                    let ws = Some(s(&h, "workspace")).filter(|w| !w.is_empty()).unwrap_or("~");
                    format!("{}/{name}", ws.strip_suffix('/').unwrap_or(ws))
                }
            };
            let kind = arg(a, "kind").filter(|k| !k.is_empty());
            let p = core.store().save_project(&json!({
                "name": name, "type": "ssh", "hostId": get(&h, "id"), "directory": dir, "tmux": true, "keepAlive": true,
                "defaultSession": {
                    "name": if kind == Some("agent") { "agent" } else { "shell" },
                    "command": arg(a, "start_command").unwrap_or(""),
                    "kind": kind.unwrap_or("terminal"),
                },
            }));
            let mut result = json!({"project": {"id": get(&p, "id"), "name": get(&p, "name"), "host": get(&h, "name"), "directory": dir}});
            if a.get("open") != Some(&Value::Bool(false)) {
                let sess = sessions::manager(core).open(core, s(&p, "id"), &json!({}))?;
                add_key(ctx, &sess);
                result["session"] = session_info(&sess);
            }
            // mcp.js emits `project-created`; main.js answers with `config:changed`.
            core.send("config:changed", core.public_config());
            Ok(result)
        }
        _ => Err(format!("Tool {name} not found")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_like_zod() {
        let t = tools().iter().find(|t| s(t, "name") == "read_output").unwrap();
        let schema = get(t, "inputSchema");
        assert_eq!(validate(schema, &json!({})).unwrap_err(), vec!["Invalid input: expected string, received undefined at session"]);
        assert_eq!(validate(schema, &json!({"session": "a", "lines": 0})).unwrap_err(), vec!["Too small: expected number to be >=1 at lines"]);
        assert_eq!(validate(schema, &json!({"session": "a", "lines": 1.5})).unwrap_err(), vec!["Invalid input: expected int, received number at lines"]);
        assert_eq!(validate(schema, &json!({"zz": 1, "lines": 3, "session": "s"})).unwrap().to_string(), r#"{"session":"s","lines":3}"#);
        let t = tools().iter().find(|t| s(t, "name") == "wait_for_any_idle").unwrap();
        let schema = get(t, "inputSchema");
        assert_eq!(validate(schema, &json!({"sessions": []})).unwrap_err(), vec!["Too small: expected array to have >=1 items at sessions"]);
        assert_eq!(validate(schema, &json!({"sessions": [1]})).unwrap_err(), vec!["Invalid input: expected string, received number at sessions[0]"]);
        let t = tools().iter().find(|t| s(t, "name") == "open_session").unwrap();
        assert_eq!(
            validate(get(t, "inputSchema"), &json!({"project": "p", "kind": "x"})).unwrap_err(),
            vec![r#"Invalid option: expected one of "terminal"|"agent"|"acp" at kind"#]
        );
    }

    #[test]
    fn jsonrpc_messages() {
        assert!(is_jsonrpc_message(&json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})));
        assert!(!is_jsonrpc_message(&json!({"jsonrpc": "2.0", "id": 1.5, "method": "ping"})));
        assert!(is_jsonrpc_message(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"})));
        assert!(is_jsonrpc_message(&json!({"jsonrpc": "2.0", "id": 9, "result": {}})));
        assert!(!is_jsonrpc_message(&json!({"foo": 1})));
        assert_eq!(match_status_uri("session://p/n/status"), Some(("p".into(), "n".into())));
        assert_eq!(match_status_uri("foo://x"), None);
        assert_eq!(summarize_args(&json!({})), "{}");
        assert_eq!(summarize_args(&Value::Null), "");
    }

    #[test]
    fn bearer_header() {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("bearer  abc "));
        assert_eq!(bearer(&h).as_deref(), Some("abc"));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearerabc"));
        assert_eq!(bearer(&h), None);
    }
}

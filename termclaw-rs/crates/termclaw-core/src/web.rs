//! Local / remote Web UI server (port of `src/main/web.js`): serves the renderer bundle over HTTP with
//! a small `window.termclaw` bridge (POST /api + SSE /events) protected by an access token.
//!
//! The server runs on its own tokio runtime so it can be (re)started from synchronous hooks
//! (`web:restart`) and from the Tauri setup without a caller-provided runtime.
use crate::core::{Core, WebStatus};
use crate::util;
use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::sse::{Event as SseEvent, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::Router;
use futures::StreamExt;
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::Duration;
use subtle::ConstantTimeEq;
use tokio::sync::watch;

pub const COOKIE_NAME: &str = "termclaw_web";
pub const DEFAULT_PORT: u16 = 47901;
const API_LIMIT: usize = 10 * 1024 * 1024;
const AUTH_LIMIT: usize = 8192;

pub const WEB_BRIDGE_JS: &str = r#"'use strict';
(() => {
  if (window.termclaw) return;
  const listeners = new Map();
  let es = null;
  let retryMs = 500;

  function connectEvents() {
    if (es) { try { es.close(); } catch {} }
    es = new EventSource('/events');
    es.onopen = () => { retryMs = 500; };
    es.onmessage = (ev) => {
      try {
        const { channel, payload } = JSON.parse(ev.data);
        for (const cb of listeners.get(channel) || []) {
          try { cb(payload); } catch (err) { console.error(err); }
        }
      } catch {}
    };
    es.onerror = () => {
      try { es.close(); } catch {}
      es = null;
      setTimeout(connectEvents, retryMs);
      retryMs = Math.min(10000, retryMs * 2);
    };
  }
  connectEvents();

  window.termclaw = {
    isWeb: true,
    async call(method, ...args) {
      const r = await fetch('/api', {
        method: 'POST',
        headers: { 'content-type': 'application/json' },
        body: JSON.stringify({ method, args }),
      });
      if (r.status === 401) {
        location.reload();
        throw new Error('Authentication required');
      }
      const data = await r.json().catch(() => ({}));
      if (!r.ok || data.error) throw new Error(data.error || ('HTTP ' + r.status));
      return data.result;
    },
    pathForFile() { return ''; },
    on(channel, cb) {
      if (!listeners.has(channel)) listeners.set(channel, new Set());
      listeners.get(channel).add(cb);
      return () => listeners.get(channel).delete(cb);
    },
  };
})();
"#;

pub fn login_html(error: &str) -> String {
    let err = if error.is_empty() { String::new() } else { format!("<div class=\"err\">{error}</div>") };
    format!(
        r#"<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width, initial-scale=1" />
  <title>TermClaw — Sign in</title>
  <style>
    :root {{ color-scheme: dark; }}
    * {{ box-sizing: border-box; }}
    body {{ margin: 0; min-height: 100vh; display: flex; align-items: center; justify-content: center; background: #141414; color: #e4e4e4; font: 14px/1.45 -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif; }}
    .card {{ width: min(400px, calc(100vw - 32px)); background: #1a1a1a; border: 1px solid #2a2a2a; border-radius: 10px; padding: 24px; }}
    h1 {{ margin: 0 0 6px; font-size: 18px; font-weight: 600; }}
    p {{ margin: 0 0 16px; color: #a3a3a3; font-size: 13px; }}
    input {{ width: 100%; padding: 8px 10px; border-radius: 6px; border: 1px solid #2a2a2a; background: #141414; color: #e4e4e4; font: 13px "SF Mono", Menlo, Consolas, monospace; margin-bottom: 12px; }}
    input:focus {{ outline: 1px solid #3a6fd1; border-color: #3a6fd1; }}
    button {{ width: 100%; padding: 8px 12px; border-radius: 6px; border: none; background: #ececec; color: #141414; font: 600 13px inherit; cursor: pointer; }}
    button:hover {{ background: #fff; }}
    .err {{ color: #f85149; font-size: 12px; margin: -4px 0 12px; }}
  </style>
</head>
<body>
  <form class="card" method="POST" action="/auth">
    <h1>TermClaw Web</h1>
    <p>Enter the Web UI access token from TermClaw Settings (or open the full URL with <code>?token=…</code>).</p>
    <input name="token" type="password" placeholder="Access token" autocomplete="off" autofocus required />
    {err}
    <button type="submit">Sign in</button>
  </form>
</body>
</html>"#
    )
}

/// `decodeURIComponent` (with `plus` = form decoding). Invalid escapes are kept as-is.
pub fn percent_decode(s: &str, plus: bool) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' if i + 2 < b.len() => {
                match u8::from_str_radix(std::str::from_utf8(&b[i + 1..i + 3]).unwrap_or("zz"), 16) {
                    Ok(v) => {
                        out.push(v);
                        i += 3;
                        continue;
                    }
                    Err(_) => out.push(b'%'),
                }
            }
            b'+' if plus => out.push(b' '),
            c => out.push(c),
        }
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `encodeURIComponent`.
pub fn percent_encode(s: &str) -> String {
    let mut out = String::new();
    for &c in s.as_bytes() {
        if c.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&c) {
            out.push(c as char);
        } else {
            out.push_str(&format!("%{c:02X}"));
        }
    }
    out
}

/// web.js `parseCookies`.
pub fn parse_cookies(header: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for part in header.split(';') {
        if let Some(i) = part.find('=') {
            if i > 0 {
                let k = part[..i].trim().to_string();
                let v = percent_decode(part[i + 1..].trim(), false);
                out.retain(|(ok, _)| ok != &k);
                out.push((k, v));
            }
        }
    }
    out
}

/// `URLSearchParams(raw).get(name)`.
pub fn form_get(raw: &str, name: &str) -> Option<String> {
    raw.split('&').find_map(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        (percent_decode(k, true) == name).then(|| percent_decode(v, true))
    })
}

fn safe_equal(a: &str, b: &str) -> bool {
    !a.is_empty() && a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

/// Where the renderer (`index.html`, `styles.css`) and the bundle (`dist/renderer.*`) are read from.
#[derive(Clone, Debug)]
pub struct WebAssets {
    pub renderer_dir: PathBuf,
    pub dist_dir: PathBuf,
}

impl WebAssets {
    /// `TERMCLAW_RENDERER_DIR` / `TERMCLAW_DIST_DIR`, else the first ancestor of the executable or
    /// the working directory that holds `src/renderer/index.html` (the repository checkout).
    pub fn discover() -> WebAssets {
        let env = |k: &str| std::env::var_os(k).map(PathBuf::from);
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Ok(exe) = std::env::current_exe() {
            roots.extend(exe.ancestors().map(Path::to_path_buf));
        }
        if let Ok(cwd) = std::env::current_dir() {
            roots.extend(cwd.ancestors().map(Path::to_path_buf));
        }
        let root = roots.into_iter().find(|r| r.join("src/renderer/index.html").is_file()).unwrap_or_default();
        WebAssets {
            renderer_dir: env("TERMCLAW_RENDERER_DIR").unwrap_or_else(|| root.join("src/renderer")),
            dist_dir: env("TERMCLAW_DIST_DIR").unwrap_or_else(|| root.join("dist")),
        }
    }
}

/// web.js `renderIndexHtml`.
pub fn render_index_html(raw: &str) -> String {
    static CSP: OnceLock<regex::Regex> = OnceLock::new();
    let re = CSP.get_or_init(|| regex::Regex::new(r#"(?i)<meta http-equiv="Content-Security-Policy"[^>]*>"#).unwrap());
    let csp = r#"<meta http-equiv="Content-Security-Policy" content="default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; font-src 'self' data:; connect-src 'self'" />"#;
    re.replacen(raw, 1, regex::NoExpand(csp))
        .replacen("../../dist/renderer.css", "/dist/renderer.css", 1)
        .replacen("href=\"styles.css\"", "href=\"/styles.css\"", 1)
        .replacen(
            "<script src=\"../../dist/renderer.js\"></script>",
            "<script src=\"/web-bridge.js\"></script>\n  <script src=\"/dist/renderer.js\"></script>",
            1,
        )
}

fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("termclaw-web")
            .enable_all()
            .build()
            .expect("web runtime")
    })
}

struct Running {
    shutdown: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// The server state kept in a Core ext.
pub struct WebServer {
    assets: Mutex<WebAssets>,
    running: Mutex<Option<Running>>,
}

fn server(core: &Arc<Core>) -> Arc<WebServer> {
    core.ext(|| WebServer { assets: Mutex::new(WebAssets::discover()), running: Mutex::new(None) })
}

fn status_ext(core: &Arc<Core>) -> Arc<WebStatus> {
    core.ext(|| WebStatus(Mutex::new(json!({"running": false, "url": "", "bind": "127.0.0.1", "port": DEFAULT_PORT, "error": ""}))))
}

fn set_status(core: &Arc<Core>, v: Value) -> Value {
    *status_ext(core).0.lock().unwrap() = v.clone();
    v
}

/// Overrides where the renderer files are served from (packaged builds).
pub fn set_assets(core: &Arc<Core>, assets: WebAssets) {
    *server(core).assets.lock().unwrap() = assets;
}

/// web.js `effectiveConfig()`: (enabled, port, bind).
pub fn effective_config(core: &Core) -> (bool, u16, String) {
    let cfg = util::get(core.store().settings(), "web").clone();
    let enabled = core.cli.web_enabled.unwrap_or_else(|| util::truthy(util::get(&cfg, "enabled")));
    let port = core
        .cli
        .web_port
        .filter(|p| *p != 0)
        .or_else(|| util::js_number(util::get(&cfg, "port")).filter(|n| *n >= 1.0 && *n <= 65535.0 && n.fract() == 0.0).map(|n| n as u16))
        .unwrap_or(DEFAULT_PORT);
    let bind_cfg = util::get(&cfg, "bind");
    let bind = core
        .cli
        .web_bind
        .clone()
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| if util::truthy(bind_cfg) { util::js_string(bind_cfg) } else { "127.0.0.1".into() });
    let bind = bind.trim();
    (enabled, port, if bind.is_empty() { "127.0.0.1".into() } else { bind.to_string() })
}

/// The current status (`running`, `url`, `bind`, `port`, `error`).
pub fn status(core: &Arc<Core>) -> Value {
    status_ext(core).0.lock().unwrap().clone()
}

/// web.js `start()`: binds synchronously so the returned status is final.
pub fn start(core: &Arc<Core>) -> Value {
    let (enabled, port, bind) = effective_config(core);
    stop(core);
    if !enabled {
        return set_status(core, json!({"running": false, "url": "", "bind": bind, "port": port, "error": ""}));
    }
    let host = if bind.contains(':') && !bind.starts_with('[') { format!("[{bind}]") } else { bind.clone() };
    let listener = match std::net::TcpListener::bind(format!("{host}:{port}")).and_then(|l| l.set_nonblocking(true).map(|_| l)) {
        Ok(l) => l,
        Err(e) => return set_status(core, json!({"running": false, "url": "", "bind": bind, "port": port, "error": e.to_string()})),
    };
    let actual = listener.local_addr().map(|a| a.port()).unwrap_or(port);
    let (tx, rx) = watch::channel(false);
    let app = router(core, rx.clone());
    let rt = runtime();
    let task = {
        let _g = rt.enter();
        let listener = match tokio::net::TcpListener::from_std(listener) {
            Ok(l) => l,
            Err(e) => return set_status(core, json!({"running": false, "url": "", "bind": bind, "port": port, "error": e.to_string()})),
        };
        let mut rx2 = rx.clone();
        rt.spawn(async move {
            let _ = axum::serve(listener, app)
                .with_graceful_shutdown(async move {
                    let _ = rx2.wait_for(|v| *v).await;
                })
                .await;
        })
    };
    drop(rx);
    *server(core).running.lock().unwrap() = Some(Running { shutdown: tx, task });
    let host_for_url = if bind == "0.0.0.0" || bind == "::" { "127.0.0.1".to_string() } else { host };
    core.audit.add(json!({"source": "app", "action": "web.start", "detail": format!("{bind}:{actual}")}));
    set_status(core, json!({"running": true, "url": format!("http://{host_for_url}:{actual}"), "bind": bind, "port": actual, "error": ""}))
}

/// web.js `stop()`: ends SSE streams and closes the listener.
pub fn stop(core: &Arc<Core>) {
    if let Some(r) = server(core).running.lock().unwrap().take() {
        let _ = r.shutdown.send(true);
        // SSE streams end on the shutdown signal; abort as a fallback for slow clients.
        let task = r.task;
        runtime().spawn(async move {
            tokio::time::sleep(Duration::from_secs(2)).await;
            task.abort();
        });
    }
    let mut st = status(core);
    if let Some(o) = st.as_object_mut() {
        o.insert("running".into(), json!(false));
        o.insert("url".into(), json!(""));
    }
    set_status(core, st);
}

pub fn restart(core: &Arc<Core>) -> Value {
    stop(core);
    start(core)
}

/// Hooks: `web:restart` (settings changed) restarts and reports `web:status`; `shutdown` stops.
pub fn register(core: &Arc<Core>) {
    status_ext(core);
    core.on("web:restart", |c, _| {
        restart(c);
        c.send("web:status", c.web_status_info());
    });
    core.on("shutdown", |c, _| stop(c));
}

#[derive(Clone)]
struct Ctx {
    core: Weak<Core>,
    shutdown: watch::Receiver<bool>,
}

fn router(core: &Arc<Core>, shutdown: watch::Receiver<bool>) -> Router {
    Router::new().fallback(handle).with_state(Ctx { core: Arc::downgrade(core), shutdown })
}

fn html(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response()
}

fn json_resp(status: StatusCode, v: Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json")], v.to_string()).into_response()
}

fn set_cookie(tok: &str) -> String {
    format!("{COOKIE_NAME}={}; HttpOnly; Path=/; SameSite=Lax", percent_encode(tok))
}

fn redirect_with_cookie(tok: &str) -> Response {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = StatusCode::FOUND;
    r.headers_mut().insert(header::SET_COOKIE, HeaderValue::from_str(&set_cookie(tok)).unwrap_or(HeaderValue::from_static("")));
    r.headers_mut().insert(header::LOCATION, HeaderValue::from_static("/"));
    r
}

fn is_authed(headers: &HeaderMap, tok: &str) -> bool {
    let h = |n: header::HeaderName| headers.get(n).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    let auth = h(header::AUTHORIZATION);
    if let Some(b) = auth.strip_prefix("Bearer ") {
        if safe_equal(b.trim(), tok) {
            return true;
        }
    }
    parse_cookies(&h(header::COOKIE)).into_iter().find(|(k, _)| k == COOKIE_NAME).is_some_and(|(_, v)| safe_equal(&v, tok))
}

fn query_get(q: &str, name: &str) -> Option<String> {
    form_get(q, name)
}

async fn handle(State(ctx): State<Ctx>, req: Request) -> Response {
    let Some(core) = ctx.core.upgrade() else {
        return json_resp(StatusCode::SERVICE_UNAVAILABLE, json!({"error": "shutting down"}));
    };
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().unwrap_or("").to_string();
    let tok = core.store().get_web_token();

    if method == Method::GET && path == "/" {
        if let Some(supplied) = query_get(&query, "token") {
            if safe_equal(&supplied, &tok) {
                return redirect_with_cookie(&tok);
            }
            return html(StatusCode::UNAUTHORIZED, login_html("Invalid access token."));
        }
    }

    if method == Method::POST && path == "/auth" {
        let raw = match to_bytes(req.into_body(), AUTH_LIMIT).await {
            Ok(b) => String::from_utf8_lossy(&b).into_owned(),
            Err(_) => return json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "Request body too large"})),
        };
        let supplied = form_get(&raw, "token").unwrap_or_default();
        if safe_equal(supplied.trim(), &tok) {
            return redirect_with_cookie(&tok);
        }
        return html(StatusCode::UNAUTHORIZED, login_html("Invalid access token."));
    }

    if method == Method::POST && path == "/logout" {
        return (
            StatusCode::OK,
            [
                (header::SET_COOKIE, format!("{COOKIE_NAME}=; HttpOnly; Path=/; Max-Age=0; SameSite=Lax")),
                (header::CONTENT_TYPE, "application/json".to_string()),
            ],
            "{\"ok\":true}",
        )
            .into_response();
    }

    if !is_authed(req.headers(), &tok) {
        if path == "/api" || path == "/events" {
            return json_resp(StatusCode::UNAUTHORIZED, json!({"error": "Authentication required"}));
        }
        return html(StatusCode::OK, login_html(""));
    }

    let assets = server(&core).assets.lock().unwrap().clone();

    if method == Method::GET && path == "/" {
        return match std::fs::read_to_string(assets.renderer_dir.join("index.html")) {
            Ok(raw) => (
                StatusCode::OK,
                [(header::CONTENT_TYPE, "text/html; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
                render_index_html(&raw),
            )
                .into_response(),
            Err(e) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e.to_string()})),
        };
    }

    if method == Method::GET && path == "/web-bridge.js" {
        return (
            StatusCode::OK,
            [(header::CONTENT_TYPE, "application/javascript; charset=utf-8"), (header::CACHE_CONTROL, "no-store")],
            WEB_BRIDGE_JS,
        )
            .into_response();
    }

    if method == Method::GET && path == "/events" {
        let rx = core.events.subscribe();
        drop(core);
        let mut shutdown = ctx.shutdown.clone();
        let first = futures::stream::once(async { Ok::<_, std::convert::Infallible>(SseEvent::default().comment("connected")) });
        let events = tokio_stream::wrappers::BroadcastStream::new(rx).filter_map(|r| async move {
            let ev = r.ok()?;
            let line = json!({"channel": ev.channel, "payload": ev.payload}).to_string();
            Some(Ok(SseEvent::default().data(line)))
        });
        let stream = first.chain(events).take_until(async move {
            let _ = shutdown.wait_for(|v| *v).await;
        });
        let mut r = Sse::new(stream).keep_alive(KeepAlive::new().interval(Duration::from_secs(25)).text("ping")).into_response();
        let h = r.headers_mut();
        h.insert(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream; charset=utf-8"));
        h.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache, no-transform"));
        h.insert("x-accel-buffering", HeaderValue::from_static("no"));
        return r;
    }

    if method == Method::POST && path == "/api" {
        let raw = match to_bytes(req.into_body(), API_LIMIT).await {
            Ok(b) => b,
            Err(_) => return json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "Request body too large"})),
        };
        let body: Value = if raw.is_empty() {
            json!({})
        } else {
            match serde_json::from_slice(&raw) {
                Ok(v) => v,
                Err(_) => return json_resp(StatusCode::BAD_REQUEST, json!({"error": "Invalid JSON"})),
            }
        };
        let m = body.get("method").cloned().unwrap_or(Value::Null);
        let args = body.get("args").and_then(Value::as_array).cloned().unwrap_or_default();
        let name = m.as_str().map(str::to_string);
        let known = name.as_deref().is_some_and(|n| core.api.read().unwrap().has(n));
        let Some(name) = name.filter(|_| known) else {
            let shown = match &m {
                Value::String(s) => s.clone(),
                Value::Null => "undefined".into(),
                v => util::js_string(v),
            };
            return json_resp(StatusCode::NOT_FOUND, json!({"error": format!("Unknown API method {shown}")}));
        };
        return match crate::api::dispatch(&core, &name, args).await {
            Ok(v) => json_resp(StatusCode::OK, json!({"result": v})),
            Err(e) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e})),
        };
    }

    if method == Method::POST && path == "/test-api" && test_mode() {
        let raw = match to_bytes(req.into_body(), API_LIMIT).await {
            Ok(b) => b,
            Err(_) => return json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": "Request body too large"})),
        };
        let body: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| json!({}));
        return match test_api(&core, &body).await {
            Ok(v) => json_resp(StatusCode::OK, json!({"result": v})),
            Err(e) => json_resp(StatusCode::INTERNAL_SERVER_ERROR, json!({"error": e})),
        };
    }

    if method == Method::GET {
        let file = match path.as_str() {
            "/styles.css" => Some(assets.renderer_dir.join("styles.css")),
            "/dist/renderer.js" | "/dist/renderer.css" | "/dist/renderer.js.map" | "/dist/renderer.css.map" => {
                Some(assets.dist_dir.join(&path["/dist/".len()..]))
            }
            _ => None,
        };
        if let Some(file) = file {
            if let Ok(bytes) = tokio::fs::read(&file).await {
                let ct = match file.extension().and_then(|e| e.to_str()).unwrap_or("") {
                    "js" => "application/javascript; charset=utf-8",
                    "css" => "text/css; charset=utf-8",
                    "map" => "application/json; charset=utf-8",
                    _ => "application/octet-stream",
                };
                return (StatusCode::OK, [(header::CONTENT_TYPE, ct), (header::CACHE_CONTROL, "no-cache")], bytes).into_response();
            }
        }
    }

    (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/plain; charset=utf-8")], "Not found").into_response()
}

/// The E2E test hook (replaces `window.__termclaw` of the Electron build): only with an isolated
/// data dir (`TERMCLAW_USER_DATA`) and `TERMCLAW_TEST_MODE=1`, and still behind the web token.
fn test_mode() -> bool {
    std::env::var_os("TERMCLAW_USER_DATA").is_some() && std::env::var("TERMCLAW_TEST_MODE").as_deref() == Ok("1")
}

async fn test_api(core: &Arc<Core>, body: &Value) -> Result<Value, String> {
    use crate::sessions;
    let op = body["op"].as_str().unwrap_or_default();
    let id = body["id"].as_str().unwrap_or_default();
    let mgr = sessions::manager(core);
    let get = |id: &str| mgr.get(id).ok_or_else(|| format!("No session {id}"));
    Ok(match op {
        "sessions" => {
            let pid = body["projectId"].as_str();
            Value::Array(mgr.list(pid).iter().map(|s| s.info()).collect())
        }
        "info" => get(id)?.info(),
        "status" => json!(get(id)?.base().status()),
        "running" => json!(get(id)?.is_running()),
        "output" => {
            let lines = body["lines"].as_u64().unwrap_or(200) as usize;
            get(id)?.read_output(lines, body["since"].as_i64())
        }
        "serialize" => json!(get(id)?.serialize()),
        "write" => {
            get(id)?.write(body["data"].as_str().unwrap_or_default(), false);
            json!(true)
        }
        "send" => {
            let enter = body["enter"].as_bool().unwrap_or(true);
            get(id)?.send(body["text"].as_str().unwrap_or_default().to_string(), enter).await?
        }
        "open" => {
            let pid = body["projectId"].as_str().unwrap_or_default();
            mgr.open(core, pid, &body["opts"])?.info()
        }
        "close" => {
            mgr.close(core, id, body["killTmux"].as_bool().unwrap_or(false));
            json!(true)
        }
        "find" => {
            let r = body["ref"].as_str().unwrap_or_default();
            mgr.find(core, r, body["project"].as_str()).map(|s| s.info()).unwrap_or(Value::Null)
        }
        "storeGet" => {
            let st = core.store();
            match body["key"].as_str() {
                Some(k) if !k.is_empty() => st.data.pointer(&format!("/{}", k.replace('.', "/"))).cloned().unwrap_or(Value::Null),
                _ => st.data.clone(),
            }
        }
        "storeSet" => {
            let key = body["key"].as_str().filter(|k| !k.is_empty()).ok_or("key required")?;
            let mut st = core.store();
            let mut cur = &mut st.data;
            let parts: Vec<&str> = key.split('.').collect();
            for p in &parts[..parts.len() - 1] {
                if !cur[*p].is_object() {
                    cur[*p] = json!({});
                }
                cur = &mut cur[*p];
            }
            cur[parts[parts.len() - 1]] = body["value"].clone();
            st.save();
            json!(true)
        }
        "notificationLog" => Value::Array(core.notification_log.lock().unwrap().clone()),
        "clearNotificationLog" => {
            core.notification_log.lock().unwrap().clear();
            json!(true)
        }
        "activeSession" => json!(*core.active_session.lock().unwrap()),
        "state" => core.get_state(),
        _ => return Err(format!("Unknown test op {op}")),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cookies_and_forms() {
        let c = parse_cookies("a=1;termclaw_web=ab%20c;=x; b");
        assert_eq!(c, vec![("a".into(), "1".into()), ("termclaw_web".into(), "ab c".into())]);
        assert_eq!(form_get("x=1&token=a+b%2B", "token").as_deref(), Some("a b+"));
        assert_eq!(form_get("x=1", "token"), None);
        assert_eq!(percent_decode("%zz%4", false), "%zz%4");
        assert_eq!(percent_encode("a b/é"), "a%20b%2F%C3%A9");
        assert!(safe_equal("abc", "abc"));
        assert!(!safe_equal("", ""));
        assert!(!safe_equal("abc", "abd"));
    }

    #[test]
    fn index_rewrite() {
        let raw = r#"<meta http-equiv="Content-Security-Policy" content="x">
<link rel="stylesheet" href="../../dist/renderer.css"><link href="styles.css">
<script src="../../dist/renderer.js"></script>"#;
        let out = render_index_html(raw);
        assert!(out.contains("connect-src 'self'"));
        assert!(out.contains("/dist/renderer.css") && out.contains("href=\"/styles.css\""));
        assert!(out.contains("<script src=\"/web-bridge.js\"></script>\n  <script src=\"/dist/renderer.js\"></script>"));
    }
}

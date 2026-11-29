//! `OpenCodeClient`: HTTP API client and SSE event stream of an OpenCode (v2) server.
use base64::Engine;
use serde_json::{json, Map, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use termclaw_core::util::{get, or, truthy};
use tokio::sync::{broadcast, watch};

/// Default request timeout of [`OpenCodeClient::api`] (JS `{ timeout = 30000 }`).
pub const DEFAULT_TIMEOUT_MS: u64 = 30_000;

/// Events of the client (JS `EventEmitter` events `connected`, `event`, `stream-error`).
#[derive(Debug, Clone)]
pub enum ClientEvent {
    /// The event stream (re)connected.
    Connected,
    /// One parsed server event (`{type, data, ...}`).
    Event(Value),
    /// The event stream failed; it reconnects after 1.5 s unless closed.
    StreamError(String),
}

type Listener = Arc<dyn Fn(&ClientEvent) + Send + Sync>;

struct Inner {
    url: String,
    auth: String,
    http: reqwest::Client,
    closed: AtomicBool,
    close_tx: watch::Sender<bool>,
    events: broadcast::Sender<ClientEvent>,
    listeners: Mutex<Vec<Listener>>,
    /// The server wants the OpenCode 1.18+ prompt body `{ prompt: { text } }`.
    nested_prompt: AtomicBool,
}

/// Client of one OpenCode server. Cheap to clone (all clones share the connection pool, the
/// event stream and the closed state).
#[derive(Clone)]
pub struct OpenCodeClient {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for OpenCodeClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenCodeClient").field("url", &self.inner.url).finish_non_exhaustive()
    }
}

/// JS `encodeURIComponent`.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// `s.slice(0, n)` by characters.
fn cut(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

/// `r.data || fallback`.
fn data_or(r: Value, fallback: Value) -> Value {
    let d = get(&r, "data");
    if truthy(d) {
        d.clone()
    } else {
        fallback
    }
}

/// Splits complete SSE blocks (separated by a blank line) off `buf` and returns the joined `data:`
/// payload of each non-empty block, exactly like the JS parser (`\n\n` separators, `data:` lines
/// trimmed and joined with `\n`).
pub fn take_sse_data(buf: &mut Vec<u8>) -> Vec<String> {
    let mut out = Vec::new();
    while let Some(idx) = buf.windows(2).position(|w| w == b"\n\n") {
        let block: Vec<u8> = buf.drain(..idx + 2).take(idx).collect();
        let block = String::from_utf8_lossy(&block);
        let data = block
            .split('\n')
            .filter(|l| l.starts_with("data:"))
            .map(|l| l[5..].trim())
            .collect::<Vec<_>>()
            .join("\n");
        if !data.is_empty() {
            out.push(data);
        }
    }
    out
}

impl OpenCodeClient {
    /// `new OpenCodeClient({ url, password })`: HTTP basic auth with user `opencode`.
    pub fn new(url: &str, password: &str) -> Self {
        let url = url.strip_suffix('/').unwrap_or(url).to_string();
        let auth = "Basic ".to_string() + &base64::engine::general_purpose::STANDARD.encode(format!("opencode:{password}"));
        let http = reqwest::Client::builder().no_proxy().build().unwrap_or_else(|_| reqwest::Client::new());
        let (close_tx, _) = watch::channel(false);
        let (events, _) = broadcast::channel(1024);
        OpenCodeClient {
            inner: Arc::new(Inner { url, auth, http, closed: AtomicBool::new(false), close_tx, events, listeners: Mutex::new(Vec::new()), nested_prompt: AtomicBool::new(false) }),
        }
    }

    /// Base URL without trailing slash (JS `client.url`).
    pub fn url(&self) -> &str {
        &self.inner.url
    }

    /// Whether [`close`](Self::close) was called.
    pub fn is_closed(&self) -> bool {
        self.inner.closed.load(Ordering::SeqCst)
    }

    /// Registers a listener that is called synchronously for every event (JS `client.on(...)`).
    /// Listeners must not block; they never miss events.
    pub fn on<F: Fn(&ClientEvent) + Send + Sync + 'static>(&self, f: F) {
        self.inner.listeners.lock().unwrap().push(Arc::new(f));
    }

    /// A broadcast receiver of all future events (alternative to [`on`](Self::on); a slow receiver
    /// may lag after 1024 queued events).
    pub fn subscribe(&self) -> broadcast::Receiver<ClientEvent> {
        self.inner.events.subscribe()
    }

    fn emit(&self, ev: ClientEvent) {
        let ls: Vec<Listener> = self.inner.listeners.lock().unwrap().clone();
        for l in ls {
            l(&ev);
        }
        let _ = self.inner.events.send(ev);
    }

    /// `api(method, path, body)` with the default 30 s timeout. Returns the parsed JSON response
    /// (`Null` for an empty body). Errors: `OpenCode <METHOD> <path>: <status> <body[..300]>`,
    /// `fetch failed`, `This operation was aborted` (timeout) or a JSON parse error.
    pub async fn api(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        self.api_with_timeout(method, path, body, DEFAULT_TIMEOUT_MS).await
    }

    /// [`api`](Self::api) with an explicit timeout (JS `{ timeout }`).
    pub async fn api_with_timeout(&self, method: &str, path: &str, body: Option<&Value>, timeout_ms: u64) -> Result<Value, String> {
        let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let mut req = self
            .inner
            .http
            .request(m, format!("{}{}", self.inner.url, path))
            .header("authorization", &self.inner.auth)
            .header("content-type", "application/json")
            .timeout(Duration::from_millis(timeout_ms));
        if let Some(b) = body {
            req = req.body(serde_json::to_vec(b).map_err(|e| e.to_string())?);
        }
        let map_err = |e: reqwest::Error| if e.is_timeout() { "This operation was aborted".to_string() } else { "fetch failed".to_string() };
        let r = req.send().await.map_err(map_err)?;
        let status = r.status();
        let text = r.text().await.map_err(map_err)?;
        if !status.is_success() {
            return Err(format!("OpenCode {method} {path}: {} {}", status.as_u16(), cut(&text, 300)));
        }
        if text.is_empty() {
            return Ok(Value::Null);
        }
        serde_json::from_str(&text).map_err(|e| e.to_string())
    }

    /// Polls `GET /api/info`, falling back to `GET /global/health` (2 s timeout each, every 400 ms), until it answers or `timeout_ms` elapses.
    /// `is_alive` is checked before every attempt (error `OpenCode process exited`). Returns the info.
    pub async fn wait_ready<F: Fn() -> bool>(&self, timeout_ms: u64, is_alive: F) -> Result<Value, String> {
        let end = Instant::now() + Duration::from_millis(timeout_ms);
        let mut last_err: Option<String> = None;
        while Instant::now() < end {
            if !is_alive() {
                return Err("OpenCode process exited".into());
            }
            match self.api_with_timeout("GET", "/api/info", None, 2000).await {
                Ok(v) => return Ok(v),
                Err(e) => last_err = Some(e),
            }
            // OpenCode 1.18+ has no `/api/info` (unknown paths serve the web UI as HTML).
            if let Ok(v) = self.api_with_timeout("GET", "/global/health", None, 2000).await {
                if v.is_object() {
                    return Ok(v);
                }
            }
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
        Err(format!("OpenCode server not reachable: {}", last_err.as_deref().unwrap_or("undefined")))
    }

    /// Subscribes to `GET /api/event` (SSE) and emits events; reconnects after 1.5 s until
    /// [`close`](Self::close). Returns once closed. See [`spawn_event_stream`](Self::spawn_event_stream).
    pub async fn stream_events(&self) {
        let mut close_rx = self.inner.close_tx.subscribe();
        while !self.is_closed() {
            let res: Result<(), String> = tokio::select! {
                _ = close_rx.wait_for(|c| *c) => return,
                r = self.stream_once() => r,
            };
            if let Err(e) = res {
                if self.is_closed() {
                    return;
                }
                self.emit(ClientEvent::StreamError(e));
            }
            if !self.is_closed() {
                tokio::select! {
                    _ = close_rx.wait_for(|c| *c) => return,
                    _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
                }
            }
        }
    }

    async fn stream_once(&self) -> Result<(), String> {
        let mut r = self
            .inner
            .http
            .get(format!("{}/api/event", self.inner.url))
            .header("authorization", &self.inner.auth)
            .header("accept", "text/event-stream")
            .send()
            .await
            .map_err(|_| "fetch failed".to_string())?;
        if !r.status().is_success() {
            return Err(format!("event stream {}", r.status().as_u16()));
        }
        self.emit(ClientEvent::Connected);
        let mut buf: Vec<u8> = Vec::new();
        while let Some(chunk) = r.chunk().await.map_err(|_| "terminated".to_string())? {
            buf.extend_from_slice(&chunk);
            for data in take_sse_data(&mut buf) {
                if let Ok(v) = serde_json::from_str::<Value>(&data) {
                    self.emit(ClientEvent::Event(v));
                }
            }
        }
        Ok(())
    }

    /// Runs [`stream_events`](Self::stream_events) in a tokio task (JS calls it without awaiting).
    pub fn spawn_event_stream(&self) -> tokio::task::JoinHandle<()> {
        let c = self.clone();
        tokio::spawn(async move { c.stream_events().await })
    }

    /// Stops the event stream (also aborts a running stream request).
    pub fn close(&self) {
        self.inner.closed.store(true, Ordering::SeqCst);
        self.inner.close_tx.send_replace(true);
    }

    // ---- Convenience wrappers ----

    /// `POST /api/session` (optionally in `directory`); returns the session (`data`).
    pub async fn create_session(&self, directory: Option<&str>) -> Result<Value, String> {
        let body = match directory {
            Some(d) if !d.is_empty() => json!({ "location": { "directory": d } }),
            _ => json!({}),
        };
        Ok(get(&self.api("POST", "/api/session", Some(&body)).await?, "data").clone())
    }

    /// `GET /api/session/{id}`; returns the session (`data`).
    pub async fn get_session(&self, id: &str) -> Result<Value, String> {
        Ok(get(&self.api("GET", &format!("/api/session/{id}"), None).await?, "data").clone())
    }

    /// Sets a session instruction entry (`PUT .../instructions/entries/{key}` with `{value}`).
    pub async fn set_instructions(&self, id: &str, key: &str, value: &str) -> Result<Value, String> {
        let p = format!("/api/experimental/session/{id}/instructions/entries/{}", encode_uri_component(key));
        self.api("PUT", &p, Some(&json!({ "value": value }))).await
    }

    /// Sets the session model. `model` is `"provider/model"` (string) or `{providerID, id}`;
    /// `variant` (e.g. reasoning effort `"high"`) is optional.
    pub async fn set_model(&self, id: &str, model: &Value, variant: Option<&str>) -> Result<Value, String> {
        let (provider, mid) = match model {
            Value::String(s) => {
                let mut it = s.split('/');
                let provider = it.next().unwrap_or("").to_string();
                (Value::String(provider), Value::String(it.collect::<Vec<_>>().join("/")))
            }
            other => (get(other, "providerID").clone(), get(other, "id").clone()),
        };
        let mut body = Map::new();
        if !provider.is_null() {
            body.insert("providerID".into(), provider);
        }
        if !mid.is_null() {
            body.insert("id".into(), mid);
        }
        if let Some(v) = variant.filter(|v| !v.is_empty()) {
            body.insert("variant".into(), Value::String(v.into()));
        }
        self.api("POST", &format!("/api/session/{id}/model"), Some(&json!({ "model": body }))).await
    }

    /// Models of all connected providers (enabled, not deprecated) as
    /// `[{providerID, id, name, variants: [ids], contextLimit}]`.
    pub async fn list_models(&self) -> Result<Vec<Value>, String> {
        let r = self.api("GET", "/api/model", None).await?;
        let list = data_or(r, json!([]));
        Ok(list
            .as_array()
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .filter(|m| get(m, "enabled") != &Value::Bool(false) && get(m, "status").as_str() != Some("deprecated"))
            .map(|m| {
                let mut o = Map::new();
                if let Some(p) = m.get("providerID") {
                    o.insert("providerID".into(), p.clone());
                }
                let id = or(get(m, "id"), get(m, "modelID"));
                if !id.is_null() {
                    o.insert("id".into(), id.clone());
                }
                let name = or(get(m, "name"), get(m, "id"));
                if !name.is_null() {
                    o.insert("name".into(), name.clone());
                }
                let variants: Vec<Value> =
                    get(m, "variants").as_array().map(|a| a.iter().map(|v| get(v, "id").clone()).collect()).unwrap_or_default();
                o.insert("variants".into(), Value::Array(variants));
                let limit = get(m, "limit");
                let ctx = if truthy(limit) { get(limit, "context") } else { limit };
                let ctx = or(or(ctx, get(m, "context_length")), &Value::Null);
                o.insert("contextLimit".into(), if truthy(ctx) { ctx.clone() } else { json!(0) });
                Value::Object(o)
            })
            .collect())
    }

    /// `GET /api/agent` → `data || []`.
    pub async fn agents(&self) -> Result<Value, String> {
        Ok(data_or(self.api("GET", "/api/agent", None).await?, json!([])))
    }

    /// Selects the session agent.
    pub async fn set_agent(&self, id: &str, agent: &str) -> Result<Value, String> {
        self.api("POST", &format!("/api/session/{id}/agent"), Some(&json!({ "agent": agent }))).await
    }

    /// Pending permission requests → `data || []`.
    pub async fn permissions(&self, id: &str) -> Result<Value, String> {
        Ok(data_or(self.api("GET", &format!("/api/session/{id}/permission"), None).await?, json!([])))
    }

    /// Replies to a permission request (`reply`: `once` | `always` | `reject`, optional message).
    pub async fn reply_permission(&self, id: &str, request_id: &str, reply: &str, message: Option<&str>) -> Result<Value, String> {
        let body = match message.filter(|m| !m.is_empty()) {
            Some(m) => json!({ "reply": reply, "message": m }),
            None => json!({ "reply": reply }),
        };
        let p = format!("/api/session/{id}/permission/{}/reply", encode_uri_component(request_id));
        self.api("POST", &p, Some(&body)).await
    }

    /// Pending questions → `data || []`.
    pub async fn questions(&self, id: &str) -> Result<Value, String> {
        Ok(data_or(self.api("GET", &format!("/api/session/{id}/question"), None).await?, json!([])))
    }

    /// Answers a question (`answers` as the UI sends them).
    pub async fn reply_question(&self, id: &str, request_id: &str, answers: &Value) -> Result<Value, String> {
        let p = format!("/api/session/{id}/question/{}/reply", encode_uri_component(request_id));
        self.api("POST", &p, Some(&json!({ "answers": answers }))).await
    }

    /// Rejects a question.
    pub async fn reject_question(&self, id: &str, request_id: &str) -> Result<Value, String> {
        let p = format!("/api/session/{id}/question/{}/reject", encode_uri_component(request_id));
        self.api("POST", &p, Some(&json!({}))).await
    }

    /// Sends a prompt; `skills` (ids) are attached when non-empty.
    ///
    /// OpenCode 1.18+ expects `{ prompt: { text } }` and has no skill attachments: when the server
    /// rejects the older `{ text, skills }` body with "Missing key prompt", the client switches to
    /// the new shape for good (skills are then not sent).
    pub async fn prompt(&self, id: &str, text: &str, skills: &[String]) -> Result<Value, String> {
        let path = format!("/api/session/{id}/prompt");
        let nested = json!({ "prompt": { "text": text } });
        if self.inner.nested_prompt.load(Ordering::SeqCst) {
            return self.api("POST", &path, Some(&nested)).await;
        }
        let mut body = json!({ "text": text });
        if !skills.is_empty() {
            body["skills"] = Value::Array(skills.iter().map(|s| json!({ "id": s })).collect());
        }
        match self.api("POST", &path, Some(&body)).await {
            Err(e) if e.contains(": 400 ") && e.contains("Missing key") && e.contains("prompt") => {
                self.inner.nested_prompt.store(true, Ordering::SeqCst);
                self.api("POST", &path, Some(&nested)).await
            }
            r => r,
        }
    }

    /// Runs a slash command.
    pub async fn command(&self, id: &str, name: &str, text: Option<&str>) -> Result<Value, String> {
        let body = json!({ "name": name, "text": text.unwrap_or("") });
        self.api("POST", &format!("/api/session/{id}/command"), Some(&body)).await
    }

    /// Compacts the session context.
    pub async fn compact(&self, id: &str) -> Result<Value, String> {
        self.api("POST", &format!("/api/session/{id}/compact"), Some(&json!({}))).await
    }

    /// Runs a shell command in the session.
    pub async fn shell(&self, id: &str, command: &str) -> Result<Value, String> {
        self.api("POST", &format!("/api/session/{id}/shell"), Some(&json!({ "command": command }))).await
    }

    /// `GET /api/command` → `data || []`.
    pub async fn commands(&self) -> Result<Value, String> {
        Ok(data_or(self.api("GET", "/api/command", None).await?, json!([])))
    }

    /// Skills as `[{id, name, description}]`.
    pub async fn skills(&self) -> Result<Vec<Value>, String> {
        let list = data_or(self.api("GET", "/api/skill", None).await?, json!([]));
        Ok(list
            .as_array()
            .map(|a| a.as_slice())
            .unwrap_or(&[])
            .iter()
            .map(|s| {
                let mut o = Map::new();
                if let Some(v) = s.get("id") {
                    o.insert("id".into(), v.clone());
                }
                if let Some(v) = s.get("name") {
                    o.insert("name".into(), v.clone());
                }
                let d = get(s, "description");
                o.insert("description".into(), if truthy(d) { d.clone() } else { json!("") });
                Value::Object(o)
            })
            .collect())
    }

    /// Interrupts the running turn.
    pub async fn interrupt(&self, id: &str) -> Result<Value, String> {
        self.api("POST", &format!("/api/session/{id}/interrupt"), None).await
    }

    /// Raw session messages (newest first) → `data || []`.
    pub async fn messages(&self, id: &str) -> Result<Value, String> {
        Ok(data_or(self.api("GET", &format!("/api/session/{id}/message"), None).await?, json!([])))
    }

    /// Active sessions → `data || {}`.
    pub async fn active(&self) -> Result<Value, String> {
        Ok(data_or(self.api("GET", "/api/session/active", None).await?, json!({})))
    }

    /// Adds/replaces an MCP server config (`PUT /api/experimental/mcp/{name}`).
    pub async fn add_mcp(&self, name: &str, config: &Value) -> Result<Value, String> {
        let p = format!("/api/experimental/mcp/{}", encode_uri_component(name));
        self.api("PUT", &p, Some(&json!({ "config": config }))).await
    }

    /// Raw model list → `data || []`.
    pub async fn models(&self) -> Result<Value, String> {
        Ok(data_or(self.api("GET", "/api/model", None).await?, json!([])))
    }
}

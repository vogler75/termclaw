//! stdio <-> Streamable HTTP bridge for MCP clients that only speak stdio.
//! Behaves like the MCP SDK's `StreamableHTTPClientTransport` behind a `StdioServerTransport`.
use futures::StreamExt;
use reqwest::{header, Client, Response, StatusCode};
use serde_json::{json, Value};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::Mutex;
use tokio::task::JoinSet;

const MAX_RETRIES: u32 = 2;

struct Inner {
    client: Client,
    url: String,
    token: String,
    sender: Option<String>,
    session: StdMutex<Option<String>>,
    proto: StdMutex<Option<String>>,
    out: Mutex<tokio::io::Stdout>,
    get_started: StdMutex<bool>,
}

type Shared = Arc<Inner>;

fn eprint_remote(msg: &str) {
    eprintln!("remote error: {msg}");
}

async fn write_msg(inner: &Inner, v: &Value) {
    let mut line = match serde_json::to_string(v) {
        Ok(s) => s,
        Err(_) => return,
    };
    line.push('\n');
    let mut out = inner.out.lock().await;
    let _ = out.write_all(line.as_bytes()).await;
    let _ = out.flush().await;
}

/// Write a message received from the server; learn the protocol version from the initialize result.
async fn deliver(inner: &Inner, v: Value) {
    if let Some(r) = v.get("result") {
        if let (Some(pv), true) = (r.get("protocolVersion").and_then(|p| p.as_str()), r.get("capabilities").is_some()) {
            *inner.proto.lock().unwrap() = Some(pv.to_string());
        }
    }
    write_msg(inner, &v).await;
}

fn common_headers(inner: &Inner, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
    let mut rb = rb.header(header::AUTHORIZATION, format!("Bearer {}", inner.token));
    if let Some(sender) = &inner.sender {
        rb = rb.header("x-termclaw-sender", sender);
    }
    if let Some(s) = inner.session.lock().unwrap().clone() {
        rb = rb.header("mcp-session-id", s);
    }
    if let Some(p) = inner.proto.lock().unwrap().clone() {
        rb = rb.header("mcp-protocol-version", p);
    }
    rb
}

/// Consume an SSE response, delivering every `message` event. Returns whether any event was seen.
async fn consume_sse(inner: &Inner, resp: Response, last_id: &mut Option<String>) -> Result<bool, String> {
    let mut stream = resp.bytes_stream();
    let mut buf: Vec<u8> = Vec::new();
    let (mut event, mut data, mut id) = (String::new(), Vec::<String>::new(), None::<String>);
    let mut got = false;
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|e| e.to_string())?;
        buf.extend_from_slice(&chunk);
        while let Some(pos) = buf.iter().position(|&b| b == b'\n') {
            let raw: Vec<u8> = buf.drain(..=pos).collect();
            let line = String::from_utf8_lossy(&raw);
            let line = line.trim_end_matches(['\n', '\r']);
            if line.is_empty() {
                if !data.is_empty() || id.is_some() {
                    if let Some(i) = id.take() {
                        *last_id = Some(i);
                    }
                    if (event.is_empty() || event == "message") && !data.is_empty() {
                        got = true;
                        match serde_json::from_str::<Value>(&data.join("\n")) {
                            Ok(v) => deliver(inner, v).await,
                            Err(e) => eprint_remote(&format!("Failed to parse SSE message: {e}")),
                        }
                    }
                }
                event.clear();
                data.clear();
            } else if line.starts_with(':') {
            } else {
                let (f, v) = line.split_once(':').unwrap_or((line, ""));
                let v = v.strip_prefix(' ').unwrap_or(v);
                match f {
                    "event" => event = v.to_string(),
                    "data" => data.push(v.to_string()),
                    "id" => id = Some(v.to_string()),
                    _ => {}
                }
            }
        }
    }
    Ok(got)
}

/// GET SSE stream with reconnection (Last-Event-ID, exponential backoff).
/// `existing`: a POST SSE stream that was cut and should be resumed (no initial delay skipping).
async fn sse_loop(inner: Shared, mut last_id: Option<String>, delay_first: bool) {
    let mut attempts: u32 = 0;
    let mut first = !delay_first;
    loop {
        if !first {
            if attempts >= MAX_RETRIES {
                eprint_remote(&format!("Maximum reconnection attempts ({MAX_RETRIES}) exceeded."));
                return;
            }
            let d = (1000.0f64 * 1.5f64.powi(attempts as i32)).min(30000.0);
            tokio::time::sleep(Duration::from_millis(d as u64)).await;
        }
        first = false;
        let mut rb = common_headers(&inner, inner.client.get(&inner.url)).header(header::ACCEPT, "text/event-stream");
        if let Some(l) = &last_id {
            rb = rb.header("last-event-id", l.clone());
        }
        match rb.send().await {
            Ok(resp) if resp.status() == StatusCode::METHOD_NOT_ALLOWED => return,
            Ok(resp) if resp.status().is_success() => match consume_sse(&inner, resp, &mut last_id).await {
                Ok(got) => attempts = if got { 0 } else { attempts + 1 },
                Err(e) => {
                    eprint_remote(&format!("SSE stream disconnected: {e}"));
                    attempts += 1;
                }
            },
            Ok(resp) => {
                eprint_remote(&format!("Failed to open SSE stream: {}", resp.status()));
                if resp.status().is_client_error() && resp.status() != StatusCode::REQUEST_TIMEOUT {
                    return;
                }
                attempts += 1;
            }
            Err(e) => {
                eprint_remote(&format!("Failed to open SSE stream: {e}"));
                attempts += 1;
            }
        }
    }
}

fn start_get_stream(inner: &Shared) {
    {
        let mut g = inner.get_started.lock().unwrap();
        if *g {
            return;
        }
        *g = true;
    }
    tokio::spawn(sse_loop(inner.clone(), None, false));
}

async fn post(inner: &Shared, msg: &Value) -> Result<(), String> {
    let rb = common_headers(inner, inner.client.post(&inner.url))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::ACCEPT, "application/json, text/event-stream")
        .body(serde_json::to_vec(msg).map_err(|e| e.to_string())?);
    let resp = rb.send().await.map_err(|e| e.to_string())?;
    if let Some(s) = resp.headers().get("mcp-session-id").and_then(|v| v.to_str().ok()) {
        *inner.session.lock().unwrap() = Some(s.to_string());
    }
    let status = resp.status();
    if !status.is_success() {
        let text = resp.text().await.unwrap_or_else(|_| "null".into());
        return Err(format!("Error POSTing to endpoint (HTTP {}): {}", status.as_u16(), text));
    }
    let is_init_notif = msg.get("method").and_then(|m| m.as_str()) == Some("notifications/initialized");
    if status == StatusCode::ACCEPTED {
        if is_init_notif {
            start_get_stream(inner);
        }
        return Ok(());
    }
    let has_id = msg.get("id").is_some() && msg.get("method").is_some();
    let ct = resp.headers().get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
    if ct.contains("text/event-stream") {
        let mut last_id = None;
        if let Err(e) = consume_sse(inner, resp, &mut last_id).await {
            if last_id.is_some() && has_id {
                eprint_remote(&format!("SSE stream disconnected: {e}"));
                sse_loop(inner.clone(), last_id, true).await;
            } else {
                return Err(e);
            }
        }
        Ok(())
    } else if ct.contains("application/json") {
        let v: Value = resp.json().await.map_err(|e| e.to_string())?;
        match v {
            Value::Array(a) => {
                for m in a {
                    deliver(inner, m).await;
                }
            }
            m => deliver(inner, m).await,
        }
        Ok(())
    } else {
        let _ = resp.bytes().await;
        Err(format!("Unexpected content type: {ct}"))
    }
}

#[tokio::main]
async fn main() {
    let url = std::env::args()
        .nth(1)
        .or_else(|| std::env::var("TERMCLAW_MCP_URL").ok())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "http://127.0.0.1:47900/mcp".to_string());
    let token = match std::env::var("TERMCLAW_MCP_TOKEN") {
        Ok(t) if !t.is_empty() => t,
        _ => {
            eprintln!("TERMCLAW_MCP_TOKEN is not set. Create a token in TermClaw → MCP.");
            std::process::exit(1);
        }
    };
    let sender = std::env::var("TERMCLAW_MCP_SENDER").ok().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let inner: Shared = Arc::new(Inner {
        client: Client::new(),
        url,
        token,
        sender,
        session: StdMutex::new(None),
        proto: StdMutex::new(None),
        out: Mutex::new(tokio::io::stdout()),
        get_started: StdMutex::new(false),
    });

    let mut lines = BufReader::new(tokio::io::stdin()).lines();
    let mut tasks = JoinSet::new();
    while let Ok(Some(line)) = lines.next_line().await {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("stdio error: {e}");
                continue;
            }
        };
        let inner = inner.clone();
        tasks.spawn(async move {
            if let Err(e) = post(&inner, &msg).await {
                if let Some(id) = msg.get("id") {
                    let err = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":format!("Bridge: {e}")}});
                    write_msg(&inner, &err).await;
                }
            }
        });
    }
    // stdin closed: let in-flight requests finish, then terminate the session (best effort).
    while tasks.join_next().await.is_some() {}
    if inner.session.lock().unwrap().is_some() {
        let rb = common_headers(&inner, inner.client.delete(&inner.url)).timeout(Duration::from_secs(5));
        let _ = rb.send().await;
    }
    std::process::exit(0);
}

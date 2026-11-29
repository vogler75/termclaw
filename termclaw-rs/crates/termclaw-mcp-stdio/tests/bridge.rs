use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Method, StatusCode},
    response::Response,
    routing::any,
    Router,
};
use serde_json::{json, Value};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;

#[derive(Default)]
struct Seen {
    deleted: bool,
    list_proto: Option<String>,
    call_session: Option<String>,
}

async fn handler(State(seen): State<Arc<Mutex<Seen>>>, method: Method, headers: HeaderMap, body: String) -> Response {
    let h = |n: &str| headers.get(n).and_then(|v| v.to_str().ok()).map(String::from);
    if h("authorization").as_deref() != Some("Bearer sekret") {
        return Response::builder().status(401).body(Body::from("nope")).unwrap();
    }
    match method {
        Method::DELETE => {
            seen.lock().unwrap().deleted = true;
            Response::new(Body::empty())
        }
        Method::GET => {
            let s = futures::stream::once(async {
                Ok::<_, std::io::Error>(bytes_from("id: 1\ndata: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/ping\"}\n\n"))
            })
            .chain(futures::stream::pending());
            Response::builder().header("content-type", "text/event-stream").body(Body::from_stream(s)).unwrap()
        }
        Method::POST => {
            let v: Value = serde_json::from_str(&body).unwrap();
            let m = v.get("method").and_then(|m| m.as_str()).unwrap_or("");
            match m {
                "initialize" => Response::builder()
                    .header("content-type", "application/json")
                    .header("mcp-session-id", "sess-1")
                    .body(Body::from(json!({"jsonrpc":"2.0","id":v["id"],"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"m","version":"1"}}}).to_string()))
                    .unwrap(),
                "tools/list" => {
                    seen.lock().unwrap().list_proto = h("mcp-protocol-version");
                    Response::builder()
                        .header("content-type", "application/json")
                        .body(Body::from(json!({"jsonrpc":"2.0","id":v["id"],"result":{"tools":[]}}).to_string()))
                        .unwrap()
                }
                "tools/call" => {
                    seen.lock().unwrap().call_session = h("mcp-session-id");
                    let ev = format!("id: 5\ndata: {}\n\n", json!({"jsonrpc":"2.0","id":v["id"],"result":{"content":[]}}));
                    Response::builder().header("content-type", "text/event-stream").body(Body::from(ev)).unwrap()
                }
                "boom" => Response::builder().status(StatusCode::INTERNAL_SERVER_ERROR).body(Body::from("kaput")).unwrap(),
                _ => Response::builder().status(202).body(Body::empty()).unwrap(),
            }
        }
        _ => Response::builder().status(405).body(Body::empty()).unwrap(),
    }
}

use futures::StreamExt;
fn bytes_from(s: &str) -> axum::body::Bytes {
    axum::body::Bytes::from(s.to_string())
}

#[tokio::test]
async fn bridges_json_sse_and_notifications() {
    let seen = Arc::new(Mutex::new(Seen::default()));
    let app = Router::new().route("/mcp", any(handler)).with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let mut child = Command::new(env!("CARGO_BIN_EXE_termclaw-mcp-stdio"))
        .arg(format!("http://127.0.0.1:{port}/mcp"))
        .env("TERMCLAW_MCP_TOKEN", "sekret")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let mut out = BufReader::new(child.stdout.take().unwrap()).lines();

    async fn send(stdin: &mut tokio::process::ChildStdin, v: Value) {
        stdin.write_all(format!("{v}\n").as_bytes()).await.unwrap();
        stdin.flush().await.unwrap();
    }
    async fn recv(out: &mut tokio::io::Lines<BufReader<tokio::process::ChildStdout>>) -> Value {
        let l = tokio::time::timeout(Duration::from_secs(10), out.next_line()).await.unwrap().unwrap().unwrap();
        serde_json::from_str(&l).unwrap()
    }

    send(&mut stdin, json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{}})).await;
    let r = recv(&mut out).await;
    assert_eq!(r["id"], 1);
    assert_eq!(r["result"]["protocolVersion"], "2025-03-26");
    send(&mut stdin, json!({"jsonrpc":"2.0","method":"notifications/initialized"})).await;
    // GET stream pushes a notification
    let n = recv(&mut out).await;
    assert_eq!(n["method"], "notifications/ping");
    send(&mut stdin, json!({"jsonrpc":"2.0","id":2,"method":"tools/list"})).await;
    assert_eq!(recv(&mut out).await["result"]["tools"], json!([]));
    send(&mut stdin, json!({"jsonrpc":"2.0","id":3,"method":"tools/call"})).await;
    let r = recv(&mut out).await;
    assert_eq!(r["id"], 3);
    send(&mut stdin, json!({"jsonrpc":"2.0","id":4,"method":"boom"})).await;
    let r = recv(&mut out).await;
    assert_eq!(r["id"], 4);
    assert_eq!(r["error"]["code"], -32000);
    assert!(r["error"]["message"].as_str().unwrap().starts_with("Bridge: Error POSTing to endpoint (HTTP 500): kaput"));

    drop(stdin);
    let status = tokio::time::timeout(Duration::from_secs(10), child.wait()).await.unwrap().unwrap();
    assert!(status.success());
    let s = seen.lock().unwrap();
    assert!(s.deleted);
    assert_eq!(s.list_proto.as_deref(), Some("2025-03-26"));
    assert_eq!(s.call_session.as_deref(), Some("sess-1"));
}

#[test]
fn missing_token_exits_1() {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_termclaw-mcp-stdio"))
        .env_remove("TERMCLAW_MCP_TOKEN")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8_lossy(&out.stderr), "TERMCLAW_MCP_TOKEN is not set. Create a token in TermClaw → MCP.\n");
}

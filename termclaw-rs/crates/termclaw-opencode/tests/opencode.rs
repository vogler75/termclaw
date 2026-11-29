use serde_json::{json, Value};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termclaw_opencode::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

// ---- Pure helpers (ported from test/unit.test.js) ----

#[test]
fn messages_are_simplified_oldest_first() {
    let msgs = json!([
        { "id": "m3", "type": "idle", "time": { "created": 3 }, "outcome": "succeeded" },
        { "id": "m2", "type": "assistant", "time": { "created": 2, "completed": 3 }, "content": [
            { "type": "reasoning", "text": "hmm" }, { "type": "text", "text": "Blue." },
            { "type": "tool", "name": "termclaw_read_output", "state": { "status": "completed", "input": {}, "content": [{ "type": "text", "text": "ok" }] } }
        ] },
        { "id": "m1", "type": "user", "time": { "created": 1 }, "text": "Sky?" }
    ]);
    let s = simplify_messages(&msgs);
    let roles: Vec<&str> = s.iter().map(|m| m["role"].as_str().unwrap()).collect();
    assert_eq!(roles, ["user", "assistant", "idle"]);
    assert_eq!(s[1]["text"], "Blue.");
    assert_eq!(s[1]["tools"][0]["result"], "ok");
    assert_eq!(s[1]["done"], true);
    assert!(messages_to_text(&s, 20).contains("[user] Sky?\n\n[assistant] Blue."));
    assert!(messages_to_text(&s, 20).ends_with("(tool termclaw_read_output: completed)"));
}

#[test]
fn v2_simplify_keeps_reasoning_diffs_compaction_and_compute_usage() {
    let raw = json!([
        {
            "id": "m2", "type": "assistant", "time": { "created": 200, "completed": 250 }, "cost": 0.015,
            "tokens": { "input": 2000, "output": 300, "reasoning": 400, "cache": { "read": 5000, "write": 100 } },
            "content": [
                { "type": "reasoning", "text": "Check the handler first." },
                { "type": "tool", "id": "c1", "name": "edit", "time": { "created": 205, "ran": 210, "completed": 230 },
                  "state": { "status": "completed", "input": { "filePath": "src/a.js" },
                             "metadata": { "diff": "@@ -1 +1 @@\n-old\n+new\n" }, "content": [{ "text": "Edited src/a.js" }] } },
                { "type": "text", "text": "Done." }
            ]
        },
        { "id": "m1", "type": "user", "text": "Fix a.js", "time": { "created": 100 } },
        { "id": "m3", "type": "compaction", "status": "completed", "summary": "Earlier turns summarized.", "time": { "created": 300 } }
    ]);
    let simple = simplify_messages(&raw);
    let ids: Vec<&str> = simple.iter().map(|m| m["id"].as_str().unwrap()).collect();
    assert_eq!(ids, ["m1", "m2", "m3"]);
    assert_eq!(simple[1]["thought"], "Check the handler first.");
    assert_eq!(simple[1]["tools"][0]["diffs"][0]["path"], "src/a.js");
    assert!(simple[1]["tools"][0]["diffs"][0]["unified"].as_str().unwrap().contains("+new"));
    assert_eq!(simple[1]["tools"][0]["startedAt"], 210);
    assert_eq!(simple[1]["tools"][0]["completedAt"], 230);
    assert_eq!(simple[1]["tokens"]["total"], 7800);
    assert_eq!(simple[1]["cost"], 0.015);
    assert_eq!(simple[2]["compaction"], true);
    assert_eq!(simple[2]["text"], "Context compacted:\nEarlier turns summarized.");

    let usage = compute_usage(&raw, &Value::Null, 200000.0).unwrap();
    assert_eq!(
        usage,
        json!({
            "used": 7800, "size": 200000, "inputTokens": 2000, "outputTokens": 300, "reasoningTokens": 400,
            "cacheReadTokens": 5000, "cacheWriteTokens": 100, "totalTokens": 7800, "turns": 1,
            "cost": { "amount": 0.015, "currency": "USD" }
        })
    );
}

#[test]
fn normalize_tokens_and_usage_fallbacks() {
    assert!(normalize_tokens(&Value::Null).is_none());
    assert!(normalize_tokens(&json!(5)).is_none());
    assert_eq!(
        normalize_tokens_value(&json!({ "input": "10", "output": 5, "cacheRead": 2, "total": 0 })),
        json!({ "input": 10, "output": 5, "reasoning": 0, "cacheRead": 2, "cacheWrite": 0, "total": 17 })
    );
    assert!(compute_usage(&json!([]), &Value::Null, 0.0).is_none());
    let u = compute_usage(&json!([]), &json!({ "tokens": { "input": 100, "output": 20, "cache": { "read": 30 } }, "cost": 1.5 }), 0.0).unwrap();
    assert_eq!(u["used"], 130);
    assert_eq!(u["totalTokens"], 150);
    assert_eq!(u["turns"], 0);
    assert_eq!(u["cost"]["amount"], 1.5);
}

#[test]
fn simplify_tool_errors_shell_and_running() {
    let raw = json!([
        { "id": "a", "type": "assistant", "time": { "created": 1 }, "error": { "message": "boom" }, "content": [
            { "type": "tool", "id": "t1", "name": "bash", "state": { "status": "error", "error": { "code": 1 } } },
            { "type": "tool", "id": "t2", "name": "bash", "state": { "status": "running", "metadata": { "output": "partial" } } }
        ] },
        { "id": "s", "type": "shell", "command": "ls", "output": { "output": "a\nb" }, "time": { "created": 2 } },
        { "id": "c", "type": "compaction", "status": "running", "time": { "created": 3 } }
    ]);
    let s = simplify_messages(&raw);
    assert_eq!(s[0]["error"], "boom");
    assert_eq!(s[0]["done"], false);
    assert_eq!(s[0]["tools"][0]["result"], "{\"code\":1}");
    assert_eq!(s[0]["tools"][1]["result"], "partial");
    assert!(s[0]["tools"][0].get("startedAt").is_none());
    assert_eq!(s[1]["text"], "$ ls\na\nb");
    assert_eq!(s[2]["text"], "Compacting context…");
    assert_eq!(s[2]["done"], false);
}

#[test]
fn sse_parser_and_uri_encoding() {
    let mut buf = b"event: x\ndata: {\"a\":1}\n\n: comment\n\ndata: {\"b\":\ndata: 2}\n\ndata: partial".to_vec();
    assert_eq!(take_sse_data(&mut buf), vec!["{\"a\":1}".to_string(), "{\"b\":\n2}".to_string()]);
    assert_eq!(buf, b"data: partial");
    assert_eq!(encode_uri_component("a b/c?ä"), "a%20b%2Fc%3F%C3%A4");
    assert_eq!(encode_uri_component("termclaw-start_(x)!*'~."), "termclaw-start_(x)!*'~.");
}

#[test]
fn free_port_and_candidates() {
    assert!(free_port().unwrap() > 0);
    let c = opencode_candidates(Some("/x/opencode"));
    assert_eq!(c.first().unwrap(), "/x/opencode");
    assert_eq!(c.last().unwrap(), "opencode");
    assert_eq!(opencode_candidates(Some(""))[0], opencode_candidates(None)[0]);
}

// ---- Mock HTTP/SSE server ----

type Seen = Arc<Mutex<Vec<(String, String, String, String)>>>; // method, path, auth, body

async fn mock_server() -> (String, Seen) {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", l.local_addr().unwrap());
    let seen: Seen = Arc::default();
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let seen = seen2.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let head_end = loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        return;
                    }
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break i;
                    }
                };
                let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
                let mut lines = head.split("\r\n");
                let mut rl = lines.next().unwrap().split(' ');
                let (method, path) = (rl.next().unwrap().to_string(), rl.next().unwrap().to_string());
                let mut auth = String::new();
                let mut len = 0usize;
                for l in lines {
                    let (k, v) = l.split_once(':').unwrap();
                    match k.to_ascii_lowercase().as_str() {
                        "authorization" => auth = v.trim().into(),
                        "content-length" => len = v.trim().parse().unwrap(),
                        _ => {}
                    }
                }
                let mut body = buf[head_end + 4..].to_vec();
                while body.len() < len {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                seen.lock().unwrap().push((method.clone(), path.clone(), auth.clone(), String::from_utf8_lossy(&body).into()));
                if path == "/api/event" {
                    let _ = sock.write_all(b"HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\nconnection: close\r\n\r\n").await;
                    let _ = sock.write_all(b"data: {\"type\":\"session.text.delta\",").await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = sock.write_all(b"\"data\":{\"delta\":\"hi \xc3").await;
                    tokio::time::sleep(Duration::from_millis(20)).await;
                    let _ = sock.write_all(b"\xa4\"}}\n\ndata: not json\n\n").await;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                    return;
                }
                let (status, resp) = match (method.as_str(), path.as_str()) {
                    ("GET", "/api/info") => (200, json!({ "version": "2.0.0" }).to_string()),
                    ("POST", "/api/session") => (200, json!({ "data": { "id": "ses_1" } }).to_string()),
                    ("GET", "/api/model") => (200, json!({ "data": [
                        { "providerID": "anthropic", "id": "claude", "name": "Claude", "variants": [{ "id": "high" }], "limit": { "context": 200000 } },
                        { "providerID": "x", "modelID": "old", "status": "deprecated" },
                        { "providerID": "y", "modelID": "m", "context_length": 1000 },
                        { "providerID": "z", "id": "off", "enabled": false }
                    ] }).to_string()),
                    ("GET", "/api/skill") => (200, json!({ "data": [{ "id": "s1", "name": "S" }] }).to_string()),
                    ("GET", "/api/agent") => (200, json!({}).to_string()),
                    ("POST", p) if p.ends_with("/interrupt") => (200, String::new()),
                    ("GET", "/api/fail") => (500, "x".repeat(400)),
                    _ => (200, json!({ "ok": true }).to_string()),
                };
                let reason = if status == 200 { "OK" } else { "Internal Server Error" };
                let out = format!("HTTP/1.1 {status} {reason}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp}", resp.len());
                let _ = sock.write_all(out.as_bytes()).await;
            });
        }
    });
    (url, seen)
}

#[tokio::test]
async fn client_against_mock_server() {
    let (url, seen) = mock_server().await;
    let c = OpenCodeClient::new(&url, "pw");
    assert!(!c.url().ends_with('/'));
    assert_eq!(c.wait_ready(5000, || true).await.unwrap()["version"], "2.0.0");
    assert_eq!(c.create_session(Some("/tmp/x")).await.unwrap()["id"], "ses_1");
    let models = c.list_models().await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(models[0], json!({ "providerID": "anthropic", "id": "claude", "name": "Claude", "variants": ["high"], "contextLimit": 200000 }));
    assert_eq!(models[1], json!({ "providerID": "y", "id": "m", "variants": [], "contextLimit": 1000 }));
    assert_eq!(c.skills().await.unwrap(), vec![json!({ "id": "s1", "name": "S", "description": "" })]);
    assert_eq!(c.agents().await.unwrap(), json!([]));
    assert_eq!(c.interrupt("ses_1").await.unwrap(), Value::Null);
    c.set_model("ses_1", &json!("openrouter/meta/llama"), Some("high")).await.unwrap();
    c.set_instructions("ses_1", "termclaw start", "be nice").await.unwrap();
    c.reply_permission("ses_1", "per/1", "once", None).await.unwrap();
    c.prompt("ses_1", "hello", &["sk".into()]).await.unwrap();
    let err = c.api("GET", "/api/fail", None).await.unwrap_err();
    assert_eq!(err, format!("OpenCode GET /api/fail: 500 {}", "x".repeat(300)));

    let s = seen.lock().unwrap().clone();
    assert!(s.iter().all(|r| r.2 == "Basic b3BlbmNvZGU6cHc=")); // opencode:pw
    let find = |p: &str| s.iter().find(|r| r.1 == p).unwrap().clone();
    assert_eq!(serde_json::from_str::<Value>(&find("/api/session").3).unwrap(), json!({ "location": { "directory": "/tmp/x" } }));
    assert_eq!(
        serde_json::from_str::<Value>(&find("/api/session/ses_1/model").3).unwrap(),
        json!({ "model": { "providerID": "openrouter", "id": "meta/llama", "variant": "high" } })
    );
    assert_eq!(find("/api/experimental/session/ses_1/instructions/entries/termclaw%20start").3, r#"{"value":"be nice"}"#);
    assert_eq!(find("/api/session/ses_1/permission/per%2F1/reply").3, r#"{"reply":"once"}"#);
    assert_eq!(find("/api/session/ses_1/prompt").3, r#"{"text":"hello","skills":[{"id":"sk"}]}"#);
    assert_eq!(find("/api/session/ses_1/interrupt").3, "");
}

#[tokio::test]
async fn event_stream_emits_events_and_closes() {
    let (url, _) = mock_server().await;
    let c = OpenCodeClient::new(&url, "pw");
    let got: Arc<Mutex<Vec<String>>> = Arc::default();
    let g = got.clone();
    c.on(move |ev| {
        g.lock().unwrap().push(match ev {
            ClientEvent::Connected => "connected".into(),
            ClientEvent::Event(v) => v["data"]["delta"].as_str().unwrap_or("").to_string(),
            ClientEvent::StreamError(e) => format!("error {e}"),
        })
    });
    let mut rx = c.subscribe();
    let h = c.spawn_event_stream();
    assert!(matches!(rx.recv().await.unwrap(), ClientEvent::Connected));
    match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap() {
        ClientEvent::Event(v) => assert_eq!(v["type"], "session.text.delta"),
        other => panic!("unexpected {other:?}"),
    }
    assert_eq!(*got.lock().unwrap(), vec!["connected".to_string(), "hi ä".to_string()]);
    c.close();
    tokio::time::timeout(Duration::from_secs(2), h).await.expect("stream stops on close").unwrap();
}

#[tokio::test]
async fn wait_ready_reports_unreachable_and_dead_process() {
    let port = free_port().unwrap();
    let c = OpenCodeClient::new(&format!("http://127.0.0.1:{port}"), "pw");
    assert_eq!(c.wait_ready(5000, || false).await.unwrap_err(), "OpenCode process exited");
    let e = c.wait_ready(500, || true).await.unwrap_err();
    assert!(e.starts_with("OpenCode server not reachable: "), "{e}");
}

#[tokio::test]
async fn local_server_errors() {
    let dir = tempfile::tempdir().unwrap();
    let s = LocalOpenCodeServer::new(None, dir.path());
    assert_eq!(s.start().await.unwrap_err(), "OpenCode binary not found. Set its path in Settings.");
    assert!(s.password().len() >= 32);

    let s = LocalOpenCodeServer::new(Some("/nonexistent/opencode-bin".into()), dir.path().join("cwd"));
    assert_eq!(s.start().await.unwrap_err(), "OpenCode process exited");
    assert!(dir.path().join("cwd").is_dir());
    assert!(!s.log().is_empty());
    s.stop();
}

#[cfg(unix)]
#[tokio::test]
async fn local_server_exit_event_and_find_opencode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake-opencode");
    std::fs::write(&bin, "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 2.0.0; exit 0; fi\necho starting; exit 3\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let b = bin.to_string_lossy().to_string();
    assert_eq!(find_opencode(Some(&b)), Some(b.clone()));

    let s = LocalOpenCodeServer::new(Some(b), dir.path());
    let mut rx = s.subscribe();
    assert_eq!(s.start().await.unwrap_err(), "OpenCode process exited");
    let ServerEvent::Exit(code) = rx.recv().await.unwrap();
    assert_eq!(code, Some(3));
    assert!(!s.is_running());
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(s.log().contains("starting"));
}

#[cfg(unix)]
#[tokio::test]
async fn local_server_stop_kills_process() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let bin = dir.path().join("fake-opencode");
    // The process stays alive without serving HTTP, so stop() must kill it and end start() with an exit error.
    std::fs::write(&bin, "#!/bin/sh\nexec sleep 30\n").unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
    let s = LocalOpenCodeServer::new(Some(bin.to_string_lossy().into()), dir.path());
    let mut rx = s.subscribe();
    let s2 = s.clone();
    let start = tokio::spawn(async move { s2.start().await });
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(s.is_running());
    s.stop();
    let ServerEvent::Exit(code) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await.unwrap().unwrap();
    assert_eq!(code, None);
    assert_eq!(start.await.unwrap().unwrap_err(), "OpenCode process exited");
}

#[tokio::test]
async fn detect_opencode_api_is_registered() {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    let dir = tempfile::tempdir().unwrap();
    let core = termclaw_core::core::Core::new(
        dir.path().to_path_buf(),
        Arc::new(termclaw_core::platform::HeadlessPlatform::default()),
        termclaw_core::core::CliOptions::default(),
        &[termclaw_opencode::register],
    );
    let r = termclaw_core::api::dispatch(&core, "detectOpencode", vec![]).await.unwrap();
    assert!(r.is_null() || r.is_string());
}

#[tokio::test]
async fn wait_ready_falls_back_to_global_health() {
    // OpenCode 1.18+: `/api/info` serves the web UI (HTML), `/global/health` answers JSON.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            tokio::spawn(async move {
                let mut buf = vec![0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                let req = String::from_utf8_lossy(&buf[..n]).to_string();
                let (ct, body) = if req.starts_with("GET /global/health ") {
                    ("application/json", r#"{"healthy":true,"version":"1.18.32"}"#)
                } else {
                    ("text/html", "<!doctype html><html></html>")
                };
                let out = format!("HTTP/1.1 200 OK\r\ncontent-type: {ct}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len());
                let _ = sock.write_all(out.as_bytes()).await;
            });
        }
    });
    let c = OpenCodeClient::new(&url, "pw");
    assert_eq!(c.wait_ready(5000, || true).await.unwrap()["version"], "1.18.32");
}

#[tokio::test]
async fn prompt_switches_to_nested_body_for_new_servers() {
    // OpenCode 1.18+ rejects `{ text }` and wants `{ prompt: { text } }`.
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", l.local_addr().unwrap());
    let seen: Arc<Mutex<Vec<String>>> = Arc::default();
    let seen2 = seen.clone();
    tokio::spawn(async move {
        loop {
            let Ok((mut sock, _)) = l.accept().await else { return };
            let seen = seen2.clone();
            tokio::spawn(async move {
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                // read until the JSON body is complete (ends with '}')
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 { break; }
                    buf.extend_from_slice(&tmp[..n]);
                    let s = String::from_utf8_lossy(&buf);
                    if let Some(i) = s.find("\r\n\r\n") { if s[i..].trim_end().ends_with('}') { break; } }
                }
                let req = String::from_utf8_lossy(&buf).to_string();
                let body = req.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                seen.lock().unwrap().push(body.clone());
                let (status, resp) = if body.contains("\"prompt\"") {
                    ("200 OK", r#"{"data":{}}"#.to_string())
                } else {
                    ("400 Bad Request", r#"{"_tag":"InvalidRequestError","message":"Missing key\n  at [\"prompt\"]"}"#.to_string())
                };
                let out = format!("HTTP/1.1 {status}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{resp}", resp.len());
                let _ = sock.write_all(out.as_bytes()).await;
            });
        }
    });
    let c = OpenCodeClient::new(&url, "pw");
    c.prompt("ses_1", "hi", &["sk".into()]).await.unwrap();
    c.prompt("ses_1", "again", &[]).await.unwrap();
    let s = seen.lock().unwrap().clone();
    assert_eq!(s, vec![
        r#"{"text":"hi","skills":[{"id":"sk"}]}"#.to_string(),
        r#"{"prompt":{"text":"hi"}}"#.to_string(),
        r#"{"prompt":{"text":"again"}}"#.to_string(),
    ]);
}

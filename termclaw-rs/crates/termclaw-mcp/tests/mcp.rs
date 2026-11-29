//! The MCP endpoint over a real listener: auth, initialize, tools/list, tools/call, resources.
use serde_json::{json, Value};
use std::sync::Arc;
use termclaw_core::api::dispatch;
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::platform::HeadlessPlatform;

fn setup() -> (tempfile::TempDir, Arc<Core>) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    std::env::set_var("TERMCLAW_NO_DESKTOP_NOTIFICATIONS", "1");
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[termclaw_mcp::register]);
    {
        let mut st = core.store();
        st.data["settings"]["mcp"]["enabled"] = json!(true);
        st.data["settings"]["mcp"]["port"] = json!(0);
        st.data["settings"]["mcp"]["bind"] = json!("127.0.0.1");
    }
    (dir, core)
}

/// Parses the `data:` lines of an SSE body into JSON messages.
fn sse_messages(body: &str) -> Vec<Value> {
    body.lines().filter_map(|l| l.strip_prefix("data: ")).map(|d| serde_json::from_str(d).unwrap()).collect()
}

async fn rpc(c: &reqwest::Client, url: &str, token: &str, sid: Option<&str>, msg: Value) -> (u16, Option<String>, Vec<Value>) {
    let mut r = c
        .post(url)
        .bearer_auth(token)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(msg.to_string());
    if let Some(sid) = sid {
        r = r.header("mcp-session-id", sid);
    }
    let resp = r.send().await.unwrap();
    let status = resp.status().as_u16();
    let sid = resp.headers().get("mcp-session-id").map(|v| v.to_str().unwrap().to_string());
    let body = resp.text().await.unwrap();
    (status, sid, sse_messages(&body))
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_endpoint() {
    let (_dir, core) = setup();
    let st = termclaw_mcp::start(&core);
    assert_eq!(st["running"], json!(true), "{st}");
    assert!(st["error"].is_null());
    assert_eq!(termclaw_mcp::status(&core), st);
    let url = st["url"].as_str().unwrap().to_string();
    assert!(url.starts_with("http://127.0.0.1:") && url.ends_with("/mcp") && !url.contains(":0/"), "{url}");
    assert_eq!(termclaw_mcp::local_url(&core), url);
    let c = reqwest::Client::new();

    // Without a token: 401 with a Bearer challenge.
    let r = c.post(&url).body("{}").send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401);
    assert!(r.headers()["www-authenticate"].to_str().unwrap().starts_with("Bearer"));
    let r = c.post(&url).bearer_auth("termclaw_wrong").body("{}").send().await.unwrap();
    assert_eq!(r.status().as_u16(), 401);

    let t = dispatch(&core, "createToken", vec![json!({"name": "t"})]).await.unwrap();
    let secret = t["secret"].as_str().unwrap().to_string();
    assert!(secret.starts_with("termclaw_"));
    assert_eq!(t["name"], "t");
    assert!(t.get("hash").is_none());
    let listed = dispatch(&core, "listTokens", vec![]).await.unwrap();
    assert_eq!(listed.as_array().unwrap().len(), 1);
    assert!(listed[0].get("hash").is_none() && listed[0].get("secret").is_none());

    // Non-initialize request without a session.
    let (status, _, _) = rpc(&c, &url, &secret, None, json!({"jsonrpc": "2.0", "id": 1, "method": "tools/list"})).await;
    assert_eq!(status, 400);

    let init = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
        "protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}});
    let (status, sid, msgs) = rpc(&c, &url, &secret, None, init.clone()).await;
    assert_eq!(status, 200);
    let sid = sid.expect("session id");
    assert_eq!(msgs[0]["id"], 1);
    assert_eq!(msgs[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(msgs[0]["result"]["serverInfo"]["name"], "termclaw");
    assert_eq!(msgs[0]["result"]["capabilities"]["resources"]["subscribe"], true);

    // Second initialize on the session is rejected; notifications get 202.
    let (status, _, _) = rpc(&c, &url, &secret, Some(&sid), init).await;
    assert_eq!(status, 400);
    let (status, _, _) = rpc(&c, &url, &secret, Some(&sid), json!({"jsonrpc": "2.0", "method": "notifications/initialized"})).await;
    assert_eq!(status, 202);

    let (_, _, msgs) = rpc(&c, &url, &secret, Some(&sid), json!({"jsonrpc": "2.0", "id": 2, "method": "tools/list"})).await;
    let names: Vec<&str> = msgs[0]["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(names.len(), 12);
    assert!(names.contains(&"list_sessions") && names.contains(&"send_to_session"));

    let (_, _, msgs) = rpc(
        &c,
        &url,
        &secret,
        Some(&sid),
        json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "list_sessions", "arguments": {}}}),
    )
    .await;
    assert_eq!(msgs[0]["result"], json!({"content": [{"type": "text", "text": "[]"}]}));

    // Argument validation is a tool error result.
    let (_, _, msgs) = rpc(
        &c,
        &url,
        &secret,
        Some(&sid),
        json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "read_output", "arguments": {}}}),
    )
    .await;
    assert_eq!(msgs[0]["result"]["isError"], true);
    assert_eq!(
        msgs[0]["result"]["content"][0]["text"],
        "MCP error -32602: Input validation error: Invalid arguments for tool read_output: Invalid input: expected string, received undefined at session"
    );

    let (_, _, msgs) = rpc(&c, &url, &secret, Some(&sid), json!({"jsonrpc": "2.0", "id": 5, "method": "nope"})).await;
    assert_eq!(msgs[0]["error"], json!({"code": -32601, "message": "Method not found"}));
    let (_, _, msgs) = rpc(&c, &url, &secret, Some(&sid), json!({"jsonrpc": "2.0", "id": 6, "method": "resources/templates/list"})).await;
    assert_eq!(msgs[0]["result"]["resourceTemplates"][0]["name"], "session-status");

    // Audit: the tool call is logged with source "mcp".
    let audit = serde_json::to_string(&core.audit.list(100)).unwrap();
    assert!(audit.contains("list_sessions"), "{audit}");

    // Read-only tokens do not see write tools; a session of another token is forbidden.
    let ro = dispatch(&core, "createToken", vec![json!({"name": "ro", "readOnly": true})]).await.unwrap();
    let ro_secret = ro["secret"].as_str().unwrap().to_string();
    let (status, _, _) = rpc(&c, &url, &ro_secret, Some(&sid), json!({"jsonrpc": "2.0", "id": 1, "method": "ping"})).await;
    assert_eq!(status, 403);

    // Revoking drops the session and the token stops working.
    dispatch(&core, "revokeToken", vec![json!(t["id"])]).await.unwrap();
    let (status, _, _) = rpc(&c, &url, &secret, Some(&sid), json!({"jsonrpc": "2.0", "id": 7, "method": "ping"})).await;
    assert_eq!(status, 401);

    // Orchestrator tokens work from memory and are scoped.
    let (internal, _scope) = termclaw_mcp::create_internal_token(&core, "orch", Vec::<String>::new());
    let (status, sid2, _) = rpc(
        &c,
        &url,
        &internal,
        None,
        json!({"jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-11-25", "capabilities": {}, "clientInfo": {"name": "o", "version": "1"}}}),
    )
    .await;
    assert_eq!(status, 200);
    termclaw_mcp::drop_internal_token(&core, &internal);
    let (status, _, _) = rpc(&c, &url, &internal, sid2.as_deref(), json!({"jsonrpc": "2.0", "id": 2, "method": "ping"})).await;
    assert_eq!(status, 401);

    termclaw_mcp::stop(&core);
    assert_eq!(termclaw_mcp::status(&core)["running"], json!(false));
}

//! Port of test/acp.test.js: AcpSession against the fake ACP agent (test/fixtures/fake-acp-agent.js).
//! The JS tests inject a "fake" entry into ACP_AGENTS; ACP_AGENTS is static here, so every case runs
//! the fixture as the project's custom ACP command line. Skipped when node is not installed.
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};
use termclaw_agent::AcpSession;
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::platform::HeadlessPlatform;
use termclaw_core::sessions::{self, SessionRef};

fn node() -> Option<String> {
    let ok = std::process::Command::new("node").arg("--version").output().map(|o| o.status.success()).unwrap_or(false);
    ok.then(|| "node".to_string())
}

fn fixture() -> String {
    let p = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../../test/fixtures/fake-acp-agent.js");
    let s = p.canonicalize().unwrap().to_string_lossy().into_owned();
    s.strip_prefix(r"\\?\").unwrap_or(&s).to_string()
}

struct H {
    _dir: tempfile::TempDir,
    core: Arc<Core>,
    sess: SessionRef,
}

impl H {
    fn acp(&self) -> &AcpSession {
        self.sess.as_any().downcast_ref::<AcpSession>().unwrap()
    }
    fn status(&self) -> String {
        self.sess.base().status()
    }
    async fn send(&self, text: &str) {
        self.sess.clone().send(text.to_string(), true).await.unwrap();
    }
    async fn call(&self, method: &str, args: Vec<Value>) -> Result<Value, String> {
        let a = termclaw_core::api::Args(args);
        self.sess.clone().agent_call(method, a).expect("method").await
    }
}

impl Drop for H {
    fn drop(&mut self) {
        self.sess.close(false);
    }
}

fn harness(opts: Value) -> Option<H> {
    let node = node()?;
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    std::env::set_var("TERMCLAW_NO_DESKTOP_NOTIFICATIONS", "1");
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let core = Core::new(data, Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[termclaw_agent::register]);
    let p = core.store().save_project(&json!({
        "name": "p", "type": "local", "directory": std::env::temp_dir().to_string_lossy(),
        "acpCommands": { "custom": format!("\"{node}\" \"{}\"", fixture()) },
    }));
    let pid = p["id"].as_str().unwrap().to_string();
    let opts = termclaw_core::util::spread(&json!({ "kind": "acp", "acpAgent": "custom", "name": "custom", "command": "" }), &opts);
    let sess = sessions::manager(&core).open(&core, &pid, &opts).unwrap();
    Some(H { _dir: dir, core, sess })
}

async fn until(mut f: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("timeout");
}

async fn wait_ready(h: &H) {
    let end = Instant::now() + Duration::from_secs(20);
    while Instant::now() < end {
        let st = h.status();
        if st == "waiting" {
            return;
        }
        if st == "error" {
            panic!("session failed: {}", h.sess.info());
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("timeout waiting for ready; status={:?}, info={}", h.status(), h.sess.info());
}

fn messages(h: &H) -> Vec<Value> {
    h.acp().messages().as_array().cloned().unwrap_or_default()
}

#[test]
fn split_command_keeps_quoted_parts_together() {
    use termclaw_agent::split_command;
    assert_eq!(split_command("my-agent --acp"), vec!["my-agent", "--acp"]);
    assert_eq!(split_command(r#""C:\Program Files\x\agent.exe" acp --name 'a b'"#), vec![r"C:\Program Files\x\agent.exe", "acp", "--name", "a b"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn custom_agent_command_line_from_project_no_login_command() {
    let Some(h) = harness(json!({})) else { return };
    assert_eq!(h.acp().agent_def().name, "node");
    wait_ready(&h).await;
    h.send("hi").await;
    until(|| h.acp().last_assistant_text() == "Hello from fake/small").await;
    let e = h.acp().login_command().unwrap_err();
    assert!(e.contains("No login command"), "{e}");
    let _ = &h.core;
}

#[tokio::test(flavor = "multi_thread")]
async fn approval_policy_answers_permissions_and_usage_is_summed() {
    let Some(h) = harness(json!({ "approval": "reads" })) else { return };
    wait_ready(&h).await;
    h.send("hi").await;
    until(|| h.status() == "waiting" && h.acp().usage()["turns"] == 1).await;
    h.send("hi again").await;
    until(|| h.acp().usage()["turns"] == 2).await;
    let u = h.acp().usage();
    assert_eq!(
        json!({ "used": u["used"], "size": u["size"], "total": u["totalTokens"], "input": u["inputTokens"] }),
        json!({ "used": 1200, "size": 100000, "total": 2400, "input": 2000 })
    );
    let info = h.sess.info();
    assert_eq!(info["usage"]["cost"]["amount"], json!(0.01));
    assert_eq!(info["usage"]["thoughtTokens"], json!(300));
    assert_eq!(info["usage"]["cachedReadTokens"], json!(600));
    assert_eq!(info["title"], "Test conversation");
    let plan: Vec<(String, String)> = info["plan"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| (x["content"].as_str().unwrap().to_string(), x["status"].as_str().unwrap().to_string()))
        .collect();
    assert_eq!(plan, vec![("Inspect code".into(), "completed".into()), ("Reply to user".into(), "in_progress".into())]);
    assert!(messages(&h).iter().any(|m| m["thought"] == "Planning answer…"));

    // "reads": a read tool is approved automatically ...
    h.send("use a tool to read").await;
    until(|| {
        messages(&h)
            .iter()
            .any(|m| m["role"] == "system" && m["text"].as_str().is_some_and(|t| t.starts_with("Auto-approved (read-only): Read file")))
    })
    .await;
    until(|| h.status() == "waiting" && h.acp().permission_info().is_null()).await;
    // ... an edit tool still asks
    h.send("use a tool to write").await;
    until(|| !h.acp().permission_info().is_null()).await;
    assert_eq!(h.acp().permission_info()["kind"], "edit");
    assert_eq!(h.sess.info()["activity"]["phase"], "permission");
    // switching to "all" answers the pending request
    h.acp().set_approval(&json!("all"));
    until(|| h.acp().permission_info().is_null() && h.status() == "waiting").await;
    assert_eq!(h.sess.persist_extra()["approval"], "all");
    let write_tool = messages(&h)
        .iter()
        .flat_map(|m| m["tools"].as_array().cloned().unwrap_or_default())
        .find(|t| t["name"] == "Write file" && t["result"] == "written")
        .expect("write tool");
    assert_eq!(write_tool["locations"], json!([{ "path": "x.txt", "line": 12 }]));
    assert_eq!(write_tool["diffs"], json!([{ "path": "x.txt", "oldText": "old line\n", "newText": "new line\n" }]));
    until(|| h.sess.info()["activity"].is_null()).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn start_streamed_answer_models_commands_permission_close() {
    let Some(h) = harness(json!({})) else { return };
    wait_ready(&h).await;
    assert_eq!(h.acp().acp_session_id().as_deref(), Some("s1"));

    h.send("hi").await;
    assert_eq!(h.status(), "working");
    until(|| h.status() == "waiting" && !h.acp().last_assistant_text().is_empty()).await;
    assert_eq!(h.acp().last_assistant_text(), "Hello from fake/small");

    let lm = h.call("listModels", vec![]).await.unwrap();
    let values: Vec<&str> = lm["models"].as_array().unwrap().iter().map(|m| m["value"].as_str().unwrap()).collect();
    assert_eq!(values, vec!["fake/small", "fake/large"]);
    assert_eq!(lm["current"]["id"], "small");
    h.call("changeModel", vec![json!("fake"), json!("large")]).await.unwrap();
    h.send("again").await;
    until(|| h.acp().last_assistant_text() == "Hello from fake/large").await;

    let cmds = h.call("slashCommands", vec![]).await.unwrap();
    let names: Vec<&str> = cmds["commands"].as_array().unwrap().iter().map(|c| c["name"].as_str().unwrap()).collect();
    assert_eq!(names, vec!["review"]);
    assert_eq!(h.call("runSlash", vec![json!("/model")]).await.unwrap(), json!({ "handled": "ui", "name": "model" }));

    // Tool call -> permission request -> waiting until answered.
    h.send("use a tool").await;
    until(|| !h.acp().permission_info().is_null()).await;
    assert_eq!(h.status(), "waiting");
    let perm = h.acp().permission_info();
    let ids: Vec<&str> = perm["options"].as_array().unwrap().iter().map(|o| o["id"].as_str().unwrap()).collect();
    assert_eq!(ids, vec!["ok", "no"]);
    h.call("answerPermission", vec![json!("ok")]).await.unwrap();
    until(|| h.status() == "waiting" && h.acp().permission_info().is_null()).await;
    until(|| {
        messages(&h)
            .iter()
            .any(|m| m["tools"].as_array().is_some_and(|ts| ts.iter().any(|t| t["status"] == "completed" && t["result"] == "written")))
    })
    .await;

    let out = h.sess.read_output(20, None);
    let text = out["text"].as_str().unwrap();
    assert!(text.contains("[user] use a tool"), "{text}");
    assert!(text.contains("tool Write file: completed"), "{text}");
}

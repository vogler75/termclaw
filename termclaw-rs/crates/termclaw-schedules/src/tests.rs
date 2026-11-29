//! Port of test/schedules.test.js plus orchestrator tests.
use crate::cron::{describe_cron, next_run_expr, parse_cron};
use crate::orchestrators::{self, OrchClient};
use crate::schedules::{self, terminal_text, OrchPort, SessView, SessionPort};
use chrono::{Local, TimeZone};
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termclaw_coding_agents::target::RunOutput;
use termclaw_core::api::{self, ApiResult};
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::platform::HeadlessPlatform;
use termclaw_core::util::s;

/// Local time; month is 0-based as in JS `new Date(y, m, d, h, mi, s)`.
fn at(y: i32, m: u32, d: u32, h: u32, mi: u32, sec: u32) -> i64 {
    Local.with_ymd_and_hms(y, m + 1, d, h, mi, sec).single().unwrap().timestamp_millis()
}

fn next(expr: &str, from: i64) -> Option<i64> {
    next_run_expr(expr, from).unwrap()
}

#[test]
fn cron_next_run_common_shapes() {
    let from = at(2026, 10, 16, 7, 30, 20);
    assert_eq!(next("0 * * * *", from), Some(at(2026, 10, 16, 8, 0, 0)));
    assert_eq!(next("30 7 * * *", from), Some(at(2026, 10, 17, 7, 30, 0)));
    assert_eq!(next("31 7 * * *", from), Some(at(2026, 10, 16, 7, 31, 0)));
    assert_eq!(next("0 9 * * 1-5", at(2026, 10, 20, 10, 0, 0)), Some(at(2026, 10, 23, 9, 0, 0)));
    assert_eq!(next("15 8 * * 3,0", from), Some(at(2026, 10, 18, 8, 15, 0)));
    assert_eq!(next("0 6 * * 7", from), Some(at(2026, 10, 22, 6, 0, 0)));
    assert_eq!(next("*/15 * * * *", from), Some(at(2026, 10, 16, 7, 45, 0)));
    assert_eq!(next("0 0 1 1 *", from), Some(at(2027, 0, 1, 0, 0, 0)));
    assert_eq!(next("5/20 8-9 * * *", from), Some(at(2026, 10, 16, 8, 5, 0)));
}

#[test]
fn cron_dom_and_dow_match_either() {
    assert_eq!(next("0 0 1 * 1", at(2026, 10, 24, 12, 0, 0)), Some(at(2026, 10, 30, 0, 0, 0)));
    assert_eq!(next("0 0 1 * 1", at(2026, 10, 30, 12, 0, 0)), Some(at(2026, 11, 1, 0, 0, 0)));
}

#[test]
fn cron_errors_and_times_that_never_come() {
    assert!(parse_cron("* * * *").unwrap_err().contains("five fields"));
    assert!(parse_cron("61 * * * *").unwrap_err().contains("minute must be 0–59"));
    assert!(parse_cron("a * * * *").unwrap_err().contains("not a valid minute"));
    assert!(parse_cron("*/0 * * * *").unwrap_err().contains("step 0"));
    assert!(parse_cron("0 0 * * 8").unwrap_err().contains("day of week"));
    assert_eq!(next("0 0 31 2 *", at(2026, 0, 1, 0, 0, 0)), None);
}

#[test]
fn cron_description() {
    assert_eq!(describe_cron("5 * * * *"), "every hour at :05");
    assert_eq!(describe_cron("30 2 * * *"), "every day at 02:30");
    assert_eq!(describe_cron("0 9 * * 1-5"), "weekdays at 09:00");
    assert_eq!(describe_cron("0 9 * * 1,4"), "Mon, Thu at 09:00");
    assert_eq!(describe_cron("0 9 1 * *"), "0 9 1 * *");
    assert_eq!(describe_cron("*/10 * * * *"), "every 10 minutes");
}

#[test]
fn terminal_text_bracketed_or_joined() {
    assert_eq!(terminal_text(false, "one line"), "one line");
    assert_eq!(terminal_text(true, "a\nb"), "\x1b[200~a\rb\x1b[201~");
    assert_eq!(terminal_text(false, "a\n\n b \n"), "a b");
}

// ---- manager with fakes ----

#[derive(Clone)]
struct FakeSess {
    id: String,
    name: String,
    kind: String,
    status: String,
    sent: Vec<String>,
}

fn fake_session(name: &str, status: &str) -> FakeSess {
    FakeSess { id: format!("id-{name}"), name: name.into(), kind: "agent".into(), status: status.into(), sent: vec![] }
}

#[derive(Default)]
struct FakeSessions {
    all: Arc<Mutex<Vec<FakeSess>>>,
    opened: Mutex<Vec<Value>>,
}

impl FakeSessions {
    fn set_status(&self, id: &str, status: &str) {
        if let Some(x) = self.all.lock().unwrap().iter_mut().find(|x| x.id == id) {
            x.status = status.into();
        }
    }
    fn sess(&self, id: &str) -> FakeSess {
        self.all.lock().unwrap().iter().find(|x| x.id == id).cloned().unwrap()
    }
}

fn later(all: Arc<Mutex<Vec<FakeSess>>>, id: String, status: &'static str, ms: u64) {
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(ms)).await;
        if let Some(x) = all.lock().unwrap().iter_mut().find(|x| x.id == id) {
            x.status = status.into();
        }
    });
}

impl SessionPort for FakeSessions {
    fn list(&self, _core: &Arc<Core>, project_id: &str) -> Vec<SessView> {
        if project_id != "p1" {
            return vec![];
        }
        self.all
            .lock()
            .unwrap()
            .iter()
            .map(|x| SessView { id: x.id.clone(), name: x.name.clone(), kind: x.kind.clone(), status: x.status.clone(), error: String::new() })
            .collect()
    }
    fn open(&self, _core: &Arc<Core>, _project_id: &str, opts: &Value) -> Result<(), String> {
        let x = fake_session(s(opts, "name"), "starting");
        let id = x.id.clone();
        self.all.lock().unwrap().push(x);
        self.opened.lock().unwrap().push(opts.clone());
        later(self.all.clone(), id, "waiting", 15);
        Ok(())
    }
    fn reconnect(&self, _core: &Arc<Core>, id: &str) {
        later(self.all.clone(), id.into(), "waiting", 15);
    }
    fn bracketed_paste(&self, _core: &Arc<Core>, _id: &str) -> bool {
        false
    }
    fn send(&self, _core: &Arc<Core>, id: &str, text: String) -> BoxFuture<'static, ApiResult> {
        if let Some(x) = self.all.lock().unwrap().iter_mut().find(|x| x.id == id) {
            x.sent.push(text);
            x.status = "working".into();
        }
        Box::pin(async { Ok(Value::Null) })
    }
}

struct FakeOrch {
    o: Arc<Mutex<Value>>,
    sent: Mutex<Vec<String>>,
}

impl OrchPort for FakeOrch {
    fn name(&self, _core: &Arc<Core>, id: &str) -> Option<String> {
        (id == "o1").then(|| s(&self.o.lock().unwrap(), "name").to_string())
    }
    fn describe(&self, _core: &Arc<Core>, id: &str) -> Option<Value> {
        (id == "o1").then(|| self.o.lock().unwrap().clone())
    }
    fn start(&self, _core: &Arc<Core>, _id: &str) -> BoxFuture<'static, Result<Value, String>> {
        let mut o = self.o.lock().unwrap();
        o["state"] = json!("idle");
        let v = o.clone();
        Box::pin(async move { Ok(v) })
    }
    fn send(&self, _core: &Arc<Core>, _id: &str, text: String) -> BoxFuture<'static, Result<(), String>> {
        self.sent.lock().unwrap().push(text);
        Box::pin(async { Ok(()) })
    }
}

struct Setup {
    core: Arc<Core>,
    _dir: tempfile::TempDir,
    sm: Arc<FakeSessions>,
    om: Arc<FakeOrch>,
    now: Arc<AtomicI64>,
}

fn test_core(dir: &std::path::Path) -> Arc<Core> {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    Core::new(dir.to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[crate::register])
}

fn setup(sessions: Vec<FakeSess>, orch: Value, precheck: Option<schedules::Precheck>) -> Setup {
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(dir.path());
    {
        let mut st = core.store();
        st.data["projects"]
            .as_array_mut()
            .unwrap()
            .push(json!({ "id": "p1", "name": "App", "terminals": [{ "name": "nightly", "command": "claude", "kind": "terminal" }] }));
    }
    let sm = Arc::new(FakeSessions { all: Arc::new(Mutex::new(sessions)), opened: Mutex::default() });
    let mut o = json!({ "id": "o1", "name": "Nightly", "state": "idle", "busy": false });
    if let Value::Object(m) = orch {
        for (k, v) in m {
            o[k] = v;
        }
    }
    let om = Arc::new(FakeOrch { o: Arc::new(Mutex::new(o)), sent: Mutex::default() });
    let now = Arc::new(AtomicI64::new(at(2026, 10, 16, 7, 30, 0)));
    let (sm2, om2, now2) = (sm.clone(), om.clone(), now.clone());
    schedules::configure(&core, move |c| {
        c.sessions = sm2;
        c.orchestrators = om2;
        c.now = Arc::new(move || now2.load(Ordering::SeqCst));
        c.poll_ms = 5;
        c.start_wait_ms = 500;
        if let Some(p) = precheck {
            c.precheck = p;
        }
    });
    Setup { core, _dir: dir, sm, om, now }
}

fn base() -> Value {
    json!({ "name": "Nightly", "cron": "0 2 * * *", "prompt": "update the dependencies", "target": { "type": "session", "projectId": "p1", "session": "dev" } })
}

fn with(a: &Value, b: Value) -> Value {
    termclaw_core::util::spread(a, &b)
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_save_validates_plans_and_describes() {
    let t = setup(vec![], json!({}), None);
    let c = &t.core;
    assert!(schedules::save(c, &with(&base(), json!({ "cron": "nope" }))).unwrap_err().contains("five fields"));
    assert!(schedules::save(c, &with(&base(), json!({ "prompt": " " }))).unwrap_err().contains("prompt is empty"));
    let gone = json!({ "target": { "type": "session", "projectId": "gone", "session": "x" } });
    assert!(schedules::save(c, &with(&base(), gone)).unwrap_err().contains("Choose a session"));
    let gone = json!({ "target": { "type": "orchestrator", "id": "gone" } });
    assert!(schedules::save(c, &with(&base(), gone)).unwrap_err().contains("Choose an orchestrator"));
    let x = schedules::save(c, &base()).unwrap();
    assert_eq!(x["targetLabel"], "App/dev");
    assert_eq!(x["text"], "every day at 02:00");
    assert_eq!(x["nextAt"], json!(at(2026, 10, 17, 2, 0, 0)));
    assert_eq!(c.store().data["schedules"].as_array().unwrap().len(), 1);
    schedules::set_enabled(c, s(&x, "id"), false);
    assert_eq!(schedules::list(c)[0]["nextAt"], Value::Null);
    // the API returns the same
    let p = api::dispatch(c, "schedPreview", vec![json!("0 2 * * *")]).await.unwrap();
    assert_eq!(p, json!({ "text": "every day at 02:00", "nextAt": at(2026, 10, 17, 2, 0, 0) }));
    assert!(api::dispatch(c, "schedPreview", vec![json!("x")]).await.unwrap_err().contains("five fields"));
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_tick_sends_once_and_plans_next_day() {
    let t = setup(vec![fake_session("dev", "waiting")], json!({}), None);
    let c = &t.core;
    let x = schedules::save(c, &base()).unwrap();
    schedules::tick(c);
    assert!(t.sm.sess("id-dev").sent.is_empty());
    t.now.store(at(2026, 10, 17, 2, 0, 5), Ordering::SeqCst);
    schedules::tick(c);
    schedules::tick(c);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(t.sm.sess("id-dev").sent, vec!["update the dependencies"]);
    let d = schedules::list(c)[0].clone();
    assert_eq!(d["nextAt"], json!(at(2026, 10, 18, 2, 0, 0)));
    assert_eq!(d["runs"].as_array().unwrap().len(), 1);
    assert_eq!(d["runs"][0]["outcome"], "sent");
    let audit = c.audit.list(1000);
    assert!(audit.iter().any(|e| e["source"] == "schedule" && e["action"] == "sent"));
    assert!(!s(&x, "id").is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_busy_session_wait_skip_send() {
    let t = setup(vec![fake_session("dev", "working")], json!({}), None);
    let c = &t.core;
    let skip = schedules::save(c, &with(&base(), json!({ "busy": "skip" }))).unwrap();
    assert_eq!(schedules::run(c.clone(), s(&skip, "id").into(), false).await.unwrap()["outcome"], "skipped");
    let send = schedules::save(c, &with(&base(), json!({ "busy": "send" }))).unwrap();
    assert_eq!(schedules::run(c.clone(), s(&send, "id").into(), false).await.unwrap()["outcome"], "sent");
    t.sm.all.lock().unwrap()[0].sent.clear();
    t.sm.set_status("id-dev", "working");
    let wait = schedules::save(c, &with(&base(), json!({ "busy": "wait" }))).unwrap();
    later(t.sm.all.clone(), "id-dev".into(), "waiting", 20);
    let r = schedules::run(c.clone(), s(&wait, "id").into(), true).await.unwrap();
    assert_eq!(r["outcome"], "sent");
    assert_eq!(r["manual"], true);
    assert_eq!(t.sm.sess("id-dev").sent, vec!["update the dependencies"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_not_open_fails_or_starts_configured_terminal() {
    let t = setup(vec![], json!({}), None);
    let c = &t.core;
    let x = schedules::save(c, &with(&base(), json!({ "target": { "type": "session", "projectId": "p1", "session": "nightly" } }))).unwrap();
    let id = s(&x, "id").to_string();
    let r = schedules::run(c.clone(), id.clone(), false).await.unwrap();
    assert_eq!(r["outcome"], "failed");
    assert!(s(&r, "detail").contains("not open"));
    assert_eq!(c.notification_log.lock().unwrap().len(), 1);
    let stored = schedules::get_schedule(c, &id).unwrap();
    schedules::save(c, &with(&stored, json!({ "startIfStopped": true }))).unwrap();
    let r2 = schedules::run(c.clone(), id, false).await.unwrap();
    assert_eq!(r2["outcome"], "sent");
    assert_eq!(r2["detail"], "session started");
    assert_eq!(t.sm.opened.lock().unwrap()[0], json!({ "name": "nightly", "command": "claude", "kind": "terminal", "exactName": true }));
    assert_eq!(t.sm.all.lock().unwrap()[0].sent, vec!["update the dependencies"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_failing_precheck_skips() {
    let code = Arc::new(AtomicI64::new(1));
    let code2 = code.clone();
    let pre: schedules::Precheck = Arc::new(move |_p, _h, cmd| {
        let code = code2.load(Ordering::SeqCst) as i32;
        Box::pin(async move { RunOutput { code, out: String::new(), err: if cmd == "check" { "nothing to do".into() } else { String::new() } } })
    });
    let t = setup(vec![fake_session("dev", "waiting")], json!({}), Some(pre));
    let c = &t.core;
    let x = schedules::save(c, &with(&base(), json!({ "precheck": "check" }))).unwrap();
    let r = schedules::run(c.clone(), s(&x, "id").into(), false).await.unwrap();
    assert_eq!(r["outcome"], "skipped");
    assert!(s(&r, "detail").contains("precheck ended with 1: nothing to do"));
    code.store(0, Ordering::SeqCst);
    assert_eq!(schedules::run(c.clone(), s(&x, "id").into(), false).await.unwrap()["outcome"], "sent");
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_orchestrator_targets() {
    let t = setup(vec![], json!({ "state": "stopped" }), None);
    let c = &t.core;
    let x = schedules::save(c, &with(&base(), json!({ "target": { "type": "orchestrator", "id": "o1" }, "precheck": "ignored" }))).unwrap();
    let id = s(&x, "id").to_string();
    assert_eq!(schedules::get_schedule(c, &id).unwrap()["precheck"], "");
    assert_eq!(schedules::list(c)[0]["targetLabel"], "Nightly");
    let r = schedules::run(c.clone(), id.clone(), false).await.unwrap();
    assert!(s(&r, "detail").contains("stopped"));
    let stored = schedules::get_schedule(c, &id).unwrap();
    schedules::save(c, &with(&stored, json!({ "startIfStopped": true }))).unwrap();
    assert_eq!(schedules::run(c.clone(), id.clone(), false).await.unwrap()["detail"], "orchestrator started");
    t.om.o.lock().unwrap()["busy"] = json!(true);
    let o = t.om.o.clone();
    tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(20)).await;
        o.lock().unwrap()["busy"] = json!(false);
    });
    assert_eq!(schedules::run(c.clone(), id, false).await.unwrap()["outcome"], "sent");
    assert_eq!(t.om.sent.lock().unwrap().len(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_rename_keeps_schedule_and_runs_are_capped() {
    let t = setup(vec![fake_session("dev", "waiting")], json!({}), None);
    let c = &t.core;
    let x = schedules::save(c, &with(&base(), json!({ "busy": "send" }))).unwrap();
    let id = s(&x, "id").to_string();
    // through the core hook, as sessions.rs fires it
    c.fire("session:renamed", &json!({ "id": "id-dev", "projectId": "p1", "before": "dev", "after": "developer" }));
    assert_eq!(schedules::get_schedule(c, &id).unwrap()["target"]["session"], "developer");
    t.sm.all.lock().unwrap()[0].name = "developer".into();
    for _ in 0..23 {
        schedules::run(c.clone(), id.clone(), false).await.unwrap();
    }
    assert_eq!(schedules::get_schedule(c, &id).unwrap()["runs"].as_array().unwrap().len(), 20);
}

#[tokio::test(flavor = "multi_thread")]
async fn schedules_remove_and_unknown() {
    let t = setup(vec![], json!({}), None);
    let c = &t.core;
    let x = schedules::save(c, &base()).unwrap();
    api::dispatch(c, "schedRemove", vec![json!(s(&x, "id"))]).await.unwrap();
    assert!(schedules::list(c).as_array().unwrap().is_empty());
    assert_eq!(api::dispatch(c, "schedRun", vec![json!("nope")]).await.unwrap_err(), "unknown schedule");
    assert!(c.audit.list(1000).iter().any(|e| e["action"] == "delete" && e["detail"] == "Nightly"));
}

// ---- orchestrators ----

#[derive(Default)]
struct FakeClient {
    prompts: Mutex<Vec<String>>,
    instructions: Mutex<Vec<String>>,
}

impl OrchClient for FakeClient {
    fn prompt(&self, _sid: &str, text: &str) -> BoxFuture<'static, Result<Value, String>> {
        self.prompts.lock().unwrap().push(text.into());
        Box::pin(async { Ok(Value::Null) })
    }
    fn interrupt(&self, _sid: &str) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(Value::Null) })
    }
    fn messages(&self, _sid: &str) -> BoxFuture<'static, Result<Value, String>> {
        Box::pin(async { Ok(json!([])) })
    }
    fn set_instructions(&self, _sid: &str, _key: &str, value: &str) -> BoxFuture<'static, Result<Value, String>> {
        self.instructions.lock().unwrap().push(value.into());
        Box::pin(async { Ok(Value::Null) })
    }
}

fn orch_core() -> (Arc<Core>, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(dir.path());
    core.store().data["projects"].as_array_mut().unwrap().push(json!({ "id": "p1", "name": "App" }));
    (core, dir)
}

#[tokio::test(flavor = "multi_thread")]
async fn api_methods_and_state_parts_are_registered() {
    let (c, _d) = orch_core();
    let names = api::methods(&c);
    for m in [
        "schedList", "schedSave", "schedRemove", "schedEnable", "schedRun", "schedPreview", "orchStart", "orchStop", "orchPause", "orchResume",
        "orchInterrupt", "orchRemove", "orchSave", "orchSend", "orchMessages",
    ] {
        assert!(names.iter().any(|n| n == m), "{m}");
    }
    let t = orchestrators::templates();
    let ids: Vec<&str> = t.as_array().unwrap().iter().map(|x| s(x, "id")).collect();
    assert_eq!(ids, ["dev-review", "watch", "empty"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn orchestrators_save_defaults_and_conflicts() {
    let (c, _d) = orch_core();
    let a = orchestrators::save(&c, &json!({ "watched": ["p1/dev"], "maxRounds": "0" })).unwrap();
    assert_eq!(a["name"], "Orchestrator");
    assert_eq!(a["maxRounds"], 20);
    assert_eq!(a["state"], "stopped");
    assert_eq!(a["busy"], false);
    assert_eq!(a["conflicts"], json!([]));
    assert!(s(&a, "systemPrompt").starts_with("You are an orchestrator that coordinates"));
    let b = orchestrators::save(&c, &json!({ "name": "Other", "maxRounds": -3 })).unwrap();
    assert_eq!(b["maxRounds"], 1);
    let e = orchestrators::save(&c, &json!({ "id": s(&b, "id"), "watched": ["p1/dev", "p2/x"] })).unwrap_err();
    assert_eq!(e, "Session already controlled by another orchestrator: App/dev (Orchestrator)");
    // the update kept the other fields
    let b2 = orchestrators::save(&c, &json!({ "id": s(&b, "id"), "watched": ["p1/rev"] })).unwrap();
    assert_eq!(b2["name"], "Other");
    assert_eq!(orchestrators::list(&c).as_array().unwrap().len(), 2);
    orchestrators::remove(&c, s(&b, "id"));
    assert_eq!(orchestrators::list(&c).as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn orchestrators_start_needs_the_mcp_server() {
    let (c, _d) = orch_core();
    assert_eq!(orchestrators::start(c.clone(), "nope".into()).await.unwrap_err(), "unknown orchestrator");
    let o = orchestrators::save(&c, &json!({ "name": "O" })).unwrap();
    let e = api::dispatch(&c, "orchStart", vec![json!(s(&o, "id"))]).await.unwrap_err();
    assert_eq!(e, "The MCP server of the app must be running (Settings → MCP).");
    let e = api::dispatch(&c, "orchSend", vec![json!(s(&o, "id")), json!("hi")]).await.unwrap_err();
    assert_eq!(e, "Orchestrator is not running");
}

#[tokio::test(flavor = "multi_thread")]
async fn orchestrators_queue_drain_and_max_rounds() {
    let (c, _d) = orch_core();
    let o = orchestrators::save(&c, &json!({ "name": "Night", "watched": ["p1/dev", "p1/rev"], "maxRounds": 2 })).unwrap();
    let id = s(&o, "id").to_string();
    let client = Arc::new(FakeClient::default());
    orchestrators::install_test_runtime(&c, &id, client.clone(), "S1");

    // a watched session became idle: one prompt with its output
    orchestrators::queue_event(&c, &id, "p1/dev", "x".repeat(7000));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let p = client.prompts.lock().unwrap().clone();
    assert_eq!(p.len(), 1);
    assert!(p[0].starts_with("[TermClaw event] Session \"App/dev\" is now waiting (finished or waiting for input).\nLast output:\n```\n"));
    assert_eq!(p[0].matches('x').count(), 6000);
    let d = orchestrators::describe(&c, &id).unwrap();
    assert_eq!(d["rounds"], 1);
    assert_eq!(d["busy"], true);

    // while busy, events wait in the queue; finishing drains them in one prompt
    orchestrators::queue_event(&c, &id, "p1/rev", "r1".into());
    orchestrators::queue_event(&c, &id, "p1/dev", "d2".into());
    orchestrators::queue_event(&c, &id, "p1/rev", "r2".into());
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(orchestrators::describe(&c, &id).unwrap()["queue"], json!(["p1/dev", "p1/rev"]));
    orchestrators::on_event(&c, &id, &json!({ "type": "session.execution.succeeded", "data": { "sessionID": "other" } }));
    assert_eq!(orchestrators::describe(&c, &id).unwrap()["busy"], true);
    orchestrators::on_event(&c, &id, &json!({ "type": "session.execution.succeeded", "data": { "sessionID": "S1" } }));
    tokio::time::sleep(Duration::from_millis(30)).await;
    let p = client.prompts.lock().unwrap().clone();
    assert_eq!(p.len(), 2);
    assert!(p[1].contains("d2\n```\n\n[TermClaw event] Session \"App/rev\""));
    assert!(p[1].contains("r2") && !p[1].contains("r1"));
    assert!(c.audit.list(1000).iter().any(|e| e["action"] == "event" && e["detail"] == "Night ← App/dev, App/rev (round 2/2)"));

    // the third round pauses
    orchestrators::on_event(&c, &id, &json!({ "type": "session.execution.started", "data": { "sessionID": "S1" } }));
    assert_eq!(orchestrators::describe(&c, &id).unwrap()["state"], "running");
    orchestrators::on_event(&c, &id, &json!({ "type": "session.execution.failed", "data": { "sessionID": "S1" } }));
    orchestrators::queue_event(&c, &id, "p1/dev", "d3".into());
    tokio::time::sleep(Duration::from_millis(30)).await;
    let d = orchestrators::describe(&c, &id).unwrap();
    assert_eq!(d["state"], "paused");
    assert_eq!(d["error"], "Maximum of 2 rounds reached — paused");
    assert_eq!(client.prompts.lock().unwrap().len(), 2);
    let notes = c.notification_log.lock().unwrap().clone();
    assert_eq!(notes.last().unwrap()["title"], "Orchestrator Night paused");

    // resume resets the rounds and delivers the queue
    orchestrators::resume(&c, &id);
    tokio::time::sleep(Duration::from_millis(30)).await;
    assert_eq!(client.prompts.lock().unwrap().len(), 3);
    let d = orchestrators::describe(&c, &id).unwrap();
    assert_eq!(d["rounds"], 1);
    assert_eq!(d["error"], Value::Null);

    // a user message resets the rounds; stop clears everything
    orchestrators::set_test_state(&c, &id, "paused", false);
    orchestrators::send(c.clone(), id.clone(), "next task".into()).await.unwrap();
    let d = orchestrators::describe(&c, &id).unwrap();
    assert_eq!(d["state"], "idle");
    assert_eq!(d["rounds"], 0);
    assert!(c.audit.list(1000).iter().any(|e| e["action"] == "user-input" && e["detail"] == "Night: next task"));
    orchestrators::stop(&c, &id);
    let d = orchestrators::describe(&c, &id).unwrap();
    assert_eq!(d["state"], "stopped");
    assert_eq!(d["queue"], json!([]));
}

#[tokio::test(flavor = "multi_thread")]
async fn orchestrators_live_text_tools_and_save_updates_instructions() {
    let (c, _d) = orch_core();
    let o = orchestrators::save(&c, &json!({ "name": "Night", "watched": ["p1/dev"], "maxRounds": 5 })).unwrap();
    let id = s(&o, "id").to_string();
    let client = Arc::new(FakeClient::default());
    orchestrators::install_test_runtime(&c, &id, client.clone(), "S1");
    orchestrators::on_event(&c, &id, &json!({ "type": "session.tool.started", "data": { "sessionID": "S1", "tool": "read_output" } }));
    assert_eq!(orchestrators::describe(&c, &id).unwrap()["currentAction"], "tool: read_output");
    orchestrators::on_event(&c, &id, &json!({ "type": "session.text.delta", "data": { "sessionID": "S1", "delta": "Hel" } }));
    assert_eq!(orchestrators::describe(&c, &id).unwrap()["currentAction"], "writing");
    orchestrators::save(&c, &json!({ "id": id, "watched": ["p1/dev", "p1/rev"] })).unwrap();
    tokio::time::sleep(Duration::from_millis(20)).await;
    let text = client.instructions.lock().unwrap().last().cloned().unwrap();
    assert!(text.contains("Your name is \"Night\". You may access exactly these sessions (project/name):\n- App/dev\n- App/rev\n"));
    assert!(text.ends_with("Be economical: you have at most 5 event rounds before you are paused."));
    assert_eq!(api::dispatch(&c, "orchMessages", vec![json!(id)]).await.unwrap(), json!([]));
    c.fire("shutdown", &Value::Null);
    assert_eq!(orchestrators::describe(&c, &id).unwrap()["state"], "stopped");
}

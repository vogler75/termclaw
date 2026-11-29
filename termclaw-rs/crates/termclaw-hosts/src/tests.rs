use crate::{forwards, hosts};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
#[cfg(unix)]
use termclaw_core::connect::Spec;
use termclaw_core::{api::dispatch, core::{CliOptions, Core}, platform::HeadlessPlatform};

fn core() -> (tempfile::TempDir, Arc<Core>) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    let d = tempfile::tempdir().unwrap();
    let c = Core::new(d.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[crate::register]);
    (d, c)
}

/// A listener that accepts and immediately closes connections; returns its port.
async fn listener() -> u16 {
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((s, _)) = l.accept().await {
            drop(s);
        }
    });
    port
}

async fn closed_port() -> u16 {
    let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    l.local_addr().unwrap().port()
}

async fn wait_for(f: impl Fn() -> bool, ms: u64) -> bool {
    let t = std::time::Instant::now();
    while t.elapsed() < Duration::from_millis(ms) {
        if f() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    f()
}

#[tokio::test]
async fn tcp_check_reports_node_style_errors() {
    let port = listener().await;
    let ok = hosts::tcp_check("127.0.0.1", &json!(port), 3000).await;
    assert!(ok.ok);
    assert_eq!(ok.error, None);
    let closed = closed_port().await;
    let r = hosts::tcp_check("127.0.0.1", &json!(closed.to_string()), 3000).await;
    assert_eq!((r.ok, r.error.as_deref()), (false, Some("ECONNREFUSED")));
    let r = hosts::tcp_check("no-such-host.invalid", &json!(22), 3000).await;
    assert_eq!((r.ok, r.error.as_deref()), (false, Some("ENOTFOUND")));
    // a non-routable address runs into the timeout
    let r = hosts::tcp_check("10.255.255.1", &json!(22), 200).await;
    assert!(!r.ok);
    assert!(matches!(r.error.as_deref(), Some("timeout" | "ENETUNREACH" | "EHOSTUNREACH")), "{r:?}");
}

#[cfg(unix)]
#[tokio::test]
async fn run_capture_collects_output_timeout_and_spawn_errors() {
    let r = hosts::run_capture(&Spec::new("sh", vec!["-c".into(), "echo out; echo err >&2; exit 3".into()]), 5000).await;
    assert_eq!(r.code, Some(3));
    assert!(r.out.contains("out") && r.out.contains("err"));
    let t = hosts::run_capture(&Spec::new("sleep", vec!["5".into()]), 100).await;
    assert_eq!(t.code, None);
    let e = hosts::run_capture(&Spec::new("/nonexistent-termclaw-bin", vec![]), 1000).await;
    assert_eq!((e.code, e.out.as_str()), (Some(-1), "spawn /nonexistent-termclaw-bin ENOENT"));
}

#[test]
fn parse_int_like_js() {
    assert_eq!(hosts::parse_int("3"), Some(3));
    assert_eq!(hosts::parse_int("12abc"), Some(12));
    assert_eq!(hosts::parse_int("-4"), Some(-4));
    assert_eq!(hosts::parse_int("abc"), None);
    assert_eq!(hosts::parse_int(""), None);
}

#[test]
fn session_counting_rules() {
    let v = |p: &str, h: &str, shell: bool, st: &str| hosts::SessionView { project_id: p.into(), host_id: h.into(), shell, status: st.into() };
    let projects: HashSet<String> = ["p1".to_string()].into();
    let list = vec![
        v("p1", "", false, "working"),       // project on h1 → counts
        v("p1", "", true, "working"),        // local shell → never
        v("p2", "h1", false, "waiting"),     // own dev host h1 → counts
        v("p1", "h2", false, "working"),     // own dev host h2 → not for h1
        v("p1", "", false, "exited"),        // exited → no
        v("p2", "h1", false, "disconnected"), // disconnected → no
    ];
    assert_eq!(hosts::count_sessions("h1", &projects, &list), 2);
    assert_eq!(hosts::count_sessions("h2", &HashSet::new(), &list), 1);
}

#[test]
fn create_directory_rejects_unsafe_paths() {
    let msg = "Path must be relative to the workspace folder and must not contain ..";
    for bad in ["", "/abs", "..", "a/../b", "a/..", "../x"] {
        assert_eq!(hosts::validate_rel_path(bad).unwrap_err(), msg, "{bad}");
    }
    for good in ["a", "a/b", "a..b", "..a/b"] {
        assert!(hosts::validate_rel_path(good).is_ok(), "{good}");
    }
}

#[tokio::test]
async fn create_directory_validates_before_running_ssh() {
    let err = hosts::create_directory(&json!({"id": "h", "hostname": "x"}), "../etc").await.unwrap_err();
    assert!(err.starts_with("Path must be relative"));
}

#[tokio::test]
async fn check_updates_snapshot_state_and_emits() {
    let (_d, c) = core();
    let port = listener().await;
    let h = c.store().save_host(&json!({"name": "one", "hostname": "127.0.0.1", "port": port}));
    let mut rx = c.events.subscribe();
    let st = hosts::check(&c, &h).await;
    assert_eq!(st["reachable"], true);
    assert_eq!(st["error"], Value::Null);
    assert!(st["checkedAt"].as_i64().unwrap() > 0);
    let ev = loop {
        let e = rx.recv().await.unwrap();
        if e.channel == "hosts:status" {
            break e;
        }
    };
    let snap = ev.payload.as_array().unwrap();
    assert_eq!(snap[0]["name"], "one");
    assert_eq!(snap[0]["reachable"], true);
    assert_eq!(snap[0]["appSessions"], 0);
    // getState carries the same snapshot
    let state = dispatch(&c, "getState", vec![]).await.unwrap();
    assert_eq!(state["hosts"][0]["id"], h["id"]);
    assert_eq!(state["hosts"][0]["reachable"], true);
    assert_eq!(state["forwards"], json!({}));
}

#[tokio::test]
async fn save_host_hook_and_check_hosts_api() {
    let (_d, c) = core();
    let closed = closed_port().await;
    let h = dispatch(&c, "saveHost", vec![json!({"name": "down", "hostname": "127.0.0.1", "port": closed})]).await.unwrap();
    let id = h["id"].as_str().unwrap().to_string();
    let reachable = |c: &Arc<Core>| hosts::snapshot(c)[0].get("reachable").cloned();
    assert!(wait_for(|| reachable(&c) == Some(json!(false)), 5000).await);
    assert_eq!(hosts::snapshot(&c)[0]["error"], "ECONNREFUSED");
    assert_eq!(dispatch(&c, "checkHosts", vec![]).await.unwrap(), Value::Null);
    assert_eq!(dispatch(&c, "checkHostSsh", vec![json!("nope")]).await.unwrap(), Value::Null);
    assert_eq!(hosts::snapshot(&c)[0]["id"], json!(id));
}

#[tokio::test]
async fn check_host_ssh_records_failure() {
    let (_d, c) = core();
    let port = listener().await; // accepts and closes: ssh fails fast
    let h = c.store().save_host(&json!({"name": "x", "hostname": "127.0.0.1", "port": port}));
    let st = dispatch(&c, "checkHostSsh", vec![h["id"].clone()]).await.unwrap();
    assert_eq!(st["sshOk"], false);
    assert_eq!(st["remoteTmux"], Value::Null);
    assert!(st["sshError"].is_string());
    assert!(st["sshError"].as_str().unwrap().chars().count() <= 200);
}

#[tokio::test]
async fn find_free_filters_by_tag_and_reachability() {
    let (_d, c) = core();
    let (up1, up2, down) = (listener().await, listener().await, closed_port().await);
    c.store().save_host(&json!({"name": "a", "hostname": "127.0.0.1", "port": up1, "tags": ["gpu"]}));
    c.store().save_host(&json!({"name": "b", "hostname": "127.0.0.1", "port": up2}));
    c.store().save_host(&json!({"name": "c", "hostname": "127.0.0.1", "port": down, "tags": ["gpu", "cpu"]}));
    let f = hosts::find_free(&c, "gpu").await;
    assert_eq!(f["name"], "a");
    assert_eq!(f["reachable"], true);
    assert!(f.get("sshOk").is_some());
    assert_eq!(hosts::find_free(&c, "cpu").await, Value::Null);
    let any = hosts::find_free(&c, "").await;
    assert!(["a", "b"].contains(&any["name"].as_str().unwrap()));
}

#[test]
fn forwards_wanted_needs_ssh_and_complete_forwards() {
    assert!(forwards::wants_forwards(&json!({"type": "ssh", "forwards": [{"local": 8080, "remote": 3000}]})));
    assert!(!forwards::wants_forwards(&json!({"type": "local", "forwards": [{"local": 8080, "remote": 3000}]})));
    assert!(!forwards::wants_forwards(&json!({"type": "ssh", "forwards": [{"local": "", "remote": 1}]})));
    assert!(!forwards::wants_forwards(&json!({"type": "ssh"})));
}

#[tokio::test]
async fn forward_without_sessions_is_not_started() {
    let (_d, c) = core();
    let p = c.store().save_project(&json!({"name": "s", "type": "ssh", "host": "example.invalid", "forwards": [{"local": 18080, "remote": 80}]}));
    assert!(!forwards::wanted(&c, Some(&p)));
    forwards::sync_all(&c);
    assert_eq!(forwards::snapshot(&c), json!({}));
}

#[cfg(unix)]
#[tokio::test]
async fn forward_process_exit_is_reported_and_stop_removes_it() {
    let (_d, c) = core();
    let p = c.store().save_project(&json!({"name": "s", "type": "ssh", "host": "no-such-host.invalid", "forwards": [{"local": 18080, "remote": 80}]}));
    let id = p["id"].as_str().unwrap().to_string();
    forwards::start(&c, &p);
    let snap = forwards::snapshot(&c);
    assert!(["starting", "error"].contains(&snap[&id]["status"].as_str().unwrap()));
    assert_eq!(snap[&id]["forwards"], json!([{"local": 18080, "remote": 80}]));
    assert!(wait_for(|| forwards::snapshot(&c)[&id]["status"] == "error", 10000).await);
    let err = forwards::snapshot(&c)[&id]["error"].as_str().unwrap().to_string();
    assert!(err.starts_with("ssh forward exited (255) "), "{err}");
    // restart without running sessions only stops it
    c.fire("forwards:restart", &json!(id));
    assert!(wait_for(|| forwards::snapshot(&c) == json!({}), 5000).await);
}

#[cfg(unix)]
#[tokio::test]
async fn forward_stays_active_until_stopped() {
    let (_d, c) = core();
    // ssh to a listener that never answers: the process stays alive past the active delay
    let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = l.local_addr().unwrap().port();
    let keep = tokio::spawn(async move {
        let mut conns = vec![];
        while let Ok((s, _)) = l.accept().await {
            conns.push(s);
        }
    });
    let p = c.store().save_project(&json!({"name": "s", "type": "ssh", "host": "127.0.0.1", "port": port, "forwards": [{"local": 18081, "remote": 80}]}));
    let id = p["id"].as_str().unwrap().to_string();
    let mut rx = c.events.subscribe();
    forwards::start(&c, &p);
    assert!(wait_for(|| forwards::snapshot(&c)[&id]["status"] == "active", 6000).await, "{}", forwards::snapshot(&c));
    c.shutdown();
    assert_eq!(forwards::snapshot(&c), json!({}));
    let mut last = Value::Null;
    while let Ok(e) = rx.try_recv() {
        if e.channel == "forwards:status" {
            last = e.payload;
        }
    }
    assert_eq!(last, json!({}));
    keep.abort();
}

#[test]
fn forward_args_missing_host_is_a_noop() {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    let d = tempfile::tempdir().unwrap();
    let c = Core::new(d.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[crate::register]);
    let p = c.store().save_project(&json!({"name": "s", "type": "ssh", "forwards": [{"local": 1, "remote": 2}]}));
    forwards::start(&c, &p);
    assert_eq!(forwards::snapshot(&c), json!({}));
}

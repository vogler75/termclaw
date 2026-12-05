//! End-to-end integration tests for connecting a local TermClaw instance to a remote TermClaw
//! instance over HTTP `/api` + SSE `/events`, verifying both server-side project scoping
//! (`remoteShares`) and client-side project selection ("not all projects").
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termclaw_core::api;
use termclaw_core::core::{CliOptions, Core, Module};
use termclaw_core::platform::{HeadlessPlatform, HostPlatform};
use termclaw_core::util::s;
use termclaw_core::web;

struct TestPlatform {
    inner: HeadlessPlatform,
    dl_dir: Mutex<Option<PathBuf>>,
    temp: PathBuf,
}

impl HostPlatform for TestPlatform {
    fn open_external(&self, url: &str) {
        self.inner.open_external(url);
    }
    fn open_path(&self, path: &str) -> String {
        self.inner.open_path(path)
    }
    fn show_in_folder(&self, path: &str) {
        self.inner.show_in_folder(path);
    }
    fn copy_text(&self, text: &str) {
        self.inner.copy_text(text);
    }
    fn save_dialog(&self, title: &str, name: &str) -> Result<Option<PathBuf>, String> {
        self.inner.save_dialog(title, name)
    }
    fn open_file_dialog(&self, title: &str, multi: bool) -> Result<Vec<PathBuf>, String> {
        self.inner.open_file_dialog(title, multi)
    }
    fn open_dir_dialog(&self, _title: &str, _default: &str) -> Result<Option<PathBuf>, String> {
        Ok(self.dl_dir.lock().unwrap().clone())
    }
    fn temp_dir(&self) -> PathBuf {
        self.temp.clone()
    }
    fn notify(&self, title: &str, body: &str, on_click: Option<(String, Value)>) {
        self.inner.notify(title, body, on_click);
    }
}

fn free_port() -> u16 {
    std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn boot_server(dir: &std::path::Path) -> (Arc<Core>, String, String) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    std::env::set_var("TERMCLAW_NO_DESKTOP_NOTIFICATIONS", "1");
    let mods: &[Module] = &[termclaw_files::register];
    let port = free_port();
    let core = Core::new(
        dir.to_path_buf(),
        Arc::new(HeadlessPlatform::default()),
        CliOptions { web_enabled: Some(true), web_port: Some(port), web_bind: Some("127.0.0.1".into()), headless: true },
        mods,
    );
    web::register(&core);
    let st = web::start(&core);
    assert_eq!(st["running"], json!(true), "web start failed: {st}");
    let url = s(&st, "url").to_string();
    let tok = core.store().get_web_token();
    (core, url, tok)
}

fn boot_client(dir: &std::path::Path, dl_dir: Option<PathBuf>) -> Arc<Core> {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    std::env::set_var("TERMCLAW_NO_DESKTOP_NOTIFICATIONS", "1");
    let platform = Arc::new(TestPlatform { inner: HeadlessPlatform::default(), dl_dir: Mutex::new(dl_dir), temp: dir.join("tmp") });
    let mods: &[Module] = &[termclaw_files::register, termclaw_remotes::register];
    Core::new(dir.to_path_buf(), platform, CliOptions::default(), mods)
}

async fn wait_for_remote_status(client: &Arc<Core>, rid: &str, want: &str) -> Value {
    for _ in 0..80 {
        let list = api::dispatch(client, "remotesList", vec![]).await.unwrap();
        if let Some(r) = list.as_array().and_then(|a| a.iter().find(|x| s(x, "id") == rid)) {
            if s(r, "status") == want {
                return r.clone();
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("timed out waiting for remote {rid} to reach status {want}");
}

#[test]
fn id_and_url_helpers() {
    assert_eq!(termclaw_remotes::make_id("r1", "p1"), "rem~r1~p1");
    assert_eq!(termclaw_remotes::parse_id("rem~r1~p1"), Some(("r1", "p1")));
    assert_eq!(termclaw_remotes::parse_id("plain"), None);
    assert_eq!(termclaw_remotes::parse_file_ref("rem~r1~p1"), Some(("r1".into(), "p1".into())));
    assert_eq!(termclaw_remotes::parse_file_ref("rem~r1~p1@h1"), Some(("r1".into(), "p1@h1".into())));
    assert_eq!(termclaw_remotes::parse_file_ref("rem~r1~p1@vol:data"), Some(("r1".into(), "p1@vol:data".into())));
    assert_eq!(termclaw_remotes::normalize_url("https://box:47901/").unwrap(), "https://box:47901");
    assert!(termclaw_remotes::normalize_url("ftp://box").is_err());
}

#[tokio::test]
async fn scoped_share_and_local_project_selection_end_to_end() {
    let srv_dir = tempfile::tempdir().unwrap();
    let cli_dir = tempfile::tempdir().unwrap();
    let alpha_dir = srv_dir.path().join("alpha");
    let beta_dir = srv_dir.path().join("beta");
    let secret_dir = srv_dir.path().join("secret");
    std::fs::create_dir_all(&alpha_dir).unwrap();
    std::fs::create_dir_all(&beta_dir).unwrap();
    std::fs::create_dir_all(&secret_dir).unwrap();
    std::fs::write(alpha_dir.join("hello.txt"), "from-alpha").unwrap();
    std::fs::write(secret_dir.join("top.txt"), "top-secret").unwrap();

    let (server, url, _admin_tok) = boot_server(srv_dir.path());
    server.store().save_project(&json!({ "id": "alpha", "name": "Alpha", "type": "local", "directory": alpha_dir.to_string_lossy() }));
    server.store().save_project(&json!({ "id": "beta", "name": "Beta", "type": "local", "directory": beta_dir.to_string_lossy() }));
    server.store().save_project(&json!({ "id": "secret", "name": "Secret", "type": "local", "directory": secret_dir.to_string_lossy() }));

    // 1. Server creates a scoped share exposing ONLY alpha and beta (read-only project config).
    let share = api::dispatch(
        &server,
        "remoteShareCreate",
        vec![json!({ "name": "Laptop", "projectIds": ["alpha", "beta"], "allProjects": false, "allowEditProject": false })],
    )
    .await
    .unwrap();
    let share_id = s(&share, "id").to_string();
    let share_tok = s(&share, "token").to_string();
    assert!(share_tok.starts_with("tcr_"));

    // Public config on server must NEVER expose share hashes.
    let pub_cfg = server.public_config();
    assert_eq!(pub_cfg["remoteShares"].as_array().unwrap().len(), 1);
    assert!(pub_cfg["remoteShares"][0].get("hash").is_none());

    // 2. Client probes remote with scoped share token: sees ONLY alpha & beta, never secret.
    let dl_dir = cli_dir.path().join("downloads");
    std::fs::create_dir_all(&dl_dir).unwrap();
    let client = boot_client(cli_dir.path(), Some(dl_dir.clone()));

    let probe = api::dispatch(&client, "remoteProbe", vec![json!({ "url": url, "token": share_tok })]).await.unwrap();
    assert_eq!(probe["ok"], json!(true));
    assert_eq!(probe["scoped"], json!(true));
    assert_eq!(probe["allowEditProject"], json!(false));
    let probed_ids: Vec<&str> = probe["projects"].as_array().unwrap().iter().map(|p| s(p, "id")).collect();
    assert_eq!(probed_ids, vec!["alpha", "beta"]);

    // 3. Server-side enforcement: direct HTTP calls for unshared project or admin methods are 403 Forbidden.
    let http = reqwest::Client::new();
    let forbidden = termclaw_remotes::remote_api_call(&http, &url, &share_tok, "filesList", vec![json!("secret"), json!("")]).await;
    assert!(forbidden.is_err() && forbidden.unwrap_err().contains("Forbidden"));
    let forbidden_admin = termclaw_remotes::remote_api_call(&http, &url, &share_tok, "updateSettings", vec![json!({})]).await;
    assert!(forbidden_admin.is_err() && forbidden_admin.unwrap_err().contains("Forbidden"));
    let forbidden_edit = termclaw_remotes::remote_api_call(&http, &url, &share_tok, "saveProject", vec![json!({"id": "alpha", "name": "Hacked"})]).await;
    assert!(forbidden_edit.is_err() && forbidden_edit.unwrap_err().contains("read-only"));

    // 4. Client saves remote selecting ONLY "alpha" (client-side subset of server's exposed projects).
    let saved = api::dispatch(
        &client,
        "remoteSave",
        vec![json!({ "name": "WorkBox", "url": url, "token": share_tok, "selectedProjects": ["alpha"] })],
    )
    .await
    .unwrap();
    let rid = s(&saved, "id").to_string();

    let snap = wait_for_remote_status(&client, &rid, "connected").await;
    assert_eq!(snap["availableProjects"].as_array().unwrap().len(), 2);
    assert_eq!(snap["projects"].as_array().unwrap().len(), 1);
    let ns_alpha = termclaw_remotes::make_id(&rid, "alpha");
    assert_eq!(snap["projects"][0]["id"], json!(ns_alpha));

    // 5. File browsing, read, write, upload & download proxy seamlessly to remote's alpha project.
    let listing = api::dispatch(&client, "filesList", vec![json!(ns_alpha), json!("")]).await.unwrap();
    assert!(listing["entries"].as_array().unwrap().iter().any(|e| s(e, "name") == "hello.txt"));
    let read = api::dispatch(&client, "filesRead", vec![json!(ns_alpha), json!(alpha_dir.join("hello.txt").to_string_lossy())]).await.unwrap();
    assert_eq!(read["content"], json!("from-alpha"));

    // Upload a local file from client -> remote alpha directory.
    let up_file = cli_dir.path().join("uploaded.txt");
    std::fs::write(&up_file, "hello-from-client").unwrap();
    api::dispatch(
        &client,
        "filesUpload",
        vec![json!(ns_alpha), json!([up_file.to_string_lossy()]), json!(alpha_dir.to_string_lossy()), json!("job1")],
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(alpha_dir.join("uploaded.txt")).unwrap(), "hello-from-client");

    // Download remote file from remote alpha -> client's downloads dir.
    api::dispatch(
        &client,
        "filesDownload",
        vec![json!(ns_alpha), json!([{"path": alpha_dir.join("hello.txt").to_string_lossy(), "type": "file", "size": 10}]), json!("job2")],
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read_to_string(dl_dir.join("hello.txt")).unwrap(), "from-alpha");

    // 6. Local setLayout stores layout locally without modifying remote project layout.
    api::dispatch(&client, "setLayout", vec![json!(ns_alpha), json!({ "mode": "tiles" })]).await.unwrap();
    assert_eq!(server.store().get_project("alpha").unwrap()["layout"]["mode"], json!("tabs"));
    let list_after = api::dispatch(&client, "remotesList", vec![]).await.unwrap();
    assert_eq!(list_after[0]["projects"][0]["layout"]["mode"], json!("tiles"));

    // 7. Toggle beta on via remoteSetProjects -> immediately visible without reconnecting.
    api::dispatch(&client, "remoteSetProjects", vec![json!(rid), json!(["alpha", "beta"])]).await.unwrap();
    let list_both = api::dispatch(&client, "remotesList", vec![]).await.unwrap();
    assert_eq!(list_both[0]["projects"].as_array().unwrap().len(), 2);

    // 8. Revoking the share on server immediately blocks further API calls.
    api::dispatch(&server, "remoteShareDelete", vec![json!(share_id)]).await.unwrap();
    let revoked = termclaw_remotes::remote_api_call(&http, &url, &share_tok, "remoteCatalog", vec![]).await;
    assert!(revoked.is_err());

    client.shutdown();
    server.shutdown();
}

#[tokio::test]
async fn live_sse_filters_unselected_projects_and_supports_editable_remote() {
    let srv_dir = tempfile::tempdir().unwrap();
    let cli_dir = tempfile::tempdir().unwrap();

    let (server, url, admin_tok) = boot_server(srv_dir.path());
    server.store().save_project(&json!({ "id": "p1", "name": "Shown", "type": "local" }));
    server.store().save_project(&json!({ "id": "p2", "name": "Hidden", "type": "local" }));

    let client = boot_client(cli_dir.path(), None);
    let mut rx = client.events.subscribe();

    let saved = api::dispatch(
        &client,
        "remoteSave",
        vec![json!({ "name": "MainServer", "url": url, "token": admin_tok, "selectedProjects": ["p1"] })],
    )
    .await
    .unwrap();
    let rid = s(&saved, "id").to_string();
    let _ = wait_for_remote_status(&client, &rid, "connected").await;
    // Give SSE connection a moment to attach.
    tokio::time::sleep(Duration::from_millis(150)).await;

    // Emit a session:opened + session:data on BOTH hidden p2 and shown p1.
    server.send("session:opened", json!({ "id": "s_hidden", "projectId": "p2", "name": "sh", "kind": "terminal", "status": "waiting" }));
    server.send("session:data", json!({ "id": "s_hidden", "data": "secret-output" }));
    server.send("session:opened", json!({ "id": "s_shown", "projectId": "p1", "name": "sh", "kind": "terminal", "status": "waiting" }));
    server.send("session:data", json!({ "id": "s_shown", "data": "visible-output" }));

    let want_sid = termclaw_remotes::make_id(&rid, "s_shown");
    let hidden_sid = termclaw_remotes::make_id(&rid, "s_hidden");
    let mut saw_shown_open = false;
    let mut saw_shown_data = false;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < deadline && !(saw_shown_open && saw_shown_data) {
        if let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await {
            if ev.channel == "session:opened" {
                assert_ne!(s(&ev.payload, "id"), hidden_sid, "unselected project session leaked!");
                if s(&ev.payload, "id") == want_sid {
                    saw_shown_open = true;
                }
            }
            if ev.channel == "session:data" {
                assert_ne!(s(&ev.payload, "id"), hidden_sid, "unselected project data leaked!");
                if s(&ev.payload, "id") == want_sid && s(&ev.payload, "data") == "visible-output" {
                    saw_shown_data = true;
                }
            }
        }
    }
    assert!(saw_shown_open && saw_shown_data, "expected rewritten SSE events for selected remote project");

    // getState().sessions includes the visible remote session, never the hidden one.
    let st = client.get_state();
    let sids: Vec<&str> = st["sessions"].as_array().unwrap().iter().map(|x| s(x, "id")).collect();
    assert!(sids.contains(&want_sid.as_str()));
    assert!(!sids.contains(&hidden_sid.as_str()));

    // With full admin token, saveProject proxies edits to remote p1.
    let ns_p1 = termclaw_remotes::make_id(&rid, "p1");
    let p1_obj = client.get_state()["remotes"][0]["projects"][0].clone();
    let mut edited = p1_obj.as_object().cloned().unwrap();
    edited.insert("name".into(), json!("Shown Renamed"));
    let saved_p = api::dispatch(&client, "saveProject", vec![Value::Object(edited)]).await.unwrap();
    assert_eq!(saved_p["id"], json!(ns_p1));
    assert_eq!(server.store().get_project("p1").unwrap()["name"], json!("Shown Renamed"));

    client.shutdown();
    server.shutdown();
}

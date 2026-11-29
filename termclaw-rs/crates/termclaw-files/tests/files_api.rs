//! Port of test/files.test.js (local projects) plus the main.js glue, through the API dispatcher.
use serde_json::{json, Value};
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use termclaw_core::api::dispatch;
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::platform::HeadlessPlatform;

fn setup() -> (tempfile::TempDir, Arc<Core>) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    let core = Core::new(data, Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[termclaw_files::register]);
    (dir, core)
}

fn add_project(core: &Arc<Core>, p: Value) -> String {
    let saved = core.store().save_project(&p);
    saved["id"].as_str().unwrap().to_string()
}

fn types(list: &Value) -> Vec<String> {
    list["entries"].as_array().unwrap().iter().map(|e| format!("{}:{}", e["type"].as_str().unwrap(), e["name"].as_str().unwrap())).collect()
}

fn canon(p: &Path) -> String {
    // the temp dir may sit behind a symlink (/var → /private/var); path.resolve does not follow links
    p.to_string_lossy().into_owned()
}

#[tokio::test]
async fn local_projects_list_upload_mkdir_exists_and_download() {
    let (root, core) = setup();
    let proj = root.path().join("proj");
    let src = root.path().join("src");
    let dl = root.path().join("dl");
    for d in [&proj, &src.join("folder"), &dl] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(src.join("a.txt"), "hello").unwrap();
    std::fs::write(src.join("folder").join("b.txt"), "B").unwrap();
    let pid = add_project(&core, json!({"name": "P", "type": "local", "directory": canon(&proj)}));
    let projs = canon(&proj);

    let up = dispatch(&core, "filesUpload", vec![json!(pid), json!([canon(&src.join("a.txt")), canon(&src.join("folder"))]), json!(projs), json!("job1")]).await.unwrap();
    assert_eq!(up["count"], 2);
    assert_eq!(dispatch(&core, "filesMkdir", vec![json!(pid), json!(projs), json!("new")]).await.unwrap(), Value::Null);

    let list = dispatch(&core, "filesList", vec![json!(pid), json!("")]).await.unwrap();
    assert_eq!(types(&list), vec!["dir:folder", "dir:new", "file:a.txt"]);
    assert_eq!(list["path"], json!(projs));
    let a = list["entries"].as_array().unwrap().iter().find(|e| e["name"] == "a.txt").unwrap().clone();
    assert_eq!(a["size"], 5);
    assert!(a["mtime"].as_f64().unwrap() > 1.6e12);

    let ex = dispatch(&core, "filesExists", vec![json!(pid), json!(projs), json!(["a.txt", "x", "../a.txt"])]).await.unwrap();
    assert_eq!(ex, json!(["a.txt"]));
    let e = dispatch(&core, "filesMkdir", vec![json!(pid), json!(projs), json!("../escape")]).await.unwrap_err();
    assert!(e.contains("Invalid"), "{e}");
    assert!(!root.path().join("escape").exists());

    // download (the dialog part is covered separately; the transfer itself through Files)
    let f = termclaw_files::project_files(&core, &pid).unwrap();
    let items = vec![json!({"path": canon(&proj.join("folder")), "type": "dir"}), json!({"path": canon(&proj.join("a.txt")), "type": "file", "size": 5})];
    let out = f.download(items, canon(&dl), None).await.unwrap();
    assert_eq!(out["saved"].as_array().unwrap().len(), 2);
    assert_eq!(std::fs::read_to_string(dl.join("folder").join("b.txt")).unwrap(), "B");
    assert_eq!(std::fs::read_to_string(dl.join("a.txt")).unwrap(), "hello");
}

#[tokio::test]
async fn local_read_write_truncation_binary_and_images() {
    let (root, core) = setup();
    let proj = root.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let pid = add_project(&core, json!({"name": "P", "type": "local", "directory": canon(&proj)}));
    let file = canon(&proj.join("conf.yml"));
    std::fs::write(&file, "a: 1\n").unwrap();

    let r = dispatch(&core, "filesRead", vec![json!(pid), json!(file)]).await.unwrap();
    assert_eq!(r["content"], "a: 1\n");
    assert_eq!(r["binary"], false);
    assert_eq!(r["truncated"], false);
    let w = dispatch(&core, "filesWrite", vec![json!(pid), json!(file), json!("b: 2\n")]).await.unwrap();
    assert_eq!(w["size"], 5);
    let r = dispatch(&core, "filesRead", vec![json!(pid), json!(file)]).await.unwrap();
    assert_eq!(r["content"], "b: 2\n");
    let e = dispatch(&core, "filesWrite", vec![json!(pid), json!(file), json!(5)]).await.unwrap_err();
    assert_eq!(e, "File content must be text");

    let f = termclaw_files::project_files(&core, &pid).unwrap();
    let big = canon(&proj.join("big.txt"));
    std::fs::write(&big, "x".repeat(200)).unwrap();
    let r = f.read(&json!(big), Some(50)).await.unwrap();
    assert_eq!(r["truncated"], true);
    assert_eq!(r["size"], 200);
    assert_eq!(r["content"].as_str().unwrap().len(), 50);

    let bin = canon(&proj.join("x.bin"));
    std::fs::write(&bin, [1u8, 0, 2, 3]).unwrap();
    let r = dispatch(&core, "filesRead", vec![json!(pid), json!(bin)]).await.unwrap();
    assert_eq!(r["binary"], true);
    assert_eq!(r["content"], "");
    assert_eq!(r["dataUrl"], "");

    let png = canon(&proj.join("p.png"));
    std::fs::write(&png, [0x89u8, b'P', b'N', b'G', 0, 1]).unwrap();
    let r = dispatch(&core, "filesRead", vec![json!(pid), json!(png)]).await.unwrap();
    assert_eq!(r["mime"], "image/png");
    assert!(r["dataUrl"].as_str().unwrap().starts_with("data:image/png;base64,"));

    let e = dispatch(&core, "filesRead", vec![json!(pid), json!(canon(&proj))]).await.unwrap_err();
    assert_eq!(e, "Not a regular file");
    let e = dispatch(&core, "filesRead", vec![json!(pid), json!("")]).await.unwrap_err();
    assert_eq!(e, "File path is missing");
}

#[tokio::test]
async fn references_dialogs_and_drop_target() {
    let (root, core) = setup();
    let pid = add_project(&core, json!({"name": "P", "type": "local", "directory": canon(root.path())}));
    assert_eq!(dispatch(&core, "filesList", vec![json!("nope"), json!("")]).await.unwrap_err(), "unknown project");
    assert_eq!(dispatch(&core, "filesList", vec![json!(format!("{pid}@nohost")), json!("")]).await.unwrap_err(), "unknown host");
    assert_eq!(dispatch(&core, "filesList", vec![json!(format!("{pid}@vol:bad/x")), json!("")]).await.unwrap_err(), "Invalid Docker volume name");
    let e = dispatch(&core, "filesMkdir", vec![json!(format!("{pid}@vol:data")), json!("/"), json!("x")]).await.unwrap_err();
    assert_eq!(e, "Docker volumes are read-only");

    // headless: dialogs fail
    assert!(dispatch(&core, "filesPickUpload", vec![]).await.unwrap_err().contains("headless"));
    assert!(dispatch(&core, "filesDownload", vec![json!(pid), json!([]), json!("j")]).await.unwrap_err().contains("headless"));

    // drop target: no sessions manager wired → not a terminal session
    assert_eq!(dispatch(&core, "filesDropTarget", vec![json!("s1")]).await.unwrap_err(), "not a terminal session");
    let pid2 = pid.clone();
    termclaw_files::set_session_lookup(&core, move |id| match id {
        "s1" => Some(json!({"id": "s1", "kind": "terminal", "projectId": pid2})),
        "s2" => Some(json!({"id": "s2", "kind": "terminal", "shell": true, "projectId": "p9"})),
        "s3" => Some(json!({"id": "s3", "kind": "agent"})),
        _ => None,
    });
    let t = dispatch(&core, "filesDropTarget", vec![json!("s1")]).await.unwrap();
    assert_eq!(t, json!({"projectId": pid, "dir": canon(root.path()), "label": "this computer", "remote": false}));
    let t = dispatch(&core, "filesDropTarget", vec![json!("s2")]).await.unwrap();
    assert_eq!(t, json!({"projectId": "p9", "dir": "", "label": "local", "remote": false}));
    assert_eq!(dispatch(&core, "filesDropTarget", vec![json!("s3")]).await.unwrap_err(), "not a terminal session");
}

#[tokio::test]
async fn progress_is_throttled_and_needs_a_job_id() {
    let (_root, core) = setup();
    let mut rx = core.events.subscribe();
    let none = termclaw_files::progress(&core, Value::Null);
    none(10, 10);
    let p = termclaw_files::progress(&core, json!("job"));
    p(1, 100); // sent (first)
    p(2, 100); // throttled
    p(100, 100); // sent (done)
    let mut got = vec![];
    while let Ok(Ok(ev)) = tokio::time::timeout(Duration::from_millis(100), rx.recv()).await {
        if ev.channel == "files:progress" {
            got.push(ev.payload);
        }
    }
    assert_eq!(got, vec![json!({"jobId": "job", "done": 1, "total": 100}), json!({"jobId": "job", "done": 100, "total": 100})]);
}

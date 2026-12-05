//! File browser module (port of files.js plus the file glue of main.js): list, read, write, upload and
//! download files on a project's machine (local, SSH, WSL) or inside a Docker volume (read-only).
pub mod files;

pub use files::{docker_volume_files_for, files_for, Files};

use serde_json::{json, Value};
use std::path::Path;
use std::sync::{Arc, Mutex};
use termclaw_core::api::{ApiResult, Args, Registry};
use termclaw_core::connect::host_session_project;
use termclaw_core::util::{self, get, s};
use termclaw_core::core::Core;

/// Looks up a live session by id (the session's JSON: kind, shell, projectId, hostId, id, cwd, tmuxName).
pub type SessionLookup = dyn Fn(&str) -> Option<Value> + Send + Sync;

#[derive(Default)]
struct SessionLookupSlot(Mutex<Option<Arc<SessionLookup>>>);

/// TODO(sessions): the sessions crate must call this so `filesDropTarget` can find terminal sessions.
/// Until then `filesDropTarget` answers "not a terminal session".
pub fn set_session_lookup(core: &Arc<Core>, f: impl Fn(&str) -> Option<Value> + Send + Sync + 'static) {
    *core.ext(SessionLookupSlot::default).0.lock().unwrap() = Some(Arc::new(f));
}

fn session_lookup(core: &Arc<Core>) -> Option<Arc<SessionLookup>> {
    core.try_ext::<SessionLookupSlot>().and_then(|s| s.0.lock().unwrap().clone())
}

/// The project behind a file browser reference ("<project>" / "<project>@<host>" / "<project>@vol:<name>").
pub fn file_project(core: &Arc<Core>, r: &str) -> Option<Value> {
    core.store().get_session_project(r.split('@').next().unwrap_or(""))
}

/// File access for a reference: project id, "<project id>@<host id>" or "<project id>@vol:<volume>".
pub fn project_files(core: &Arc<Core>, r: &str) -> Result<Files, String> {
    let (project_id, target) = match r.find('@') {
        Some(i) => (&r[..i], &r[i + 1..]),
        None => (r, ""),
    };
    let store = core.store();
    let p = store.get_session_project(project_id).ok_or("unknown project")?;
    let project_host = || {
        let hid = s(&p, "hostId");
        if hid.is_empty() {
            None
        } else {
            store.get_host(hid).cloned()
        }
    };
    if let Some(vol) = target.strip_prefix("vol:") {
        return docker_volume_files_for(&p, project_host().as_ref(), vol);
    }
    if !target.is_empty() {
        let host = store.get_host(target).cloned().ok_or("unknown host")?;
        return files_for(&host_session_project(&p, &host), Some(&host));
    }
    files_for(&p, project_host().as_ref())
}

/// Progress of a file transfer as `files:progress` events, at most every 200 ms (always at the end).
pub fn progress(core: &Arc<Core>, job_id: Value) -> impl Fn(u64, u64) + Send + Sync {
    let core = core.clone();
    let last = Mutex::new(0u64);
    move |done, total| {
        if !util::truthy(&job_id) {
            return;
        }
        let now = util::now_ms() as u64;
        let mut l = last.lock().unwrap();
        if now.saturating_sub(*l) < 200 && done < total {
            return;
        }
        *l = now;
        drop(l);
        core.send("files:progress", json!({"jobId": job_id, "done": done, "total": total}));
    }
}

fn basename(p: &str) -> String {
    Path::new(p).file_name().map(|b| b.to_string_lossy().into_owned()).unwrap_or_default()
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().map(util::js_string).collect()).unwrap_or_default()
}

async fn on_blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T, String> + Send + 'static) -> Result<T, String> {
    tokio::task::spawn_blocking(f).await.map_err(|e| e.to_string())?
}

async fn drop_target(core: Arc<Core>, a: Args) -> ApiResult {
    let sid = a.str(0);
    let sess = session_lookup(&core).and_then(|f| f(&sid));
    let Some(sess) = sess.filter(|x| s(x, "kind") == "terminal") else {
        return Err("not a terminal session".into());
    };
    // A local shell gets the dropped paths as text, like a local project.
    if util::truthy(get(&sess, "shell")) {
        return Ok(json!({"projectId": get(&sess, "projectId"), "dir": "", "label": "local", "remote": false}));
    }
    let pid = util::js_string(get(&sess, "projectId"));
    let hid = s(&sess, "hostId");
    let r = if hid.is_empty() { pid } else { format!("{pid}@{hid}") };
    let f = project_files(&core, &r)?;
    let dir = f.session_cwd(&sess).await?;
    Ok(json!({"projectId": r, "dir": dir, "label": f.label(), "remote": !f.is_local()}))
}

pub fn register(_core: &Arc<Core>, reg: &mut Registry) {
    reg.r#async("filesList", |c, a| async move { project_files(&c, &a.str(0))?.list(&a.str(1)).await });
    reg.r#async("filesRead", |c, a| async move { project_files(&c, &a.str(0))?.read(a.get(1), None).await });
    reg.r#async("filesWrite", |c, a| async move { project_files(&c, &a.str(0))?.write(a.get(1), a.get(2)).await });
    // Where a file dropped onto this terminal goes: the shell's current directory.
    reg.r#async("filesDropTarget", drop_target);
    reg.r#async("filesExists", |c, a| async move {
        let names = a.get(2).as_array().cloned().unwrap_or_default();
        project_files(&c, &a.str(0))?.exists(&a.str(1), &names).await
    });
    reg.r#async("filesMkdir", |c, a| async move {
        project_files(&c, &a.str(0))?.mkdir(&a.str(1), a.get(2)).await?;
        Ok(Value::Null)
    });
    reg.r#async("filesUpload", |c, a| async move {
        let r = a.str(0);
        let p = file_project(&c, &r).unwrap_or(Value::Null);
        let local_paths = str_list(a.get(1));
        let dir = a.value(2);
        let tick = progress(&c, a.value(3));
        let out = project_files(&c, &r)?.upload(local_paths.clone(), dir.clone(), Some(&tick)).await?;
        let names: Vec<String> = local_paths.iter().map(|x| basename(x)).collect();
        c.audit("app", "files.upload", format!("{}: {} → {}", util::js_string(get(&p, "name")), names.join(", "), util::js_string(&dir)));
        Ok(out)
    });
    reg.r#async("filesPickUpload", |c, _a| async move {
        let files = on_blocking(move || c.platform.open_file_dialog("", true)).await?;
        Ok(json!(files.iter().map(|p| p.to_string_lossy().into_owned()).collect::<Vec<_>>()))
    });
    // items: [{path, type, size}]; asks for the local folder (default: Downloads).
    reg.r#async("filesDownload", |c, a| async move {
        let c2 = c.clone();
        let dir = on_blocking(move || {
            let def = c2.platform.downloads_dir().to_string_lossy().into_owned();
            c2.platform.open_dir_dialog("Download to folder", &def)
        })
        .await?;
        let Some(dir) = dir.map(|d| d.to_string_lossy().into_owned()).filter(|d| !d.is_empty()) else {
            return Ok(Value::Null);
        };
        let r = a.str(0);
        let p = file_project(&c, &r).unwrap_or(Value::Null);
        let items = a.get(1).as_array().cloned().unwrap_or_default();
        let tick = progress(&c, a.value(2));
        let out = project_files(&c, &r)?.download(items.clone(), dir.clone(), Some(&tick)).await?;
        let paths: Vec<String> = items.iter().map(|i| util::js_string(get(i, "path"))).collect();
        c.audit("app", "files.download", format!("{}: {} → {}", util::js_string(get(&p, "name")), paths.join(", "), dir));
        Ok(out)
    });
    // Single-file base64 transfer for remote TermClaw proxying (up to 7 MiB raw per file).
    reg.r#async("filesPutBase64", |c, a| async move {
        use base64::Engine;
        let r = a.str(0);
        let dir = a.value(1);
        let name = a.str(2);
        if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
            return Err("Invalid file name".into());
        }
        let b64 = a.str(3);
        let bytes = base64::engine::general_purpose::STANDARD.decode(b64.as_bytes()).map_err(|e| format!("Invalid base64: {e}"))?;
        let stage = c.platform.temp_dir().join(format!("termclaw-xfer-{}", util::uid()));
        std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
        let file = stage.join(&name);
        let write_res = std::fs::write(&file, &bytes);
        let res = match write_res {
            Ok(()) => project_files(&c, &r)?.upload(vec![file.to_string_lossy().into_owned()], dir, None).await,
            Err(e) => Err(e.to_string()),
        };
        let _ = std::fs::remove_dir_all(&stage);
        res
    });
    reg.r#async("filesGetBase64", |c, a| async move {
        use base64::Engine;
        const MAX_XFER: u64 = 7 * 1024 * 1024;
        let r = a.str(0);
        let path = a.str(1);
        if path.is_empty() {
            return Err("File path required".into());
        }
        let stage = c.platform.temp_dir().join(format!("termclaw-xfer-{}", util::uid()));
        std::fs::create_dir_all(&stage).map_err(|e| e.to_string())?;
        let dl = project_files(&c, &r)?
            .download(vec![json!({"path": path, "type": "file"})], stage.to_string_lossy().into_owned(), None)
            .await;
        let out = match dl {
            Ok(_) => {
                let mut found = None;
                if let Ok(entries) = std::fs::read_dir(&stage) {
                    for e in entries.flatten() {
                        if e.path().is_file() {
                            found = Some(e.path());
                            break;
                        }
                    }
                }
                match found {
                    Some(f) => {
                        let meta = std::fs::metadata(&f).map_err(|e| e.to_string())?;
                        if meta.len() > MAX_XFER {
                            Err(format!("File too large for remote download ({} bytes, limit {} bytes)", meta.len(), MAX_XFER))
                        } else {
                            let bytes = std::fs::read(&f).map_err(|e| e.to_string())?;
                            let name = f.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                            Ok(json!({
                                "name": name,
                                "size": bytes.len(),
                                "base64": base64::engine::general_purpose::STANDARD.encode(&bytes),
                            }))
                        }
                    }
                    None => Err("Downloaded file not found".into()),
                }
            }
            Err(e) => Err(e),
        };
        let _ = std::fs::remove_dir_all(&stage);
        out
    });
}

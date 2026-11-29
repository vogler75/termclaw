//! TermClaw desktop app: a Tauri shell around the unmodified renderer bundle and the Rust core
//! (replaces `src/main/main.js` + `preload.js`).
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod platform;
mod shell;

use platform::{show_main, TauriPlatform};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tauri::ipc::{Channel, InvokeBody, Request, Response};
use tauri::{AppHandle, DragDropEvent, Emitter, Manager, RunEvent, State, WindowEvent};
use termclaw_core::api;
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::{images, store};

struct AppState {
    core: Arc<Core>,
    data_channel: Arc<Mutex<Option<Channel<Value>>>>,
    transport: &'static str,
}

#[tauri::command]
async fn api_call(state: State<'_, AppState>, method: String, args: Vec<Value>) -> Result<Value, String> {
    let core = state.core.clone();
    api::dispatch(&core, &method, args).await
}

/// Raw binary body (no JSON number array); the MIME type travels in the x-mime header.
#[tauri::command]
async fn save_image(state: State<'_, AppState>, request: Request<'_>) -> Result<String, String> {
    let InvokeBody::Raw(bytes) = request.body() else { return Err("saveImage expects a binary body".into()) };
    let mime = request.headers().get("x-mime").and_then(|v| v.to_str().ok()).unwrap_or("");
    let dir = state.core.platform.temp_dir().join("termclaw-paste");
    images::save_image(&dir, bytes, mime).map(|p| p.display().to_string())
}

#[tauri::command]
async fn read_clipboard() -> Result<Value, String> {
    let mut c = arboard::Clipboard::new().map_err(|e| e.to_string())?;
    let files: Vec<String> = c.get().file_list().unwrap_or_default().into_iter().map(|p| p.display().to_string()).collect();
    let text = c.get_text().ok().filter(|t| !t.is_empty());
    let has_image = files.is_empty() && text.is_none() && c.get_image().is_ok();
    Ok(json!({ "text": text, "files": files, "hasImage": has_image }))
}

#[tauri::command]
async fn read_clipboard_image() -> Result<Response, String> {
    let img = arboard::Clipboard::new().and_then(|mut c| c.get_image()).map_err(|e| e.to_string())?;
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, img.width as u32, img.height as u32);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut w = enc.write_header().map_err(|e| e.to_string())?;
        w.write_image_data(&img.bytes).map_err(|e| e.to_string())?;
    }
    Ok(Response::new(out))
}

#[tauri::command]
fn data_transport(state: State<'_, AppState>) -> &'static str {
    state.transport
}

#[tauri::command]
fn subscribe_data(state: State<'_, AppState>, channel: Channel<Value>) {
    *state.data_channel.lock().unwrap() = Some(channel);
}

/// Renderer-side errors end up in the app log.
#[tauri::command]
fn renderer_log(line: String) {
    eprintln!("[renderer] {line}");
}

fn drag_payload(kind: &str, paths: Option<&Vec<std::path::PathBuf>>, pos: Option<(f64, f64)>) -> Value {
    let (x, y) = pos.unwrap_or((0.0, 0.0));
    json!({
        "kind": kind,
        "paths": paths.map(|ps| ps.iter().map(|p| p.display().to_string()).collect::<Vec<_>>()),
        "x": x, "y": y,
    })
}

/// Core events → the webview (`event` {channel, payload}); `session:data` optionally on a Channel.
fn spawn_event_bridge(app: AppHandle, core: &Arc<Core>, data_channel: Arc<Mutex<Option<Channel<Value>>>>) {
    let mut rx = core.events.subscribe();
    std::thread::Builder::new()
        .name("event-bridge".into())
        .spawn(move || loop {
            match rx.blocking_recv() {
                Ok(ev) => {
                    if ev.channel == "session:data" {
                        if let Some(ch) = data_channel.lock().unwrap().as_ref() {
                            if ch.send(ev.payload.clone()).is_ok() {
                                continue;
                            }
                        }
                    }
                    let _ = app.emit("event", json!({ "channel": ev.channel, "payload": ev.payload }));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(n)) => eprintln!("[termclaw] event bridge lagged, {n} events dropped"),
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            }
        })
        .expect("spawn event bridge");
}

fn main() {
    let argv: Vec<String> = std::env::args().collect();
    let cli = CliOptions::parse(&argv);
    let transport: &'static str = if std::env::var("TERMCLAW_DATA_TRANSPORT").as_deref() == Ok("channel") { "channel" } else { "event" };

    let platform = Arc::new(TauriPlatform::default());
    // The core (and every module timer it starts) lives on Tauri's tokio runtime.
    let rt = tauri::async_runtime::handle();
    let guard = rt.inner().enter();
    let core = termclaw_modules::boot(store::data_dir(), platform.clone(), cli.clone());
    drop(guard);
    let _ = platform.core.set(Arc::downgrade(&core));

    let mut builder = tauri::Builder::default();
    if std::env::var_os("TERMCLAW_USER_DATA").is_none() {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, _argv, _cwd| show_main(app)));
    }
    let data_channel: Arc<Mutex<Option<Channel<Value>>>> = Arc::default();
    let bg_notified = Arc::new(AtomicBool::new(false));

    let app = builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(AppState { core: core.clone(), data_channel: data_channel.clone(), transport })
        .invoke_handler(tauri::generate_handler![api_call, save_image, read_clipboard, read_clipboard_image, data_transport, subscribe_data, renderer_log])
        .setup({
            let (core, platform, data_channel) = (core.clone(), platform.clone(), data_channel.clone());
            move |app| {
                let handle = app.handle().clone();
                let _ = platform.app.set(handle.clone());
                spawn_event_bridge(handle.clone(), &core, data_channel);
                shell::build_menu(&handle)?;
                let _g = tauri::async_runtime::handle().inner().enter();
                termclaw_modules::start_servers(&core);
                shell::sync_tray(&handle, &core);
                let start_hidden = core.cli.headless || {
                    let st = core.store();
                    termclaw_core::util::truthy(&st.settings()["web"]["startHidden"])
                };
                shell::create_window(&handle, !start_hidden)?;
                termclaw_modules::restore_sessions(&core);
                Ok(())
            }
        })
        .on_menu_event({
            let core = core.clone();
            move |app, event| shell::on_menu(app, &core, event.id().as_ref())
        })
        .on_window_event({
            let (core, platform) = (core.clone(), platform.clone());
            move |window, event| match event {
                WindowEvent::Focused(f) => platform.focused.store(*f, Ordering::Relaxed),
                WindowEvent::CloseRequested { api, .. } => {
                    if shell::QUITTING.load(Ordering::SeqCst) {
                        return;
                    }
                    if core.is_background_mode() {
                        // Background mode: the window hides, sessions and the Web UI keep running.
                        api.prevent_close();
                        let _ = window.hide();
                        if !bg_notified.swap(true, Ordering::SeqCst) {
                            let info = core.web_status_info();
                            let body = if info["running"] == json!(true) {
                                format!("Web UI is available at {}. Click the tray icon to reopen.", info["url"].as_str().unwrap_or_default())
                            } else {
                                "Click the tray icon in the taskbar to reopen or quit.".to_string()
                            };
                            core.notify("TermClaw is running in the background", &body, None);
                        }
                    } else if cfg!(target_os = "macos") {
                        // macOS keeps the app alive without windows; the dock icon reopens it.
                        api.prevent_close();
                        let _ = window.hide();
                    } else {
                        shell::quit(window.app_handle());
                    }
                }
                WindowEvent::DragDrop(d) => {
                    let scale = window.scale_factor().unwrap_or(1.0);
                    let logical = |p: &tauri::PhysicalPosition<f64>| {
                        let l = p.to_logical::<f64>(scale);
                        (l.x, l.y)
                    };
                    let payload = match d {
                        DragDropEvent::Enter { paths, position } => drag_payload("enter", Some(paths), Some(logical(position))),
                        DragDropEvent::Over { position } => drag_payload("over", None, Some(logical(position))),
                        DragDropEvent::Drop { paths, position } => drag_payload("drop", Some(paths), Some(logical(position))),
                        DragDropEvent::Leave => drag_payload("leave", None, None),
                        _ => return,
                    };
                    let _ = window.emit("native-drag", payload);
                }
                _ => {}
            }
        })
        .build(tauri::generate_context!())
        .expect("build tauri app");

    let shut_down = AtomicBool::new(false);
    app.run(move |app, event| match event {
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main(app),
        RunEvent::ExitRequested { api, code, .. } => {
            // Closing the last window must not quit in background mode (or on macOS).
            if code.is_none() && !shell::QUITTING.load(Ordering::SeqCst) && (core.is_background_mode() || cfg!(target_os = "macos")) {
                api.prevent_exit();
            }
        }
        RunEvent::Exit => {
            if !shut_down.swap(true, Ordering::SeqCst) {
                core.shutdown();
            }
            let _ = app;
        }
        _ => {}
    });
}

//! Window, application menu and tray (port of createWindow/buildMenu/syncTray in main.js).
use crate::platform::{open_with_system, show_main};
use serde_json::{json, Value};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::webview::NewWindowResponse;
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use termclaw_core::api;
use termclaw_core::core::Core;

const TRAY_ID: &str = "main";

/// The app's own pages (tauri://localhost on macOS/Linux, http://tauri.localhost on Windows).
fn is_app_url(url: &tauri::Url) -> bool {
    url.scheme() == "tauri" || url.host_str() == Some("tauri.localhost") || url.scheme() == "about" || url.scheme() == "data"
}

fn open_if_web(url: &tauri::Url) {
    if url.scheme() == "http" || url.scheme() == "https" {
        let _ = open_with_system(url.as_str());
    }
}

pub fn create_window(app: &AppHandle, visible: bool) -> tauri::Result<()> {
    WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title("TermClaw")
        .inner_size(1400.0, 900.0)
        .min_inner_size(800.0, 500.0)
        .background_color(tauri::window::Color(0x14, 0x14, 0x14, 0xff))
        .visible(visible)
        // Links clicked in terminals open in the system browser, never inside the app window.
        .on_navigation(|url| {
            if is_app_url(url) {
                return true;
            }
            open_if_web(url);
            false
        })
        .on_new_window(|url, _features| {
            open_if_web(&url);
            NewWindowResponse::Deny
        })
        .build()?;
    Ok(())
}

pub fn build_menu(app: &AppHandle) -> tauri::Result<()> {
    let is_mac = cfg!(target_os = "macos");
    let file = SubmenuBuilder::new(app, "File")
        .item(&MenuItemBuilder::with_id("export-config", "Export configuration…").build(app)?)
        .item(&MenuItemBuilder::with_id("import-config", "Import configuration…").build(app)?)
        .separator();
    let file = if is_mac { file.close_window() } else { file.item(&MenuItemBuilder::with_id("quit", "Quit").accelerator("CmdOrCtrl+Q").build(app)?) }.build()?;
    // Paste is a custom item so the shortcut drives the bridge (which sees file lists and images).
    // The predefined Copy accelerator would take Ctrl+C away from the PTY on Windows/Linux.
    let paste = MenuItemBuilder::with_id("paste", "Paste").accelerator("CmdOrCtrl+V").build(app)?;
    let edit = SubmenuBuilder::new(app, "Edit").undo().redo().separator().cut();
    let edit = if is_mac {
        edit.copy()
    } else {
        edit.item(&MenuItemBuilder::with_id("copy", "Copy").build(app)?)
    };
    let edit = edit.item(&paste).select_all().build()?;
    let view = SubmenuBuilder::new(app, "View")
        .item(&MenuItemBuilder::with_id("reload", "Reload").accelerator("CmdOrCtrl+R").build(app)?)
        .item(&MenuItemBuilder::with_id("devtools", "Toggle Developer Tools").accelerator(if is_mac { "Alt+Cmd+I" } else { "Ctrl+Shift+I" }).build(app)?)
        .separator()
        .fullscreen()
        .build()?;
    let window = SubmenuBuilder::new(app, "Window").minimize().maximize().separator().close_window().build()?;
    let mut menu = MenuBuilder::new(app);
    if is_mac {
        let app_menu = SubmenuBuilder::new(app, "TermClaw")
            .about(None)
            .separator()
            .services()
            .separator()
            .hide()
            .hide_others()
            .show_all()
            .separator()
            .item(&MenuItemBuilder::with_id("quit", "Quit TermClaw").accelerator("Cmd+Q").build(app)?)
            .build()?;
        menu = menu.item(&app_menu);
    }
    app.set_menu(menu.item(&file).item(&edit).item(&view).item(&window).build()?)?;
    Ok(())
}

pub fn on_menu(app: &AppHandle, core: &Arc<Core>, id: &str) {
    let call = |method: &'static str, args: Vec<Value>| {
        let core = core.clone();
        tauri::async_runtime::spawn(async move {
            if let Err(e) = api::dispatch(&core, method, args).await {
                eprintln!("[termclaw] {method}: {e}");
            }
        });
    };
    match id {
        "export-config" => call("exportConfig", vec![]),
        "import-config" => call("importConfig", vec![json!(false)]),
        "copy" => {
            let _ = app.emit("native-copy", ());
        }
        "paste" => {
            let _ = app.emit("native-paste", ());
        }
        "reload" => {
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.reload();
            }
        }
        "devtools" => {
            if let Some(w) = app.get_webview_window("main") {
                if w.is_devtools_open() {
                    w.close_devtools();
                } else {
                    w.open_devtools();
                }
            }
        }
        "tray-show" => show_main(app),
        "tray-open-web" => {
            let url = termclaw_modules::login_url(core);
            if !url.is_empty() {
                let _ = open_with_system(&url);
            }
        }
        "tray-copy-web" => core.platform.copy_text(&termclaw_modules::login_url(core)),
        "quit" | "tray-quit" => quit(app),
        _ => {}
    }
}

/// Quitting through the menu/tray: no background-hide on the way out.
pub static QUITTING: AtomicBool = AtomicBool::new(false);

pub fn quit(app: &AppHandle) {
    QUITTING.store(true, Ordering::SeqCst);
    app.exit(0);
}

/// The tray exists only in background mode (main.js syncTray). Must run on the main thread.
pub fn sync_tray(app: &AppHandle, core: &Arc<Core>) {
    if !core.is_background_mode() {
        let _ = app.remove_tray_by_id(TRAY_ID);
        return;
    }
    let info = core.web_status_info();
    let running = info["running"] == json!(true);
    let build_menu = || -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
        let mut m = MenuBuilder::new(app).item(&MenuItemBuilder::with_id("tray-show", "Show TermClaw").build(app)?);
        if running {
            let url = info["url"].as_str().unwrap_or_default();
            m = m
                .item(&MenuItemBuilder::with_id("tray-open-web", format!("Open Web UI ({url})")).build(app)?)
                .item(&MenuItemBuilder::with_id("tray-copy-web", "Copy Web UI URL (with token)").build(app)?);
        }
        m.separator().item(&MenuItemBuilder::with_id("tray-quit", "Quit TermClaw").build(app)?).build()
    };
    let menu = match build_menu() {
        Ok(m) => m,
        Err(e) => {
            eprintln!("[termclaw] tray menu: {e}");
            return;
        }
    };
    if let Some(tray) = app.tray_by_id(TRAY_ID) {
        let _ = tray.set_menu(Some(menu));
        return;
    }
    let Some(icon) = app.default_window_icon().cloned() else {
        eprintln!("[termclaw] tray unavailable: no icon");
        return;
    };
    let r = TrayIconBuilder::with_id(TRAY_ID)
        .icon(icon)
        .tooltip("TermClaw — click to open")
        .menu(&menu)
        // Windows: left click opens the window, right click shows the menu (like Electron).
        .show_menu_on_left_click(!cfg!(windows))
        .on_tray_icon_event(|tray, ev| match ev {
            TrayIconEvent::Click { button: MouseButton::Left, button_state: MouseButtonState::Up, .. } if cfg!(windows) => show_main(tray.app_handle()),
            TrayIconEvent::DoubleClick { button: MouseButton::Left, .. } => show_main(tray.app_handle()),
            _ => {}
        })
        .build(app);
    if let Err(e) = r {
        eprintln!("[termclaw] tray unavailable: {e}");
    }
}

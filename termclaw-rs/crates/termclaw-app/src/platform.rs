//! [`HostPlatform`] for the desktop app: dialogs, notifications, clipboard, tray and window focus.
use serde_json::Value;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock, Weak};
use tauri::{AppHandle, Emitter, Manager};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_notification::NotificationExt;
use termclaw_core::core::Core;
use termclaw_core::platform::{HostPlatform, PResult};

#[derive(Default)]
pub struct TauriPlatform {
    pub app: OnceLock<AppHandle>,
    pub core: OnceLock<Weak<Core>>,
    pub focused: AtomicBool,
}

impl TauriPlatform {
    fn app(&self) -> Option<&AppHandle> {
        self.app.get()
    }
    fn core(&self) -> Option<Arc<Core>> {
        self.core.get().and_then(Weak::upgrade)
    }
}

/// System opener without a shell (`open` / `explorer` / `xdg-open`).
pub fn open_with_system(target: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    let mut cmd = std::process::Command::new("open");
    #[cfg(windows)]
    let mut cmd = {
        let mut c = std::process::Command::new("rundll32");
        c.arg("url.dll,FileProtocolHandler");
        c
    };
    #[cfg(all(unix, not(target_os = "macos")))]
    let mut cmd = std::process::Command::new("xdg-open");
    cmd.arg(target).spawn().map(|_| ()).map_err(|e| e.to_string())
}

pub fn show_main(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn with_default(builder: tauri_plugin_dialog::FileDialogBuilder<tauri::Wry>, default_path: &str) -> tauri_plugin_dialog::FileDialogBuilder<tauri::Wry> {
    if default_path.is_empty() {
        return builder;
    }
    let p = PathBuf::from(default_path);
    if p.is_dir() {
        return builder.set_directory(p);
    }
    let mut b = builder;
    if let Some(dir) = p.parent().filter(|d| !d.as_os_str().is_empty()) {
        b = b.set_directory(dir);
    }
    if let Some(name) = p.file_name() {
        b = b.set_file_name(name.to_string_lossy());
    }
    b
}

impl HostPlatform for TauriPlatform {
    fn open_external(&self, url: &str) {
        if url.starts_with("http://") || url.starts_with("https://") {
            if let Err(e) = open_with_system(url) {
                eprintln!("[termclaw] openExternal: {e}");
            }
        }
    }

    fn open_path(&self, path: &str) -> String {
        if !std::path::Path::new(path).exists() {
            return format!("Path does not exist: {path}");
        }
        #[cfg(windows)]
        let r = std::process::Command::new("explorer").arg(path).spawn().map(|_| ()).map_err(|e| e.to_string());
        #[cfg(not(windows))]
        let r = open_with_system(path);
        r.err().unwrap_or_default()
    }

    fn show_in_folder(&self, path: &str) {
        #[cfg(target_os = "macos")]
        let r = std::process::Command::new("open").arg("-R").arg(path).spawn();
        #[cfg(windows)]
        let r = std::process::Command::new("explorer").arg(format!("/select,{path}")).spawn();
        #[cfg(all(unix, not(target_os = "macos")))]
        let r = std::process::Command::new("xdg-open")
            .arg(std::path::Path::new(path).parent().unwrap_or(std::path::Path::new("/")))
            .spawn();
        if let Err(e) = r {
            eprintln!("[termclaw] showInFolder: {e}");
        }
    }

    fn copy_text(&self, text: &str) {
        if let Err(e) = arboard::Clipboard::new().and_then(|mut c| c.set_text(text.to_string())) {
            eprintln!("[termclaw] clipboard: {e}");
        }
    }

    fn trigger_paste(&self) {
        if let Some(app) = self.app() {
            let _ = app.emit("native-paste", ());
        }
    }

    fn save_dialog(&self, title: &str, default_path: &str) -> PResult<Option<PathBuf>> {
        let app = self.app().ok_or("window not ready")?;
        let b = with_default(app.dialog().file().set_title(title), default_path);
        match b.blocking_save_file() {
            Some(p) => p.into_path().map(Some).map_err(|e| e.to_string()),
            None => Ok(None),
        }
    }

    fn open_file_dialog(&self, title: &str, multi: bool) -> PResult<Vec<PathBuf>> {
        let app = self.app().ok_or("window not ready")?;
        let b = app.dialog().file().set_title(title);
        let picked = if multi { b.blocking_pick_files().unwrap_or_default() } else { b.blocking_pick_file().into_iter().collect() };
        picked.into_iter().map(|p| p.into_path().map_err(|e| e.to_string())).collect()
    }

    fn open_dir_dialog(&self, title: &str, default_path: &str) -> PResult<Option<PathBuf>> {
        let app = self.app().ok_or("window not ready")?;
        let mut b = app.dialog().file().set_title(title);
        if !default_path.is_empty() && std::path::Path::new(default_path).is_dir() {
            b = b.set_directory(default_path);
        }
        match b.blocking_pick_folder() {
            Some(p) => p.into_path().map(Some).map_err(|e| e.to_string()),
            None => Ok(None),
        }
    }

    /// Click actions are not supported by the Tauri notification plugin on desktop (documented deviation).
    fn notify(&self, title: &str, body: &str, _on_click: Option<(String, Value)>) {
        if let Some(app) = self.app() {
            if let Err(e) = app.notification().builder().title(title).body(body).show() {
                eprintln!("[termclaw] notification: {e}");
            }
        }
    }

    fn request_attention(&self) {
        if let Some(app) = self.app() {
            let app2 = app.clone();
            let _ = app.run_on_main_thread(move || {
                show_main(&app2);
                if let Some(w) = app2.get_webview_window("main") {
                    let _ = w.request_user_attention(Some(tauri::UserAttentionType::Informational));
                }
            });
        }
    }

    fn sync_tray(&self) {
        if let (Some(app), Some(core)) = (self.app(), self.core()) {
            let app2 = app.clone();
            let _ = app.run_on_main_thread(move || crate::shell::sync_tray(&app2, &core));
        }
    }

    fn is_session_focused(&self, session_id: &str) -> bool {
        self.focused.load(Ordering::Relaxed)
            && self.core().is_some_and(|c| c.active_session.lock().unwrap().as_deref() == Some(session_id))
    }

    fn downloads_dir(&self) -> PathBuf {
        self.app()
            .and_then(|a| a.path().download_dir().ok())
            .or_else(dirs_download)
            .unwrap_or_else(std::env::temp_dir)
    }
}

fn dirs_download() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Downloads")).filter(|p| p.is_dir())
}

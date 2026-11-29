//! What the core needs from the desktop shell. The Tauri app implements it with real windows,
//! dialogs and notifications; `termclawd` uses [`HeadlessPlatform`].
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Mutex;

pub type PResult<T> = Result<T, String>;

pub trait HostPlatform: Send + Sync {
    /// Opens an http(s) URL in the system browser (other schemes are ignored).
    fn open_external(&self, url: &str);
    /// Opens a file or folder with its default application ("" on success, else an error text).
    fn open_path(&self, path: &str) -> String;
    fn show_in_folder(&self, path: &str);
    fn copy_text(&self, text: &str);
    /// Native paste into the focused element (Edit-menu path).
    fn trigger_paste(&self) {}
    fn save_dialog(&self, title: &str, default_path: &str) -> PResult<Option<PathBuf>>;
    fn open_file_dialog(&self, title: &str, multi: bool) -> PResult<Vec<PathBuf>>;
    fn open_dir_dialog(&self, title: &str, default_path: &str) -> PResult<Option<PathBuf>>;
    /// Shows a desktop notification; `on_click` is an event (channel, payload) to send when clicked.
    fn notify(&self, title: &str, body: &str, on_click: Option<(String, Value)>);
    /// Shows the window and flashes it (OAuth requests).
    fn request_attention(&self) {}
    /// Tray icon/menu after background mode or the Web UI changed.
    fn sync_tray(&self) {}
    /// True when this session is visible in a focused window (no "waiting" notification then).
    fn is_session_focused(&self, _session_id: &str) -> bool {
        false
    }
    fn temp_dir(&self) -> PathBuf {
        std::env::temp_dir()
    }
    fn downloads_dir(&self) -> PathBuf {
        dirs::download_dir().unwrap_or_else(std::env::temp_dir)
    }
}

/// No windows: dialogs fail, notifications are only logged.
#[derive(Default)]
pub struct HeadlessPlatform {
    pub notification_log: Mutex<Vec<(String, String)>>,
}

impl HostPlatform for HeadlessPlatform {
    fn open_external(&self, _url: &str) {}
    fn open_path(&self, _path: &str) -> String {
        "not available in headless mode".into()
    }
    fn show_in_folder(&self, _path: &str) {}
    fn copy_text(&self, _text: &str) {}
    fn save_dialog(&self, _t: &str, _d: &str) -> PResult<Option<PathBuf>> {
        Err("file dialogs are not available in headless mode".into())
    }
    fn open_file_dialog(&self, _t: &str, _m: bool) -> PResult<Vec<PathBuf>> {
        Err("file dialogs are not available in headless mode".into())
    }
    fn open_dir_dialog(&self, _t: &str, _d: &str) -> PResult<Option<PathBuf>> {
        Err("file dialogs are not available in headless mode".into())
    }
    fn notify(&self, title: &str, body: &str, _on_click: Option<(String, Value)>) {
        self.notification_log.lock().unwrap().push((title.into(), body.into()));
    }
}

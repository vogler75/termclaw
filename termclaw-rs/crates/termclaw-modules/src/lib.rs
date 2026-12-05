//! The full TermClaw module set and the startup sequence shared by the desktop app (Tauri) and the
//! headless `termclawd` binary (port of the module wiring in `src/main/main.js`).
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use termclaw_core::core::{CliOptions, Core, Module};
use termclaw_core::platform::HostPlatform;
use termclaw_core::sessions::{self, TerminalSession};
use termclaw_core::web;

/// Every feature module, in main.js order.
pub const MODULES: &[Module] = &[
    termclaw_hosts::register,
    termclaw_git::register,
    termclaw_docker::register,
    termclaw_monitor::register,
    termclaw_files::register,
    termclaw_opencode::register,
    termclaw_coding_agents::register,
    termclaw_agent::register,
    termclaw_mcp::register,
    termclaw_schedules::register,
    termclaw_remotes::register,
];

/// Phase 6 rollback safety: before the Rust build touches `config.json` for the first time, keep a
/// copy as `config.json.pre-rust.bak` (never overwritten afterwards).
pub fn backup_before_first_launch(data_dir: &Path) -> Option<PathBuf> {
    let cfg = data_dir.join("config.json");
    let bak = data_dir.join("config.json.pre-rust.bak");
    if cfg.is_file() && !bak.exists() && std::fs::copy(&cfg, &bak).is_ok() {
        return Some(bak);
    }
    None
}

/// Creates the core with all modules and the cross-module wiring. Does not start servers or
/// restore sessions yet (see [`start`]).
pub fn boot(data_dir: PathBuf, platform: Arc<dyn HostPlatform>, cli: CliOptions) -> Arc<Core> {
    if let Some(b) = backup_before_first_launch(&data_dir) {
        eprintln!("[termclaw] first launch of the Rust build: config backup at {}", b.display());
    }
    let core = Core::new(data_dir, platform, cli, MODULES);
    let migrated = {
        let secrets = core.secrets.clone();
        core.store().rewrite_secret_blobs(|b| secrets.migrate(b))
    };
    if migrated > 0 {
        eprintln!("[termclaw] {migrated} secret(s) migrated from enc: to enc2:");
    }
    wire(&core);
    core
}

/// Session JSON for the files module (kind, shell, projectId, hostId, id, cwd, tmuxName).
pub fn session_json(core: &Arc<Core>, id: &str) -> Option<Value> {
    let s = sessions::manager(core).get(id)?;
    let mut info = s.info();
    let extra = s.persist_extra();
    if let (Some(o), Some(e)) = (info.as_object_mut(), extra.as_object()) {
        for (k, v) in e {
            o.entry(k.clone()).or_insert_with(|| v.clone());
        }
        if let Some(cwd) = s.cwd() {
            o.insert("cwd".into(), json!(cwd));
        }
        if let Some(t) = s.as_any().downcast_ref::<TerminalSession>().and_then(|t| t.tmux_name()) {
            o.insert("tmuxName".into(), json!(t));
        }
    }
    Some(info)
}

fn wire(core: &Arc<Core>) {
    let weak = Arc::downgrade(core);
    termclaw_files::set_session_lookup(core, move |id| weak.upgrade().and_then(|c| session_json(&c, id)));
    web::register(core);
    termclaw_schedules::orchestrators::set_mcp_bridge(core, Arc::new(McpBridgeImpl::default()));
}

/// Orchestrator schedules reach the MCP server through this bridge (internal, session-scoped tokens).
#[derive(Default)]
struct McpBridgeImpl {
    tokens: Mutex<HashMap<String, Arc<termclaw_mcp::InternalCtx>>>,
}

impl termclaw_schedules::orchestrators::McpBridge for McpBridgeImpl {
    fn running(&self, core: &Arc<Core>) -> bool {
        termclaw_mcp::status(core)["running"] == json!(true)
    }
    fn local_url(&self, core: &Arc<Core>) -> String {
        termclaw_mcp::local_url(core)
    }
    fn create_internal_token(&self, core: &Arc<Core>, name: &str, session_keys: &[String]) -> String {
        let (secret, ctx) = termclaw_mcp::create_internal_token(core, name, session_keys.iter().cloned());
        self.tokens.lock().unwrap().insert(secret.clone(), ctx);
        secret
    }
    fn update_internal_scope(&self, _core: &Arc<Core>, secret: &str, session_keys: &[String]) {
        if let Some(ctx) = self.tokens.lock().unwrap().get(secret) {
            termclaw_mcp::update_internal_scope(ctx, session_keys.iter().cloned());
        }
    }
    fn drop_internal_token(&self, core: &Arc<Core>, secret: &str) {
        self.tokens.lock().unwrap().remove(secret);
        termclaw_mcp::drop_internal_token(core, secret);
    }
}

/// whenReady part after the window decision: MCP + Web UI servers, then session restore
/// (skipped with `TERMCLAW_NO_RESTORE=1`). Returns the web status.
pub fn start_servers(core: &Arc<Core>) -> Value {
    let mcp = termclaw_mcp::start(core);
    if let Some(e) = mcp.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        eprintln!("[termclaw] MCP server: {e}");
    }
    let st = web::start(core);
    if st["running"] == json!(true) {
        eprintln!("[termclaw] Web UI listening on {}", login_url(core));
    } else if let Some(e) = st.get("error").and_then(Value::as_str).filter(|e| !e.is_empty()) {
        eprintln!("[termclaw] Web UI: {e}");
    }
    termclaw_remotes::start_all(core);
    st
}

pub fn restore_sessions(core: &Arc<Core>) {
    if std::env::var("TERMCLAW_NO_RESTORE").is_ok_and(|v| v == "1") {
        return;
    }
    sessions::manager(core).restore_all(core);
}

/// The Web UI URL including the login token, or "" when not running.
pub fn login_url(core: &Arc<Core>) -> String {
    let i = core.web_status_info();
    i.get("loginUrl").and_then(Value::as_str).unwrap_or_default().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backup_once() {
        let d = tempfile::tempdir().unwrap();
        assert!(backup_before_first_launch(d.path()).is_none());
        std::fs::write(d.path().join("config.json"), "{\"a\":1}").unwrap();
        assert!(backup_before_first_launch(d.path()).is_some());
        std::fs::write(d.path().join("config.json"), "{\"a\":2}").unwrap();
        assert!(backup_before_first_launch(d.path()).is_none());
        assert_eq!(std::fs::read_to_string(d.path().join("config.json.pre-rust.bak")).unwrap(), "{\"a\":1}");
    }
}

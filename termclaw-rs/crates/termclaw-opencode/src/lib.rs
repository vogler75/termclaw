//! OpenCode (v2) server-mode integration, port of `src/main/opencode.js`: process management,
//! HTTP API client and SSE event stream, plus pure message helpers.
//!
//! Public API (JS name → Rust):
//! - `OpenCodeClient` → [`OpenCodeClient`] (`new(url, password)`, `api`, `wait_ready`,
//!   `stream_events` / `spawn_event_stream`, `close`, `on` / `subscribe` for [`ClientEvent`]s and
//!   all wrappers in snake_case: `create_session`, `get_session`, `set_instructions`, `set_model`,
//!   `list_models`, `agents`, `set_agent`, `permissions`, `reply_permission`, `questions`,
//!   `reply_question`, `reject_question`, `prompt`, `command`, `compact`, `shell`, `commands`,
//!   `skills`, `interrupt`, `messages`, `active`, `add_mcp`, `models`).
//! - `LocalOpenCodeServer` → [`LocalOpenCodeServer`] (`new(bin, cwd)`, `start`, `stop`,
//!   `subscribe` for [`ServerEvent::Exit`], `log`, `port`, `client`).
//! - `findOpencode` → [`find_opencode`], `freePort` → [`free_port`],
//!   `normalizeTokens` → [`normalize_tokens`] / [`normalize_tokens_value`],
//!   `computeUsage` → [`compute_usage`], `simplifyMessages` → [`simplify_messages`],
//!   `messagesToText` → [`messages_to_text`].
//!
//! API methods: `detectOpencode` (from main.js).
use serde_json::Value;
use std::sync::Arc;
use termclaw_core::{api::Registry, core::Core};

pub mod client;
pub mod messages;
pub mod server;

pub use client::{encode_uri_component, take_sse_data, ClientEvent, OpenCodeClient, DEFAULT_TIMEOUT_MS};
pub use messages::{compute_usage, messages_to_text, normalize_tokens, normalize_tokens_value, simplify_messages, Tokens};
pub use server::{find_opencode, free_port, opencode_candidates, LocalOpenCodeServer, ServerEvent};

/// The configured `settings.opencodePath` (empty when unset).
pub fn configured_path(core: &Core) -> String {
    core.store().settings()["opencodePath"].as_str().unwrap_or("").to_string()
}

pub fn register(_core: &Arc<Core>, reg: &mut Registry) {
    // detectOpencode: () => findOpencode(store.settings.opencodePath)
    reg.blocking("detectOpencode", |core, _args| {
        let p = configured_path(core);
        Ok(find_opencode(Some(&p)).map(Value::String).unwrap_or(Value::Null))
    });
}

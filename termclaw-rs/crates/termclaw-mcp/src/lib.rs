//! MCP server module: the MCP endpoint (`mcp.js`, see [`mcp`]) and its OAuth part
//! (`mcp-oauth.js`, `mcp-oauth-external.js`).
//!
//! [`register`] wires API methods, state parts and hooks but does not listen; call [`start`] once
//! after all modules are registered.
pub mod mcp;
pub mod oauth;
pub mod oauth_external;

use serde_json::{json, Value};
use std::sync::Arc;
use termclaw_core::{api::Registry, core::Core, util::js_string};

pub use mcp::{
    create_internal_token, create_token, delete_token, drop_internal_token, list_tokens, local_url, renew_token, restart, revoke_token, start,
    status, stop, update_internal_scope, InternalCtx,
};

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    let srv = oauth::server(core);
    let weak = Arc::downgrade(core);
    srv.on_request(move |r| {
        let Some(core) = weak.upgrade() else { return };
        core.send("oauth:request", r.clone());
        core.platform.request_attention();
        core.notify(
            "MCP sign-in request",
            &format!(
                "{} wants access (redirects to {}). Approve or deny in the app.",
                js_string(&r["clientName"]),
                js_string(&r["redirectHost"])
            ),
            None,
        );
    });
    let weak = Arc::downgrade(core);
    srv.on_decided(move |id| {
        if let Some(core) = weak.upgrade() {
            core.send("oauth:decided", json!({"id": id}));
        }
    });

    reg.sync("oauthGrants", |core, _| Ok(oauth::server(core).list_grants()));
    reg.sync("oauthPending", |core, _| Ok(oauth::server(core).list_pending()));
    reg.sync("oauthDecide", |core, a| Ok(Value::Bool(oauth::server(core).decide(&a.str(0), &a.obj(1)))));
    reg.sync("oauthRevoke", |core, a| {
        oauth::server(core).revoke_grant(&a.str(0));
        Ok(Value::Null)
    });
    reg.sync("oauthDelete", |core, a| {
        oauth::server(core).delete_grant(&a.str(0));
        Ok(Value::Null)
    });
    reg.r#async("oauthTestIssuer", |core, a| async move { oauth::server(&core).test_issuer(&a.str(0)).await });

    reg.sync("mcpStatus", |core, _| Ok(mcp::status(core)));
    reg.sync("createToken", |core, a| {
        let o = a.obj(0);
        Ok(mcp::create_token(core, &js_string(&o["name"]), termclaw_core::util::truthy(&o["readOnly"])))
    });
    reg.sync("renewToken", |core, a| mcp::renew_token(core, &a.str(0)));
    reg.sync("revokeToken", |core, a| {
        mcp::revoke_token(core, &a.str(0));
        Ok(Value::Null)
    });
    reg.sync("deleteToken", |core, a| {
        mcp::delete_token(core, &a.str(0));
        Ok(Value::Null)
    });
    reg.sync("listTokens", |core, _| Ok(mcp::list_tokens(core)));

    core.state_part("mcp", |c| mcp::status(c));
    core.state_part("tokens", |c| mcp::list_tokens(c));

    let weak = Arc::downgrade(core);
    srv.on_revoked(move |grant| {
        if let Some(core) = weak.upgrade() {
            mcp::on_oauth_revoked(&core, grant);
        }
    });
    core.on("mcp:restart", |c, _| {
        mcp::restart(c);
    });
    core.on("shutdown", |c, _| mcp::stop(c));
    core.on("session:status", mcp::on_session_status);
    for ev in ["session:opened", "session:closed", "session:updated"] {
        core.on(ev, |c, _| mcp::notify_list_changed(c));
    }
}

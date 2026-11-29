//! Agent sessions, port of `src/main/agent.js` (kind "agent": OpenCode server mode over HTTP) and
//! `src/main/acp.js` (kind "acp": any agent speaking the Agent Client Protocol over stdio).
//!
//! API methods (from main.js): `acpAgents`, `agentLogin`. All other agent methods (`agentSend`,
//! `agentMessages`, `agentPermission`, ...) are dispatched by core through `Session::agent_call`.
//!
//! Events: `agent:messages {id, messages}`, `agent:live {id, text}`, `agent:log {id, line}`,
//! `agent:permission {id, permission}`, `agent:question {id, question}`, plus core's
//! `session:updated` / `session:status`.
use serde_json::{json, Value};
use std::sync::Arc;
use termclaw_core::sessions::{self, SessionRef};
use termclaw_core::util::s;
use termclaw_core::{api::Registry, core::Core};

pub mod acp;
mod acp_conn;
pub mod agent;
mod common;

pub use acp::{AcpSession, ACP_AGENTS};
pub use acp_conn::{AcpConnection, RpcError};
pub use agent::AgentSession;
pub use common::split_command;

/// The login command of a session (`s.loginCommand()`), when its type has one.
fn login_command(sess: &SessionRef) -> Option<Result<String, String>> {
    sess.as_any().downcast_ref::<AcpSession>().map(|a| a.login_command())
}

fn acp_agent_of(sess: &SessionRef) -> String {
    sess.as_any().downcast_ref::<AcpSession>().map(|a| a.acp_agent().to_string()).unwrap_or_else(|| "opencode".into())
}

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    sessions::register_factory(
        core,
        "agent",
        Arc::new(|core, project, opts| {
            let s: SessionRef = AgentSession::new(core, project, opts);
            Ok(s)
        }),
    );
    sessions::register_factory(
        core,
        "acp",
        Arc::new(|core, project, opts| {
            let s: SessionRef = AcpSession::new(core, project, opts);
            Ok(s)
        }),
    );

    reg.sync("acpAgents", |_c, _a| Ok(Value::Array(ACP_AGENTS.iter().map(|a| json!({ "id": a.id, "name": a.name })).collect())));

    // Opens a terminal session and runs the agent's login command in it.
    reg.blocking("agentLogin", |core, a| {
        let m = sessions::manager(core);
        let sess = m.get(&a.str(0)).ok_or("no session")?;
        let p = sess.base().project().unwrap_or_else(|| json!({}));
        let cmd = match login_command(&sess) {
            Some(r) => r?,
            None if s(&p, "type") == "local" => {
                let conf = termclaw_opencode::configured_path(core);
                let agent_cmd = s(&p, "agentCommand");
                let want = if !conf.is_empty() {
                    conf
                } else if agent_cmd != "opencode" {
                    agent_cmd.to_string()
                } else {
                    String::new()
                };
                let bin = termclaw_opencode::find_opencode(Some(want.as_str()).filter(|x| !x.is_empty()))
                    .ok_or("OpenCode binary not found. Set its path in Settings.")?;
                if termclaw_core::connect::IS_WIN {
                    format!("& '{}' auth login", bin.replace('\'', "''"))
                } else {
                    format!("'{}' auth login", bin.replace('\'', "'\\''"))
                }
            }
            None => {
                let c = s(&p, "agentCommand");
                format!("{} auth login", if c.is_empty() { "opencode" } else { c })
            }
        };
        let t = m.open(core, s(&p, "id"), &json!({ "name": format!("{}-login", acp_agent_of(&sess)), "command": "", "kind": "terminal" }))?;
        let t2 = t.clone();
        common::after(1500, move || {
            common::spawn(async move {
                let _ = t2.send(cmd, true).await;
            });
        });
        core.audit("app", "agents.provider-login", format!("{}/{}", s(&p, "name"), sess.base().name()));
        Ok(t.info())
    });
}

//! Developer hosts (port of hosts.js: reachability checks, session counts, free-host selection) and
//! per-project ssh port forwarding (port of forwards.js), with the main.js wiring for both.
pub mod forwards;
pub mod hosts;

use serde_json::Value;
use std::future::Future;
use std::sync::{Arc, OnceLock};
use termclaw_core::{api::Registry, core::Core, util};
use tokio::task::AbortHandle;

/// Spawns a task on the current tokio runtime, or on a small module runtime when called from a
/// thread without one (hooks fired by pty reader threads, `Core::new` outside a runtime).
pub(crate) fn spawn<F: Future<Output = ()> + Send + 'static>(f: F) -> AbortHandle {
    match tokio::runtime::Handle::try_current() {
        Ok(h) => h.spawn(f).abort_handle(),
        Err(_) => fallback_runtime().spawn(f).abort_handle(),
    }
}

fn fallback_runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("termclaw-hosts")
            .enable_all()
            .build()
            .expect("hosts runtime")
    })
}

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    core.state_part("hosts", hosts::snapshot);
    core.state_part("forwards", |c| forwards::snapshot(c));

    // main.js: saveHost → hosts.check(saved) (not awaited)
    core.on("host:saved", |c, h| {
        let (c, h) = (c.clone(), h.clone());
        spawn(async move {
            hosts::check(&c, &h).await;
        });
    });
    // main.js: saveProject with changed forwards → forwards.restart(id)
    core.on("forwards:restart", |c, id| {
        let (c, id) = (c.clone(), util::js_string(id));
        std::thread::spawn(move || forwards::restart(&c, &id));
    });
    // ForwardManager: sessions.on('opened' | 'closed' | 'exit' | 'spawned', syncAll)
    for ev in ["session:opened", "session:closed", "session:exit", "session:spawned"] {
        core.on(ev, |c, _| {
            let c = c.clone();
            std::thread::spawn(move || forwards::sync_all(&c));
        });
    }
    core.on("shutdown", |c, _| {
        forwards::shutdown(c);
        hosts::stop(c);
    });

    reg.r#async("checkHosts", |c, _| async move {
        hosts::check_all(&c).await;
        Ok(Value::Null)
    });
    reg.r#async("checkHostSsh", |c, a| async move {
        let host = c.store().get_host(&a.str(0)).cloned();
        match host {
            Some(h) => hosts::check_remote_sessions(&c, &h).await,
            None => Ok(Value::Null),
        }
    });

    hosts::start(core);
}

#[cfg(test)]
mod tests;

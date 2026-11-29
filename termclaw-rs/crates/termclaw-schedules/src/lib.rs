//! Scheduled prompts and built-in orchestrators (port of cron.js, schedules.js and
//! orchestrators.js, with their main.js wiring).
pub mod cron;
pub mod orchestrators;
pub mod schedules;
#[cfg(test)]
mod tests;

use serde_json::{json, Value};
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
            .thread_name("termclaw-schedules")
            .enable_all()
            .build()
            .expect("schedules runtime")
    })
}

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    core.state_part("orchestrators", |c| orchestrators::list(c));
    core.state_part("templates", |_| orchestrators::templates());
    core.state_part("schedules", schedules::list);

    // main.js renameSession → schedules.sessionRenamed(projectId, before, name)
    core.on("session:renamed", |c, p| {
        let (before, after) = (util::s(p, "before"), util::s(p, "after"));
        if !after.is_empty() && after != before {
            schedules::session_renamed(c, util::s(p, "projectId"), before, after);
        }
    });
    // main.js importConfig / importConfigText → schedules.replan()
    core.on("config:imported", |c, _| schedules::replan(c));
    // OrchestratorManager: sessions.on('status', ...)
    core.on("session:status", orchestrators::on_session_status);
    core.on("shutdown", |c, _| {
        schedules::stop(c);
        orchestrators::shutdown(c);
    });

    // scheduled prompts
    reg.sync("schedList", |c, _| Ok(schedules::list(c)));
    reg.sync("schedSave", |c, a| schedules::save(c, &a.obj(0)));
    reg.sync("schedRemove", |c, a| {
        schedules::remove(c, &a.str(0));
        Ok(Value::Null)
    });
    reg.sync("schedEnable", |c, a| {
        schedules::set_enabled(c, &a.str(0), a.bool(1));
        Ok(Value::Null)
    });
    reg.r#async("schedRun", |c, a| async move { schedules::run(c, a.str(0), true).await });
    reg.sync("schedPreview", |c, a| schedules::preview(c, &a.str(0)));

    // orchestrators
    reg.sync("orchSave", |c, a| orchestrators::save(c, &a.obj(0)));
    reg.sync("orchRemove", |c, a| {
        orchestrators::remove(c, &a.str(0));
        Ok(Value::Null)
    });
    reg.r#async("orchStart", |c, a| async move { orchestrators::start(c, a.str(0)).await });
    reg.sync("orchStop", |c, a| {
        orchestrators::stop(c, &a.str(0));
        Ok(Value::Null)
    });
    reg.sync("orchPause", |c, a| {
        orchestrators::pause(c, &a.str(0));
        Ok(Value::Null)
    });
    reg.sync("orchResume", |c, a| {
        orchestrators::resume(c, &a.str(0));
        Ok(Value::Null)
    });
    reg.r#async("orchInterrupt", |c, a| async move {
        orchestrators::interrupt(c, a.str(0)).await;
        Ok(Value::Null)
    });
    reg.r#async("orchSend", |c, a| async move { orchestrators::send(c, a.str(0), a.str(1)).await });
    reg.r#async("orchMessages", |c, a| async move { Ok(json!(orchestrators::refresh(c, a.str(0)).await)) });

    schedules::start(core);
}

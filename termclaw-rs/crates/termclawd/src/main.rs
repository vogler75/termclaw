//! `termclawd`: TermClaw without a desktop window. Runs the full core (sessions, schedules, MCP
//! server, Web UI) and is driven through the Web UI or MCP. Also used for E2E tests.
use std::sync::Arc;
use termclaw_core::core::CliOptions;
use termclaw_core::platform::HeadlessPlatform;

#[tokio::main]
async fn main() {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    if argv.iter().any(|a| a == "--help" || a == "-h") {
        println!(
            "termclawd {} — headless TermClaw\n\nOptions:\n  --web              force the Web UI on\n  --web-port=PORT    Web UI port\n  --web-bind=ADDR    Web UI bind address\n\nEnvironment: TERMCLAW_USER_DATA, TERMCLAW_WEB, TERMCLAW_WEB_PORT, TERMCLAW_WEB_BIND, TERMCLAW_NO_RESTORE=1",
            env!("CARGO_PKG_VERSION")
        );
        return;
    }
    let mut cli = CliOptions::parse(&argv);
    cli.headless = true;
    let core = termclaw_modules::boot(termclaw_core::store::data_dir(), Arc::new(HeadlessPlatform::default()), cli);
    let st = termclaw_modules::start_servers(&core);
    termclaw_modules::restore_sessions(&core);
    if st["running"] != serde_json::json!(true) {
        eprintln!("[termclawd] Web UI is off (enable it in settings or pass --web); MCP and schedules keep running.");
    }
    wait_for_signal().await;
    eprintln!("[termclawd] shutting down");
    let c = core.clone();
    let _ = tokio::task::spawn_blocking(move || c.shutdown()).await;
}

#[cfg(unix)]
async fn wait_for_signal() {
    use tokio::signal::unix::{signal, SignalKind};
    let mut term = signal(SignalKind::terminate()).expect("SIGTERM handler");
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = term.recv() => {}
    }
}

#[cfg(not(unix))]
async fn wait_for_signal() {
    let _ = tokio::signal::ctrl_c().await;
}

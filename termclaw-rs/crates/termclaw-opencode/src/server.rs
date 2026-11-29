//! `LocalOpenCodeServer`: a locally spawned `opencode serve` process with its client,
//! plus `free_port` and `find_opencode`.
use crate::client::OpenCodeClient;
use base64::Engine;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tokio::io::AsyncReadExt;
use tokio::sync::{broadcast, Notify};

/// A free TCP port on 127.0.0.1 (JS `freePort()`; synchronous here).
pub fn free_port() -> std::io::Result<u16> {
    let l = std::net::TcpListener::bind("127.0.0.1:0")?;
    Ok(l.local_addr()?.port())
}

fn runs_version(bin: &str) -> bool {
    let mut c = std::process::Command::new(bin);
    c.arg("--version").stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
    termclaw_core::proc::no_window(&mut c);
    let Ok(mut child) = c.spawn() else { return false };
    let end = Instant::now() + Duration::from_millis(15_000);
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return st.success(),
            Ok(None) if Instant::now() < end => std::thread::sleep(Duration::from_millis(25)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Candidate paths of the opencode binary, in lookup order (the configured path first, the bare
/// `opencode` from `PATH` last). The npm shim on Windows needs a postinstall step, so the platform
/// binary is preferred there.
pub fn opencode_candidates(configured: Option<&str>) -> Vec<String> {
    let mut c: Vec<String> = Vec::new();
    if let Some(p) = configured.filter(|p| !p.is_empty()) {
        c.push(p.to_string());
    }
    let home = dirs_home();
    let s = |p: PathBuf| p.to_string_lossy().into_owned();
    if cfg!(windows) {
        let npm_dir = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
            .join("npm")
            .join("node_modules");
        let arch = if cfg!(target_arch = "aarch64") { "arm64" } else { "x64" };
        c.push(s(npm_dir.join("@opencode").join("cli").join("node_modules").join("@opencode").join(format!("cli-windows-{arch}")).join("bin").join("opencode.exe")));
        c.push(s(npm_dir.join("@opencode").join(format!("cli-windows-{arch}")).join("bin").join("opencode.exe")));
        c.push(s(npm_dir.join("opencode-ai").join("node_modules").join(format!("opencode-windows-{arch}")).join("bin").join("opencode.exe")));
        c.push(s(home.join(".opencode").join("bin").join("opencode.exe")));
    } else {
        c.push(s(home.join(".opencode").join("bin").join("opencode")));
        c.push("/opt/homebrew/bin/opencode".into());
        c.push("/usr/local/bin/opencode".into());
    }
    c.push("opencode".into());
    c
}

fn dirs_home() -> PathBuf {
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."))
}

/// Locate a working opencode binary (JS `findOpencode(configured)`): the first candidate of
/// [`opencode_candidates`] that exists and runs `--version` successfully within 15 s.
/// Blocking (spawns processes); call from a blocking context.
pub fn find_opencode(configured: Option<&str>) -> Option<String> {
    opencode_candidates(configured).into_iter().find(|c| (c == "opencode" || Path::new(c).exists()) && runs_version(c))
}

/// Events of a [`LocalOpenCodeServer`] (JS `exit` event).
#[derive(Debug, Clone)]
pub enum ServerEvent {
    /// The process exited (`None` = killed by a signal).
    Exit(Option<i32>),
}

#[derive(Default)]
struct State {
    port: Option<u16>,
    pid: Option<u32>,
    running: bool,
    client: Option<OpenCodeClient>,
    log: String,
}

/// A locally spawned `opencode serve --hostname 127.0.0.1 --port <free>` with a random server
/// password (`OPENCODE_SERVER_PASSWORD`). Cheap to clone (clones share the process).
#[derive(Clone)]
pub struct LocalOpenCodeServer {
    bin: Option<String>,
    cwd: PathBuf,
    password: String,
    state: Arc<Mutex<State>>,
    kill: Arc<Notify>,
    events: broadcast::Sender<ServerEvent>,
}

fn append_log(state: &Mutex<State>, s: &str) {
    let mut st = state.lock().unwrap();
    st.log.push_str(s);
    let n = st.log.chars().count();
    if n > 20_000 {
        let cut = st.log.char_indices().nth(n - 20_000).map(|(i, _)| i).unwrap_or(0);
        st.log.drain(..cut);
    }
}

impl LocalOpenCodeServer {
    /// `new LocalOpenCodeServer({ bin, cwd })`. `bin` is usually the result of [`find_opencode`].
    pub fn new(bin: Option<String>, cwd: impl Into<PathBuf>) -> Self {
        use rand::RngCore;
        let mut b = [0u8; 24];
        rand::thread_rng().fill_bytes(&mut b);
        let (events, _) = broadcast::channel(16);
        LocalOpenCodeServer {
            bin: bin.filter(|b| !b.is_empty()),
            cwd: cwd.into(),
            password: base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(b),
            state: Arc::new(Mutex::new(State::default())),
            kill: Arc::new(Notify::new()),
            events,
        }
    }

    /// Receiver of [`ServerEvent`]s (subscribe before [`start`](Self::start) to see every exit).
    pub fn subscribe(&self) -> broadcast::Receiver<ServerEvent> {
        self.events.subscribe()
    }

    /// The generated server password.
    pub fn password(&self) -> &str {
        &self.password
    }

    /// The port after [`start`](Self::start).
    pub fn port(&self) -> Option<u16> {
        self.state.lock().unwrap().port
    }

    /// The client after [`start`](Self::start).
    pub fn client(&self) -> Option<OpenCodeClient> {
        self.state.lock().unwrap().client.clone()
    }

    /// Whether the process is running.
    pub fn is_running(&self) -> bool {
        self.state.lock().unwrap().running
    }

    /// Last 20000 characters of the process stdout/stderr (and spawn errors).
    pub fn log(&self) -> String {
        self.state.lock().unwrap().log.clone()
    }

    /// Spawns the server, waits up to 30 s until it answers, starts the event stream and returns the
    /// client. Errors: `OpenCode binary not found. Set its path in Settings.`,
    /// `OpenCode process exited`, `OpenCode server not reachable: …`. Needs a tokio runtime.
    pub async fn start(&self) -> Result<OpenCodeClient, String> {
        let Some(bin) = self.bin.clone() else {
            return Err("OpenCode binary not found. Set its path in Settings.".into());
        };
        let port = free_port().map_err(|e| e.to_string())?;
        self.state.lock().unwrap().port = Some(port);
        std::fs::create_dir_all(&self.cwd).map_err(|e| e.to_string())?;
        let mut cmd = tokio::process::Command::new(&bin);
        cmd.args(["serve", "--hostname", "127.0.0.1", "--port", &port.to_string()])
            .current_dir(&self.cwd)
            .env("OPENCODE_SERVER_PASSWORD", &self.password)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        cmd.creation_flags(0x0800_0000);
        let alive = Arc::new(AtomicBool::new(false));
        let client = OpenCodeClient::new(&format!("http://127.0.0.1:{port}"), &self.password);
        self.state.lock().unwrap().client = Some(client.clone());
        match cmd.spawn() {
            Err(e) => append_log(&self.state, &format!("\n{e}")),
            Ok(mut child) => {
                alive.store(true, Ordering::SeqCst);
                {
                    let mut st = self.state.lock().unwrap();
                    st.pid = child.id();
                    st.running = true;
                }
                for out in [child.stdout.take().map(|o| Box::new(o) as Box<dyn tokio::io::AsyncRead + Unpin + Send>), child.stderr.take().map(|o| Box::new(o) as _)]
                    .into_iter()
                    .flatten()
                {
                    let state = self.state.clone();
                    tokio::spawn(async move {
                        let mut out = out;
                        let mut buf = [0u8; 4096];
                        while let Ok(n) = out.read(&mut buf).await {
                            if n == 0 {
                                break;
                            }
                            append_log(&state, &String::from_utf8_lossy(&buf[..n]));
                        }
                    });
                }
                let (state, kill, events, alive2) = (self.state.clone(), self.kill.clone(), self.events.clone(), alive.clone());
                tokio::spawn(async move {
                    let status = tokio::select! {
                        s = child.wait() => s.ok(),
                        _ = kill.notified() => {
                            let _ = child.start_kill();
                            child.wait().await.ok()
                        }
                    };
                    alive2.store(false, Ordering::SeqCst);
                    {
                        let mut st = state.lock().unwrap();
                        st.running = false;
                        st.pid = None;
                    }
                    let _ = events.send(ServerEvent::Exit(status.and_then(|s| s.code())));
                });
            }
        }
        client.wait_ready(30_000, || alive.load(Ordering::SeqCst)).await?;
        client.spawn_event_stream();
        Ok(client)
    }

    /// Closes the client and kills the process (`taskkill /t /f` on Windows).
    pub fn stop(&self) {
        let (client, pid, running) = {
            let st = self.state.lock().unwrap();
            (st.client.clone(), st.pid, st.running)
        };
        if let Some(c) = client {
            c.close();
        }
        if running {
            if cfg!(windows) {
                if let Some(pid) = pid {
                    let mut c = std::process::Command::new("taskkill");
                    c.args(["/pid", &pid.to_string(), "/t", "/f"]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
                    termclaw_core::proc::no_window(&mut c);
                    let _ = c.spawn();
                }
            } else {
                self.kill.notify_one();
            }
        }
    }
}

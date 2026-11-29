//! Agent Client Protocol (ACP): JSON-RPC 2.0 over the agent's stdin/stdout, one JSON message per line.
use crate::common::{spawn, tail};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};

/// A failed request: the JSON-RPC error (`code`, `data`) or the end of the agent process (`exit_code`).
#[derive(Clone, Debug, Default)]
pub struct RpcError {
    pub message: String,
    pub code: Option<i64>,
    pub data: Value,
    /// Set when the request failed because the agent exited (`e.exitCode`).
    pub exit_code: Option<Option<i32>>,
}

impl RpcError {
    pub fn msg(m: impl Into<String>) -> RpcError {
        RpcError { message: m.into(), ..Default::default() }
    }
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

/// `String(code)` of an exit code (`null` when killed by a signal).
pub fn code_str(code: Option<i32>) -> String {
    code.map(|c| c.to_string()).unwrap_or_else(|| "null".into())
}

/// The answer of a request handler: now, or later (a dropped sender answers with an error).
pub enum Reply {
    Now(Result<Value, String>),
    Later(oneshot::Receiver<Result<Value, String>>),
}

pub type NotifyFn = Box<dyn Fn(&str, &Value) + Send + Sync>;
/// `None` = method not supported.
pub type RequestFn = Box<dyn Fn(&str, &Value) -> Option<Reply> + Send + Sync>;
pub type ExitFn = Box<dyn FnOnce(Option<i32>) + Send>;

type Pending = oneshot::Sender<Result<Value, RpcError>>;

#[derive(Default)]
struct ConnState {
    pending: HashMap<u64, Pending>,
    /// Exit code once the process has ended (no more answers will come).
    exited: Option<Option<i32>>,
}

pub struct AcpConnection {
    tx: mpsc::UnboundedSender<String>,
    st: Mutex<ConnState>,
    next_id: AtomicU64,
    stderr: Arc<Mutex<String>>,
    kill_tx: Mutex<Option<oneshot::Sender<()>>>,
    pid: Option<u32>,
}

impl AcpConnection {
    /// Starts the process (stdio piped) and reads its messages. Must run inside a tokio runtime.
    pub fn spawn(mut cmd: tokio::process::Command, on_notify: NotifyFn, on_request: RequestFn, on_exit: ExitFn) -> Result<Arc<AcpConnection>, String> {
        use std::process::Stdio;
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| e.to_string())?;
        let mut stdin = child.stdin.take().ok_or("no stdin")?;
        let stdout = child.stdout.take().ok_or("no stdout")?;
        let mut stderr_pipe = child.stderr.take().ok_or("no stderr")?;
        let pid = child.id();
        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        let (kill_tx, kill_rx) = oneshot::channel::<()>();
        let conn = Arc::new(AcpConnection {
            tx,
            st: Mutex::new(ConnState::default()),
            next_id: AtomicU64::new(1),
            stderr: Arc::new(Mutex::new(String::new())),
            kill_tx: Mutex::new(Some(kill_tx)),
            pid,
        });

        // Writer: one line per message; write errors (agent gone) are ignored.
        spawn(async move {
            while let Some(line) = rx.recv().await {
                if stdin.write_all(line.as_bytes()).await.is_err() || stdin.flush().await.is_err() {
                    break;
                }
            }
        });

        // stderr: the last 4000 characters, for error messages.
        let err_buf = conn.stderr.clone();
        let (err_done_tx, err_done_rx) = oneshot::channel::<()>();
        spawn(async move {
            let mut buf = [0u8; 4096];
            loop {
                match stderr_pipe.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let mut e = err_buf.lock().unwrap();
                        e.push_str(&String::from_utf8_lossy(&buf[..n]));
                        *e = tail(&e, 4000);
                    }
                }
            }
            let _ = err_done_tx.send(());
        });

        // Process: exit code, or killed on request (a dropped kill sender kills too).
        let (exit_tx, exit_rx) = oneshot::channel::<Option<i32>>();
        spawn(async move {
            let status = tokio::select! {
                s = child.wait() => s,
                _ = kill_rx => {
                    let _ = child.start_kill();
                    child.wait().await
                }
            };
            let _ = exit_tx.send(status.ok().and_then(|s| s.code()));
        });

        // Reader: dispatches messages; at the end rejects pending requests and reports the exit
        // (after stderr is complete, like the 'close' event).
        let me = conn.clone();
        spawn(async move {
            let mut reader = BufReader::new(stdout);
            let mut raw = Vec::new();
            loop {
                raw.clear();
                match reader.read_until(b'\n', &mut raw).await {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {}
                }
                let line = String::from_utf8_lossy(&raw);
                let line = line.trim();
                if !line.is_empty() {
                    me.on_line(line, &on_notify, &on_request);
                }
            }
            let code = exit_rx.await.unwrap_or(None);
            let _ = err_done_rx.await;
            let pending: Vec<Pending> = {
                let mut st = me.st.lock().unwrap();
                st.exited = Some(code);
                st.pending.drain().map(|(_, p)| p).collect()
            };
            for p in pending {
                let _ = p.send(Err(exited_error(code)));
            }
            on_exit(code);
        });
        Ok(conn)
    }

    fn write(&self, msg: Value) {
        let _ = self.tx.send(format!("{msg}\n"));
    }

    fn on_line(&self, line: &str, on_notify: &NotifyFn, on_request: &RequestFn) {
        let Ok(msg) = serde_json::from_str::<Value>(line) else { return }; // ignore non-protocol output
        let method = msg.get("method").and_then(Value::as_str).filter(|m| !m.is_empty());
        let params = msg.get("params").filter(|p| !p.is_null()).cloned().unwrap_or_else(|| json!({}));
        if let Some(method) = method {
            if let Some(id) = msg.get("id") {
                self.on_request(id.clone(), method, &params, on_request);
            } else {
                on_notify(method, &params);
            }
            return;
        }
        let Some(id) = msg.get("id").and_then(Value::as_u64) else { return };
        let Some(p) = self.st.lock().unwrap().pending.remove(&id) else { return };
        if let Some(e) = msg.get("error").filter(|e| !e.is_null()) {
            let message = e.get("message").and_then(Value::as_str).filter(|m| !m.is_empty()).unwrap_or("ACP error");
            let _ = p.send(Err(RpcError {
                message: message.into(),
                code: e.get("code").and_then(Value::as_i64),
                data: e.get("data").cloned().unwrap_or(Value::Null),
                exit_code: None,
            }));
        } else {
            let _ = p.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
        }
    }

    fn on_request(&self, id: Value, method: &str, params: &Value, on_request: &RequestFn) {
        match on_request(method, params) {
            None => self.write(json!({
                "jsonrpc": "2.0", "id": id,
                "error": { "code": -32601, "message": format!("Method not supported: {method}") },
            })),
            Some(Reply::Now(r)) => answer(&self.tx, &id, r),
            Some(Reply::Later(rx)) => {
                let tx = self.tx.clone();
                spawn(async move {
                    let r = rx.await.unwrap_or_else(|_| Err("request cancelled".into()));
                    answer(&tx, &id, r);
                });
            }
        }
    }

    /// Sends a request; `timeout_ms` 0 waits forever.
    pub async fn request(&self, method: &str, params: Value, timeout_ms: u64) -> Result<Value, RpcError> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (tx, rx) = oneshot::channel();
        {
            let mut st = self.st.lock().unwrap();
            if let Some(code) = st.exited {
                return Err(exited_error(code));
            }
            st.pending.insert(id, tx);
        }
        self.write(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }));
        let r = if timeout_ms > 0 {
            match tokio::time::timeout(std::time::Duration::from_millis(timeout_ms), rx).await {
                Ok(r) => r,
                Err(_) => {
                    self.st.lock().unwrap().pending.remove(&id);
                    return Err(RpcError::msg(format!("{method} timed out")));
                }
            }
        } else {
            rx.await
        };
        r.unwrap_or_else(|_| Err(exited_error(None)))
    }

    pub fn notify(&self, method: &str, params: Value) {
        self.write(json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// The agent's last stderr output (up to 4000 characters).
    pub fn stderr(&self) -> String {
        self.stderr.lock().unwrap().clone()
    }

    /// Ends the agent process (the whole process tree on Windows).
    pub fn kill(&self) {
        if cfg!(windows) {
            if let Some(pid) = self.pid {
                let mut c = std::process::Command::new("taskkill");
                c.args(["/pid", &pid.to_string(), "/t", "/f"])
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null());
                termclaw_core::proc::no_window(&mut c);
                let _ = c.spawn();
            }
        }
        if let Some(k) = self.kill_tx.lock().unwrap().take() {
            let _ = k.send(());
        }
    }
}

fn answer(tx: &mpsc::UnboundedSender<String>, id: &Value, r: Result<Value, String>) {
    let msg = match r {
        Ok(v) => json!({ "jsonrpc": "2.0", "id": id, "result": v }),
        Err(e) => json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32603, "message": e } }),
    };
    let _ = tx.send(format!("{msg}\n"));
}

fn exited_error(code: Option<i32>) -> RpcError {
    RpcError { message: format!("agent exited ({})", code_str(code)), exit_code: Some(code), ..Default::default() }
}

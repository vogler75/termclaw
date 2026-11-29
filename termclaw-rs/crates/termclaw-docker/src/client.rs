//! HTTP client for the Docker Engine API over `docker system dial-stdio` (port of DialAgent / DockerClient):
//! each connection is one dial process whose stdin/stdout carry HTTP/1.1; idle connections are kept and reused.
use bytes::Bytes;
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::http1::SendRequest;
use hyper::{Method, Request};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termclaw_core::connect::Spec;
use tokio::io::AsyncReadExt;
use tokio::sync::{watch, OwnedSemaphorePermit, Semaphore};
use tokio::task::{AbortHandle, JoinHandle};

const MAX_SOCKETS: usize = 6;
const MAX_FREE: usize = 3;

/// One dial-stdio process with an HTTP/1 connection on its stdio. Dropping it kills the process.
struct Conn {
    sender: SendRequest<Empty<Bytes>>,
    tasks: Vec<JoinHandle<()>>,
    /// None while running, Some(code) once exited (code None = killed by a signal).
    exit: watch::Receiver<Option<Option<i32>>>,
    stderr: Arc<Mutex<String>>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        for t in &self.tasks {
            t.abort();
        }
    }
}

fn keep_tail(s: &mut String, n: usize) {
    let count = s.chars().count();
    if count > n {
        *s = s.chars().skip(count - n).collect();
    }
}

impl Conn {
    async fn open(spec: &Spec) -> Result<Conn, String> {
        let mut cmd = spec.tokio_command();
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
        let mut child = cmd.spawn().map_err(|e| if e.kind() == std::io::ErrorKind::NotFound { format!("{} not found", spec.file) } else { e.to_string() })?;
        let stdin = child.stdin.take().ok_or("connection closed")?;
        let stdout = child.stdout.take().ok_or("connection closed")?;
        let mut stderr = child.stderr.take().ok_or("connection closed")?;
        let err_text = Arc::new(Mutex::new(String::new()));
        let et = err_text.clone();
        let err_task = tokio::spawn(async move {
            let mut b = [0u8; 4096];
            while let Ok(n) = stderr.read(&mut b).await {
                if n == 0 {
                    break;
                }
                let mut t = et.lock().unwrap_or_else(|e| e.into_inner());
                t.push_str(&String::from_utf8_lossy(&b[..n]));
                keep_tail(&mut t, 2000);
            }
        });
        let (tx, exit) = watch::channel(None);
        let wait_task = tokio::spawn(async move {
            let code = child.wait().await.ok().and_then(|s| s.code());
            let _ = tx.send(Some(code));
            // Keep the sender (and so the last value) alive until the connection is dropped.
            std::future::pending::<()>().await;
        });
        let io = TokioIo::new(tokio::io::join(stdout, stdin));
        let mut tasks = vec![err_task, wait_task];
        let (sender, conn) = match hyper::client::conn::http1::handshake::<_, Empty<Bytes>>(io).await {
            Ok(x) => x,
            Err(e) => {
                for t in &tasks {
                    t.abort();
                }
                return Err(e.to_string());
            }
        };
        tasks.push(tokio::spawn(async move {
            let _ = conn.await;
        }));
        Ok(Conn { sender, tasks, exit, stderr: err_text })
    }

    /// The message for a broken connection: the dial process's failure when it exited with an error
    /// (e.g. "permission denied … docker.sock") instead of a bare transport error.
    async fn failure(&self, file: &str, e: impl std::fmt::Display) -> String {
        let mut rx = self.exit.clone();
        let code = tokio::time::timeout(Duration::from_millis(1000), async {
            loop {
                if let Some(c) = *rx.borrow_and_update() {
                    return c;
                }
                if rx.changed().await.is_err() {
                    return None;
                }
            }
        })
        .await
        .ok()
        .flatten();
        match code {
            Some(c) if c != 0 => {
                let t = self.stderr.lock().unwrap_or_else(|e| e.into_inner()).trim().to_string();
                let last = t.split('\n').next_back().unwrap_or("").to_string();
                if last.is_empty() {
                    format!("{file} exited with code {c}")
                } else {
                    last
                }
            }
            _ => e.to_string(),
        }
    }
}

fn parse_body(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    serde_json::from_str(text).unwrap_or_else(|_| Value::String(text.to_string()))
}

fn api_error(status: u16, data: &Value) -> String {
    match data.get("message") {
        Some(m) if termclaw_core::util::truthy(m) => termclaw_core::util::js_string(m),
        _ => format!("Docker API {status}"),
    }
}

pub struct DockerClient {
    pub spec: Spec,
    idle: Mutex<Vec<Conn>>,
    slots: Arc<Semaphore>,
    closed: std::sync::atomic::AtomicBool,
}

impl DockerClient {
    pub fn new(spec: Spec) -> DockerClient {
        DockerClient { spec, idle: Mutex::new(vec![]), slots: Arc::new(Semaphore::new(MAX_SOCKETS)), closed: false.into() }
    }

    async fn checkout(&self) -> Result<(Conn, OwnedSemaphorePermit), String> {
        let permit = self.slots.clone().acquire_owned().await.map_err(|e| e.to_string())?;
        loop {
            let c = self.idle.lock().unwrap_or_else(|e| e.into_inner()).pop();
            match c {
                Some(mut c) => {
                    if !c.sender.is_closed() && c.sender.ready().await.is_ok() {
                        return Ok((c, permit));
                    }
                }
                None => return Ok((Conn::open(&self.spec).await?, permit)),
            }
        }
    }

    fn checkin(&self, c: Conn) {
        if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        let mut idle = self.idle.lock().unwrap_or_else(|e| e.into_inner());
        if idle.len() < MAX_FREE {
            idle.push(c);
        }
    }

    fn build(method: Method, path: &str) -> Result<Request<Empty<Bytes>>, String> {
        Request::builder().method(method).uri(path).header("host", "docker").body(Empty::new()).map_err(|e| e.to_string())
    }

    /// Plain request, JSON response. Errors carry Docker's message.
    pub async fn request(&self, method: &str, path: &str, timeout_ms: u64) -> Result<Value, String> {
        let method = Method::from_bytes(method.as_bytes()).map_err(|e| e.to_string())?;
        let fut = async {
            let (mut c, _permit) = self.checkout().await?;
            let res = match c.sender.send_request(Self::build(method, path)?).await {
                Ok(r) => r,
                Err(e) => return Err(c.failure(&self.spec.file, e).await),
            };
            let status = res.status().as_u16();
            let body = match res.into_body().collect().await {
                Ok(b) => b.to_bytes(),
                Err(e) => return Err(c.failure(&self.spec.file, e).await),
            };
            let data = parse_body(&String::from_utf8_lossy(&body));
            self.checkin(c);
            if status >= 400 {
                return Err(api_error(status, &data));
            }
            Ok(data)
        };
        tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await.unwrap_or_else(|_| Err("Docker API timeout".into()))
    }

    /// Streaming GET (logs). `on_data` gets each chunk, `on_end` the end (error message or None);
    /// the returned handle stops the stream (then `on_end` is not called).
    pub fn stream(
        self: &Arc<Self>,
        path: &str,
        mut on_data: impl FnMut(Bytes) + Send + 'static,
        on_end: impl FnOnce(Option<String>) + Send + 'static,
    ) -> AbortHandle {
        let me = self.clone();
        let path = path.to_string();
        tokio::spawn(async move {
            let result: Result<(), String> = async {
                let (mut c, _permit) = me.checkout().await?;
                let res = match c.sender.send_request(Self::build(Method::GET, &path)?).await {
                    Ok(r) => r,
                    Err(e) => return Err(c.failure(&me.spec.file, e).await),
                };
                let status = res.status().as_u16();
                let mut body = res.into_body();
                if status >= 400 {
                    let text = match body.collect().await {
                        Ok(b) => String::from_utf8_lossy(&b.to_bytes()).into_owned(),
                        Err(e) => return Err(c.failure(&me.spec.file, e).await),
                    };
                    let m = match serde_json::from_str::<Value>(&text) {
                        Ok(v) => v.get("message").map(termclaw_core::util::js_string).unwrap_or_default(),
                        Err(_) => text,
                    };
                    return Err(if m.is_empty() { format!("Docker API {status}") } else { m });
                }
                while let Some(frame) = body.frame().await {
                    match frame {
                        Ok(f) => {
                            if let Ok(d) = f.into_data() {
                                on_data(d);
                            }
                        }
                        Err(e) => return Err(c.failure(&me.spec.file, e).await),
                    }
                }
                me.checkin(c);
                Ok(())
            }
            .await;
            on_end(result.err());
        })
        .abort_handle()
    }

    /// Drop the idle connections; connections in use end with their request.
    pub fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.idle.lock().unwrap_or_else(|e| e.into_inner()).clear();
    }
}

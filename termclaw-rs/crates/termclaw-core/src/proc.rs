//! Running child processes: blocking/async capture with timeout and stdin, matching the
//! Electron `execFile` / `spawn` usage of the modules.
use crate::connect::Spec;
use std::io::Write;
use std::process::Stdio;
use std::time::Duration;

/// Hide the console window of child processes on Windows.
#[allow(unused_variables)]
pub fn no_window(c: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        c.creation_flags(0x0800_0000);
    }
}

/// Exit code (-1 when killed / not started), stdout, stderr.
#[derive(Clone, Debug, Default)]
pub struct Output {
    pub code: i32,
    pub out: String,
    pub err: String,
    pub timed_out: bool,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == 0 && !self.timed_out
    }
    /// stderr, else stdout, else a generic message (like the JS modules' error texts).
    pub fn message(&self) -> String {
        let e = self.err.trim();
        if !e.is_empty() {
            return e.to_string();
        }
        let o = self.out.trim();
        if !o.is_empty() {
            return o.to_string();
        }
        if self.timed_out {
            "Timed out".into()
        } else {
            format!("Exit code {}", self.code)
        }
    }
}

/// Blocking run with raw stdout bytes: `Some((code, stdout))`, None if it could not start or timed out.
pub fn run_bytes(spec: &Spec, timeout_ms: u64) -> Option<(i32, Vec<u8>)> {
    let mut c = spec.command();
    c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = c.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut b = vec![];
        let _ = std::io::Read::read_to_end(&mut stdout, &mut b);
        b
    });
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(st)) => return Some((st.code().unwrap_or(-1), reader.join().ok()?)),
            Ok(None) if start.elapsed() < Duration::from_millis(timeout_ms) => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }
}

/// Async run capturing text output; `stdin` is written then closed. timeout 0 = none.
pub async fn run(spec: &Spec, stdin: Option<&[u8]>, timeout_ms: u64) -> Output {
    let mut c = spec.tokio_command();
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => return Output { code: -1, err: format!("{}: {e}", spec.file), ..Default::default() },
    };
    if let (Some(data), Some(mut pipe)) = (stdin, child.stdin.take()) {
        let data = data.to_vec();
        tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            let _ = pipe.write_all(&data).await;
            let _ = pipe.shutdown().await;
        });
    }
    let fut = child.wait_with_output();
    let res = if timeout_ms > 0 {
        match tokio::time::timeout(Duration::from_millis(timeout_ms), fut).await {
            Ok(r) => r,
            Err(_) => return Output { code: -1, timed_out: true, ..Default::default() },
        }
    } else {
        fut.await
    };
    match res {
        Ok(o) => Output {
            code: o.status.code().unwrap_or(-1),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
            timed_out: false,
        },
        Err(e) => Output { code: -1, err: e.to_string(), ..Default::default() },
    }
}

/// Blocking variant of [`run`] (for sync API handlers).
pub fn run_blocking(spec: &Spec, stdin: Option<&[u8]>) -> Output {
    let mut c = spec.command();
    c.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => return Output { code: -1, err: format!("{}: {e}", spec.file), ..Default::default() },
    };
    if let (Some(d), Some(mut p)) = (stdin, child.stdin.take()) {
        let _ = p.write_all(d);
    }
    match child.wait_with_output() {
        Ok(o) => Output {
            code: o.status.code().unwrap_or(-1),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
            timed_out: false,
        },
        Err(e) => Output { code: -1, err: e.to_string(), ..Default::default() },
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn run_with_stdin_and_timeout() {
        let o = run(&Spec::new("sh", vec!["-c".into(), "cat; echo err >&2; exit 3".into()]), Some(b"hi"), 5000).await;
        assert_eq!((o.code, o.out.as_str(), o.err.trim()), (3, "hi", "err"));
        let t = run(&Spec::new("sleep", vec!["5".into()]), None, 100).await;
        assert!(t.timed_out);
        assert_eq!(run_bytes(&Spec::new("echo", vec!["x".into()]), 5000).unwrap(), (0, b"x\n".to_vec()));
        assert!(!run(&Spec::new("/nonexistent-bin", vec![]), None, 0).await.ok());
    }
}

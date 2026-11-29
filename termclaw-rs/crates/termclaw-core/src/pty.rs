//! Local PTY session (replaces node-pty): spawn, read thread, write, resize, kill.

use portable_pty::{native_pty_system, ChildKiller, CommandBuilder, MasterPty, PtySize};
use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::Mutex;

pub struct SpawnOptions {
    pub program: String,
    pub args: Vec<String>,
    pub cwd: Option<PathBuf>,
    pub env: Vec<(String, String)>,
    pub cols: u16,
    pub rows: u16,
}

impl SpawnOptions {
    /// The user's login shell (`$SHELL -l`, or `%COMSPEC%` on Windows).
    pub fn default_shell(cols: u16, rows: u16) -> Self {
        #[cfg(windows)]
        let (program, args) = (std::env::var("COMSPEC").unwrap_or_else(|_| "cmd.exe".into()), vec![]);
        #[cfg(not(windows))]
        let (program, args) = (std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".into()), vec!["-l".to_string()]);
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).map(PathBuf::from);
        Self {
            program,
            args,
            cwd: home,
            env: vec![("TERM".into(), "xterm-256color".into()), ("COLORTERM".into(), "truecolor".into())],
            cols,
            rows,
        }
    }
}

pub struct Pty {
    master: Mutex<Box<dyn MasterPty + Send>>,
    writer: Mutex<Box<dyn Write + Send>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    pub pid: Option<u32>,
}

impl Pty {
    /// Spawns the process. `on_data` runs on a reader thread for every chunk; `on_exit`
    /// runs once after EOF with the exit code.
    pub fn spawn<D, E>(opts: SpawnOptions, mut on_data: D, on_exit: E) -> Result<Self, String>
    where
        D: FnMut(&[u8]) + Send + 'static,
        E: FnOnce(Option<u32>) + Send + 'static,
    {
        let pair = native_pty_system()
            .openpty(PtySize { rows: opts.rows.max(1), cols: opts.cols.max(1), pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())?;
        let mut cmd = CommandBuilder::new(&opts.program);
        cmd.args(&opts.args);
        if let Some(cwd) = &opts.cwd {
            cmd.cwd(cwd);
        }
        for (k, v) in &opts.env {
            cmd.env(k, v);
        }
        let mut child = pair.slave.spawn_command(cmd).map_err(|e| e.to_string())?;
        drop(pair.slave);
        let pid = child.process_id();
        let killer = child.clone_killer();
        let mut reader = pair.master.try_clone_reader().map_err(|e| e.to_string())?;
        let writer = pair.master.take_writer().map_err(|e| e.to_string())?;
        std::thread::Builder::new()
            .name("pty-reader".into())
            .spawn(move || {
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => on_data(&buf[..n]),
                    }
                }
                let code = child.wait().ok().map(|s| s.exit_code());
                on_exit(code);
            })
            .map_err(|e| e.to_string())?;
        Ok(Self { master: Mutex::new(pair.master), writer: Mutex::new(writer), killer: Mutex::new(killer), pid })
    }

    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        let mut w = self.writer.lock().unwrap();
        w.write_all(data).and_then(|_| w.flush()).map_err(|e| e.to_string())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        self.master
            .lock()
            .unwrap()
            .resize(PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())
    }

    pub fn kill(&self) {
        let _ = self.killer.lock().unwrap().kill();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn echo_roundtrip_and_exit_code() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let (etx, erx) = mpsc::channel();
        let opts = SpawnOptions {
            program: "/bin/sh".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            cols: 80,
            rows: 24,
        };
        let pty = Pty::spawn(opts, move |d| { let _ = tx.send(d.to_vec()); }, move |c| { let _ = etx.send(c); }).unwrap();
        pty.resize(100, 30).unwrap();
        pty.write(b"stty size; echo hi-$((40+2)); exit 3\n").unwrap();
        let code = erx.recv_timeout(Duration::from_secs(10)).unwrap();
        let out: Vec<u8> = rx.try_iter().flatten().collect();
        let out = String::from_utf8_lossy(&out);
        assert!(out.contains("hi-42"), "{out}");
        assert!(out.contains("30 100"), "{out}");
        assert_eq!(code, Some(3));
    }
}

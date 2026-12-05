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

#[cfg(windows)]
struct WinJob(windows_sys::Win32::Foundation::HANDLE);

#[cfg(windows)]
unsafe impl Send for WinJob {}
#[cfg(windows)]
unsafe impl Sync for WinJob {}

#[cfg(windows)]
impl WinJob {
    /// Creates a Windows Job Object with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE` and assigns `pid` to it
    /// so the entire child process tree is terminated when the PTY is killed or TermClaw exits,
    /// preventing orphaned `OpenConsole.exe` processes from spinning at high CPU.
    fn attach(pid: u32) -> Option<Self> {
        use std::ptr::null_mut;
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Threading::{OpenProcess, PROCESS_SET_QUOTA, PROCESS_TERMINATE};

        unsafe {
            let job = CreateJobObjectW(null_mut(), null_mut());
            if job.is_null() {
                return None;
            }
            let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
            info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            let ok = SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            );
            if ok == 0 {
                CloseHandle(job);
                return None;
            }
            let proc = OpenProcess(PROCESS_SET_QUOTA | PROCESS_TERMINATE, 0, pid);
            if proc.is_null() {
                CloseHandle(job);
                return None;
            }
            let assigned = AssignProcessToJobObject(job, proc);
            CloseHandle(proc);
            if assigned == 0 {
                CloseHandle(job);
                return None;
            }
            Some(WinJob(job))
        }
    }

    fn terminate(&self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1);
        }
    }
}

#[cfg(windows)]
impl Drop for WinJob {
    fn drop(&mut self) {
        unsafe {
            windows_sys::Win32::System::JobObjects::TerminateJobObject(self.0, 1);
            windows_sys::Win32::Foundation::CloseHandle(self.0);
        }
    }
}

pub struct Pty {
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    killer: Mutex<Box<dyn ChildKiller + Send + Sync>>,
    #[cfg(windows)]
    job: Mutex<Option<WinJob>>,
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
        #[cfg(windows)]
        let job = pid.and_then(WinJob::attach);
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
        Ok(Self {
            master: Mutex::new(Some(pair.master)),
            writer: Mutex::new(Some(writer)),
            killer: Mutex::new(killer),
            #[cfg(windows)]
            job: Mutex::new(job),
            pid,
        })
    }

    pub fn write(&self, data: &[u8]) -> Result<(), String> {
        let mut guard = self.writer.lock().unwrap();
        let Some(w) = guard.as_mut() else { return Ok(()) };
        w.write_all(data).and_then(|_| w.flush()).map_err(|e| e.to_string())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> Result<(), String> {
        let guard = self.master.lock().unwrap();
        let Some(m) = guard.as_ref() else { return Ok(()) };
        m.resize(PtySize { rows: rows.max(1), cols: cols.max(1), pixel_width: 0, pixel_height: 0 })
            .map_err(|e| e.to_string())
    }

    pub fn kill(&self) {
        // 1. Kill the entire process tree on Windows so ConPTY / OpenConsole sees zero attached processes.
        #[cfg(windows)]
        if let Some(job) = self.job.lock().unwrap().take() {
            job.terminate();
            drop(job);
        }
        // 2. Kill the direct child handle as well (and on Unix).
        let _ = self.killer.lock().unwrap().kill();
        // 3. Close stdin writer and drop the PTY master (ClosePseudoConsole) off-thread so callers never stall.
        let _ = self.writer.lock().unwrap().take();
        if let Some(master) = self.master.lock().unwrap().take() {
            std::thread::spawn(move || drop(master));
        }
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

#[cfg(all(test, windows))]
mod win_tests {
    use super::*;
    use std::sync::mpsc;
    use std::time::Duration;

    #[test]
    fn windows_pty_job_object_and_clean_kill() {
        let (tx, rx) = mpsc::channel::<Vec<u8>>();
        let (etx, erx) = mpsc::channel();
        let opts = SpawnOptions {
            program: "cmd.exe".into(),
            args: vec![],
            cwd: None,
            env: vec![],
            cols: 80,
            rows: 24,
        };
        let pty = Pty::spawn(opts, move |d| { let _ = tx.send(d.to_vec()); }, move |c| { let _ = etx.send(c); }).unwrap();
        assert!(pty.job.lock().unwrap().is_some(), "Windows Job Object should attach to spawned PTY child");
        // Answer ConPTY's initial DSR if emitted, then run echo.
        pty.write(b"\x1b[1;1Recho win-pty-ok\r\n").unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        let mut buf = String::new();
        while std::time::Instant::now() < deadline && !buf.contains("win-pty-ok") {
            if let Ok(chunk) = rx.recv_timeout(Duration::from_millis(200)) {
                buf.push_str(&String::from_utf8_lossy(&chunk));
            }
        }
        assert!(buf.contains("win-pty-ok"), "output was: {buf}");
        pty.kill();
        // Process tree and ConPTY should tear down promptly after kill().
        assert!(erx.recv_timeout(Duration::from_secs(5)).is_ok(), "PTY reader should exit promptly after kill()");
    }
}

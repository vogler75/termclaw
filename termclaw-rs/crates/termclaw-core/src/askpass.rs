//! SSH_ASKPASS helper for stored ssh passwords (port of `src/main/askpass.js`): ssh runs it with the
//! prompt as argument; it prints TERMCLAW_SSH_PASSWORD for password prompts and fails every other prompt.
use std::path::{Path, PathBuf};

pub const WIN_SCRIPT: &str = "@echo off\r\nsetlocal EnableDelayedExpansion\r\nset \"p=%~1\"\r\nif /i \"!p:password=!\"==\"!p!\" exit /b 1\r\nif not defined TERMCLAW_SSH_PASSWORD exit /b 1\r\necho(!TERMCLAW_SSH_PASSWORD!\r\n";

pub const POSIX_SCRIPT: &str = "#!/bin/sh\ncase \"$1\" in\n  *[Pp][Aa][Ss][Ss][Ww][Oo][Rr][Dd]*) [ -n \"$TERMCLAW_SSH_PASSWORD\" ] || exit 1; printf '%s\\n' \"$TERMCLAW_SSH_PASSWORD\" ;;\n  *) exit 1 ;;\nesac\n";

/// Writes the helper into `dir` and returns its path; `None` when that fails.
pub fn install(dir: &Path, windows: bool) -> Option<PathBuf> {
    let file = dir.join(if windows { "ssh-askpass.cmd" } else { "ssh-askpass.sh" });
    let text = if windows { WIN_SCRIPT } else { POSIX_SCRIPT };
    if std::fs::read_to_string(&file).ok().as_deref() != Some(text) {
        std::fs::write(&file, text).ok()?;
    }
    #[cfg(unix)]
    if !windows {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o700)).ok()?;
    }
    Some(file)
}

pub fn install_native(dir: &Path) -> Option<PathBuf> {
    install(dir, cfg!(windows))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn posix_script_answers_password_prompts_only() {
        let d = tempfile::tempdir().unwrap();
        let f = install(d.path(), false).unwrap();
        let run = |prompt: &str, pw: Option<&str>| {
            let mut c = std::process::Command::new(&f);
            c.arg(prompt).env_remove("TERMCLAW_SSH_PASSWORD");
            if let Some(p) = pw {
                c.env("TERMCLAW_SSH_PASSWORD", p);
            }
            let o = c.output().unwrap();
            (o.status.success(), String::from_utf8_lossy(&o.stdout).to_string())
        };
        assert_eq!(run("user@h's PASSWORD: ", Some("a b$")), (true, "a b$\n".into()));
        assert!(!run("Are you sure (yes/no)?", Some("x")).0);
        assert!(!run("Password:", None).0);
        assert!(install(d.path(), true).unwrap().to_string_lossy().ends_with(".cmd"));
    }
}

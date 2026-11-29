//! Helpers shared by the OpenCode agent session and the ACP session.
use regex::Regex;
use serde_json::{json, Value};
use std::future::Future;
use std::sync::{Arc, OnceLock};
use termclaw_core::core::Core;
use termclaw_core::util::{self, get, s};
use tokio::task::AbortHandle;

/// Runs a future on the current tokio runtime, or on a small fallback runtime when called from
/// a plain thread (e.g. a synchronous API handler or a test).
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
            .thread_name("termclaw-agent")
            .enable_all()
            .build()
            .expect("agent runtime")
    })
}

/// Runs `f` after `ms` milliseconds.
pub(crate) fn after<F: FnOnce() + Send + 'static>(ms: u64, f: F) -> AbortHandle {
    spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
        f();
    })
}

pub(crate) fn abort(t: &mut Option<AbortHandle>) {
    if let Some(h) = t.take() {
        h.abort();
    }
}

/// `new Date().toLocaleTimeString()` (en-US style, e.g. "3:04:05 PM").
pub(crate) fn log_time() -> String {
    chrono::Local::now().format("%-I:%M:%S %p").to_string()
}

/// `['ask', 'reads', 'all'].includes(p) ? p : 'ask'`.
pub(crate) fn approval_policy(v: &Value) -> String {
    match v.as_str() {
        Some(p @ ("ask" | "reads" | "all")) => p.to_string(),
        _ => "ask".into(),
    }
}

/// `str.slice(0, n)` on characters.
pub(crate) fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}

/// `str.slice(-n)` on characters.
pub(crate) fn tail(text: &str, n: usize) -> String {
    let len = text.chars().count();
    if len <= n {
        text.to_string()
    } else {
        text.chars().skip(len - n).collect()
    }
}

/// The new activity object of `_setActivity(phase, detail, extra)` (None for idle).
pub(crate) fn next_activity(prev: &Value, phase: &str, detail: &str, extra: Value) -> Value {
    let keep = prev.is_object() && s(prev, "phase") != "connecting" && phase != "connecting";
    let started_at = if keep { get(prev, "startedAt").clone() } else { json!(util::now_ms()) };
    util::spread(&json!({ "phase": phase, "detail": detail, "startedAt": started_at }), &extra)
}

/// Splits a command line into program and arguments ("quoted parts" stay together).
pub fn split_command(line: &str) -> Vec<String> {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r#""([^"]*)"|'([^']*)'|(\S+)"#).expect("regex"));
    re.captures_iter(line)
        .map(|c| c.get(1).or(c.get(2)).or(c.get(3)).map(|m| m.as_str().to_string()).unwrap_or_default())
        .collect()
}

/// First non-empty string of the given keys in an object input, cut to 60 characters.
pub(crate) fn subject_of(input: &Value, keys: &[&str]) -> String {
    if input.is_object() {
        for k in keys {
            if let Some(v) = input.get(*k).and_then(Value::as_str) {
                if !v.is_empty() {
                    return head(v, 60);
                }
            }
        }
    }
    String::new()
}

/// `Running <name>[: <subject>]`.
pub(crate) fn running_label(verb: &str, name: &str, subj: &str) -> String {
    if !subj.is_empty() && !name.contains(subj) {
        format!("{verb} {name}: {subj}")
    } else {
        format!("{verb} {name}")
    }
}

/// The project's dev host (when it references one).
pub(crate) fn project_host(core: &Arc<Core>, project: &Value) -> Option<Value> {
    let id = s(project, "hostId");
    if id.is_empty() {
        return None;
    }
    core.store().get_host(id).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_command_quotes() {
        assert_eq!(split_command("my-agent --acp"), vec!["my-agent", "--acp"]);
        assert_eq!(
            split_command(r#""C:\Program Files\x\agent.exe" acp --name 'a b'"#),
            vec![r"C:\Program Files\x\agent.exe", "acp", "--name", "a b"]
        );
        assert!(split_command("").is_empty());
    }

    #[test]
    fn slices_by_chars() {
        assert_eq!(head("äbc", 2), "äb");
        assert_eq!(tail("äbcd", 2), "cd");
        assert_eq!(tail("ab", 5), "ab");
    }

    #[test]
    fn activity_keeps_start() {
        let a = next_activity(&Value::Null, "thinking", "x", json!({}));
        let started = a["startedAt"].clone();
        let b = next_activity(&a, "tool", "y", json!({ "attempt": 2 }));
        assert_eq!(b["startedAt"], started);
        assert_eq!(b["attempt"], 2);
        let c = next_activity(&json!({ "phase": "connecting", "startedAt": 1 }), "thinking", "", json!({}));
        assert_ne!(c["startedAt"], json!(1));
    }

    #[test]
    fn labels() {
        assert_eq!(running_label("Running", "read", "a.txt"), "Running read: a.txt");
        assert_eq!(running_label("Running", "read a.txt", "a.txt"), "Running read a.txt");
        assert_eq!(subject_of(&json!({ "path": "", "command": "ls" }), &["path", "command"]), "ls");
        assert_eq!(approval_policy(&json!("reads")), "reads");
        assert_eq!(approval_policy(&json!("x")), "ask");
    }
}

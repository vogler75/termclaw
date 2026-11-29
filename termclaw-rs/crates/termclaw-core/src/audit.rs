//! Audit log for MCP and orchestrator actions (port of `src/main/audit.js`).
use serde_json::{Map, Value};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

type Listener = Box<dyn Fn(&Value) + Send + Sync>;

pub struct AuditLog {
    pub file: PathBuf,
    entries: Mutex<Vec<Value>>,
    listeners: Mutex<Vec<Listener>>,
}

impl AuditLog {
    pub fn new(dir: impl Into<PathBuf>) -> AuditLog {
        let file = dir.into().join("audit.log");
        let text = std::fs::read_to_string(&file).unwrap_or_default();
        let lines: Vec<&str> = text.trim().split('\n').collect();
        let start = lines.len().saturating_sub(500);
        let entries = lines[start..]
            .iter()
            .filter(|l| !l.is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .filter(crate::util::truthy)
            .collect();
        AuditLog { file, entries: Mutex::new(entries), listeners: Mutex::new(vec![]) }
    }

    pub fn on_entry(&self, f: impl Fn(&Value) + Send + Sync + 'static) {
        self.listeners.lock().unwrap().push(Box::new(f));
    }

    /// `add({...})`: prepends `time`, keeps 2000 in memory, appends a JSONL line.
    pub fn add(&self, entry: Value) -> Value {
        let mut m = Map::new();
        m.insert("time".into(), Value::from(crate::util::now_ms()));
        if let Value::Object(e) = entry {
            for (k, v) in e {
                m.insert(k, v);
            }
        }
        let e = Value::Object(m);
        {
            let mut es = self.entries.lock().unwrap();
            es.push(e.clone());
            let n = es.len();
            if n > 2000 {
                es.drain(0..n - 2000);
            }
        }
        if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(&self.file) {
            let _ = writeln!(f, "{}", serde_json::to_string(&e).unwrap_or_default());
        }
        for l in self.listeners.lock().unwrap().iter() {
            l(&e);
        }
        e
    }

    pub fn list(&self, limit: usize) -> Vec<Value> {
        let es = self.entries.lock().unwrap();
        es[es.len().saturating_sub(limit)..].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn appends_and_reloads() {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("audit.log"), "{\"a\":1}\nnot json\n").unwrap();
        let a = AuditLog::new(d.path());
        assert_eq!(a.list(500).len(), 1);
        let e = a.add(json!({"source": "app", "action": "x"}));
        assert!(e["time"].is_i64());
        assert_eq!(e.as_object().unwrap().keys().next().unwrap(), "time");
        let b = AuditLog::new(d.path());
        assert_eq!(b.list(1)[0]["action"], "x");
    }
}

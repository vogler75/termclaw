//! Batches per-session output so the UI gets at most one message per session per window
//! (the Electron app uses an 8 ms setTimeout coalescer in main.js).

use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

pub const DEFAULT_WINDOW: Duration = Duration::from_millis(8);

#[derive(Clone)]
pub struct Coalescer {
    tx: Sender<(String, String)>,
}

impl Coalescer {
    /// Starts the batching thread. `sink` receives `(session_id, data)` in first-seen order.
    pub fn spawn<F>(window: Duration, mut sink: F) -> Self
    where
        F: FnMut(&str, String) + Send + 'static,
    {
        let (tx, rx) = mpsc::channel::<(String, String)>();
        std::thread::Builder::new()
            .name("coalescer".into())
            .spawn(move || {
                let mut batch: Vec<(String, String)> = Vec::new();
                while let Ok(first) = rx.recv() {
                    push(&mut batch, first);
                    let deadline = Instant::now() + window;
                    loop {
                        let left = deadline.saturating_duration_since(Instant::now());
                        match rx.recv_timeout(left) {
                            Ok(item) => push(&mut batch, item),
                            Err(RecvTimeoutError::Timeout) => break,
                            Err(RecvTimeoutError::Disconnected) => break,
                        }
                    }
                    for (id, data) in batch.drain(..) {
                        sink(&id, data);
                    }
                }
            })
            .expect("spawn coalescer");
        Self { tx }
    }

    pub fn push(&self, id: &str, data: String) {
        if !data.is_empty() {
            let _ = self.tx.send((id.to_string(), data));
        }
    }
}

fn push(batch: &mut Vec<(String, String)>, (id, data): (String, String)) {
    if let Some(entry) = batch.iter_mut().find(|(i, _)| *i == id) {
        entry.1.push_str(&data);
    } else {
        batch.push((id, data));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn merges_writes_within_window() {
        let out = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
        let o = out.clone();
        let c = Coalescer::spawn(Duration::from_millis(30), move |id, d| {
            o.lock().unwrap().push((id.to_string(), d))
        });
        c.push("a", "1".into());
        c.push("b", "x".into());
        c.push("a", "2".into());
        std::thread::sleep(Duration::from_millis(120));
        c.push("a", "3".into());
        std::thread::sleep(Duration::from_millis(120));
        let got = out.lock().unwrap().clone();
        assert_eq!(
            got,
            vec![("a".into(), "12".into()), ("b".into(), "x".into()), ("a".into(), "3".into())]
        );
    }
}

//! Renderer event bus (port of main.js `send` + `queueData`): every event goes to all sinks
//! (the Tauri window and the web server's SSE clients) as `{channel, payload}`.
//! `session:data` is batched per session for 8 ms, like the Electron build.
use serde_json::{json, Value};
use tokio::sync::broadcast;

#[derive(Clone, Debug)]
pub struct Event {
    pub channel: String,
    pub payload: Value,
}

#[derive(Clone)]
pub struct Events {
    tx: broadcast::Sender<Event>,
    data: crate::coalesce::Coalescer,
}

impl Default for Events {
    fn default() -> Self {
        Self::new()
    }
}

impl Events {
    pub fn new() -> Events {
        let (tx, _) = broadcast::channel(4096);
        let tx2 = tx.clone();
        let data = crate::coalesce::Coalescer::spawn(crate::coalesce::DEFAULT_WINDOW, move |id: &str, data: String| {
            let _ = tx2.send(Event { channel: "session:data".into(), payload: json!({ "id": id, "data": data }) });
        });
        Events { tx, data }
    }

    pub fn send(&self, channel: &str, payload: Value) {
        let _ = self.tx.send(Event { channel: channel.into(), payload });
    }

    /// Terminal output; coalesced into `session:data`.
    pub fn data(&self, id: &str, data: String) {
        self.data.push(id, data);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Event> {
        self.tx.subscribe()
    }
}

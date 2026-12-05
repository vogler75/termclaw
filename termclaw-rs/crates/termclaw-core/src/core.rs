//! The application core shared by the Tauri app, the Web UI server and `termclawd`:
//! store, secrets, audit log, event bus, platform hooks, module state and the API registry.
use crate::api::Registry;
use crate::audit::AuditLog;
use crate::events::Events;
use crate::platform::HostPlatform;
use crate::secrets::Secrets;
use crate::store::Store;
use crate::util;
use serde_json::{json, Map, Value};
use std::any::{Any, TypeId};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

/// `--web`, `--web-port=`, `--web-bind=`, `--headless` / `--background` and the matching env vars.
#[derive(Clone, Debug, Default)]
pub struct CliOptions {
    /// Some(true) when the Web UI is forced on from the command line.
    pub web_enabled: Option<bool>,
    pub web_port: Option<u16>,
    pub web_bind: Option<String>,
    pub headless: bool,
}

impl CliOptions {
    pub fn parse(argv: &[String]) -> CliOptions {
        let flag = |n: &str| argv.iter().any(|a| a == n);
        let val = |p: &str| {
            argv.iter()
                .find_map(|a| a.strip_prefix(&format!("{p}=")).map(str::to_string))
                .unwrap_or_default()
        };
        let env = |k: &str| std::env::var(k).unwrap_or_default();
        let port = Some(val("--web-port")).filter(|s| !s.is_empty()).unwrap_or_else(|| env("TERMCLAW_WEB_PORT"));
        let bind = Some(val("--web-bind")).filter(|s| !s.is_empty()).unwrap_or_else(|| env("TERMCLAW_WEB_BIND"));
        let enabled = flag("--web") || env("TERMCLAW_WEB") == "1" || !port.is_empty();
        CliOptions {
            web_enabled: if enabled { Some(true) } else { None },
            web_port: port.parse().ok(),
            web_bind: Some(bind).filter(|s| !s.is_empty()),
            headless: flag("--headless") || flag("--background") || env("TERMCLAW_HEADLESS") == "1",
        }
    }
}

type Hook = Arc<dyn Fn(&Arc<Core>, &Value) + Send + Sync>;
type StatePart = Arc<dyn Fn(&Arc<Core>) -> Value + Send + Sync>;
type StateMerger = Arc<dyn Fn(&Arc<Core>, &mut Map<String, Value>) + Send + Sync>;

pub struct Core {
    pub data_dir: PathBuf,
    pub version: String,
    pub store: Mutex<Store>,
    pub secrets: Arc<Secrets>,
    pub audit: AuditLog,
    pub events: Events,
    pub platform: Arc<dyn HostPlatform>,
    pub cli: CliOptions,
    pub askpass_file: Option<PathBuf>,
    /// Every notification, also those not shown (checked by tests).
    pub notification_log: Mutex<Vec<Value>>,
    /// The session the user is looking at (`setActive`).
    pub active_session: Mutex<Option<String>>,
    pub(crate) api: RwLock<Registry>,
    pub(crate) api_interceptor: RwLock<Option<crate::api::ApiInterceptor>>,
    ext: Mutex<HashMap<TypeId, Arc<dyn Any + Send + Sync>>>,
    hooks: RwLock<HashMap<String, Vec<Hook>>>,
    state_parts: RwLock<Vec<(String, StatePart)>>,
    state_mergers: RwLock<Vec<StateMerger>>,
}

/// A module of the app (git, docker, sessions, ...): registers API methods, hooks and state parts.
pub type Module = fn(&Arc<Core>, &mut Registry);

impl Core {
    pub fn new(data_dir: PathBuf, platform: Arc<dyn HostPlatform>, cli: CliOptions, modules: &[Module]) -> Arc<Core> {
        let _ = std::fs::create_dir_all(&data_dir);
        let secrets = Arc::new(Secrets::new(&data_dir, "TermClaw"));
        let mut store = Store::new(&data_dir);
        let events = Events::new();
        {
            let (ev, sec) = (events.clone(), secrets.clone());
            store.on_change(move |data| ev.send("config:changed", public_config(data, &sec)));
        }
        let audit = AuditLog::new(&data_dir);
        {
            let ev = events.clone();
            audit.on_entry(move |e| ev.send("audit:entry", e.clone()));
        }
        let core = Arc::new(Core {
            askpass_file: crate::askpass::install_native(&data_dir),
            data_dir,
            version: env!("CARGO_PKG_VERSION").to_string(),
            store: Mutex::new(store),
            secrets,
            audit,
            events,
            platform,
            cli,
            notification_log: Mutex::new(vec![]),
            active_session: Mutex::new(None),
            api: RwLock::new(Registry::default()),
            api_interceptor: RwLock::new(None),
            ext: Mutex::new(HashMap::new()),
            hooks: RwLock::new(HashMap::new()),
            state_parts: RwLock::new(vec![]),
            state_mergers: RwLock::new(vec![]),
        });
        {
            let weak = Arc::downgrade(&core);
            crate::connect::set_askpass(
                core.askpass_file.as_ref().map(|f| f.to_string_lossy().into_owned()),
                Some(Arc::new(move |p: &Value, h: Option<&Value>| weak.upgrade().map(|c| c.askpass_password(p, h)).unwrap_or_default())),
            );
        }
        let mut reg = Registry::default();
        crate::api::register_base(&core, &mut reg);
        for m in modules {
            m(&core, &mut reg);
        }
        *core.api.write().unwrap() = reg;
        core
    }

    pub fn store(&self) -> MutexGuard<'_, Store> {
        self.store.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Module state, created on first use.
    pub fn ext<T: Any + Send + Sync>(&self, init: impl FnOnce() -> T) -> Arc<T> {
        let mut m = self.ext.lock().unwrap();
        let e = m.entry(TypeId::of::<T>()).or_insert_with(|| Arc::new(init()) as Arc<dyn Any + Send + Sync>);
        e.clone().downcast::<T>().expect("ext type")
    }

    /// Module state if it was created.
    pub fn try_ext<T: Any + Send + Sync>(&self) -> Option<Arc<T>> {
        self.ext.lock().unwrap().get(&TypeId::of::<T>()).cloned().and_then(|e| e.downcast::<T>().ok())
    }

    /// Cross-module hooks ("project:saved", "project:deleted", "credentials:changed", "settings:changed", "shutdown", ...).
    pub fn on(&self, name: &str, f: impl Fn(&Arc<Core>, &Value) + Send + Sync + 'static) {
        self.hooks.write().unwrap().entry(name.into()).or_default().push(Arc::new(f));
    }

    pub fn fire(self: &Arc<Self>, name: &str, payload: &Value) {
        let list = self.hooks.read().unwrap().get(name).cloned().unwrap_or_default();
        for h in list {
            h(self, payload);
        }
    }

    /// A key of `getState`, filled by a module (sessions, hosts, mcp, ...).
    pub fn state_part(&self, key: &str, f: impl Fn(&Arc<Core>) -> Value + Send + Sync + 'static) {
        self.state_parts.write().unwrap().push((key.into(), Arc::new(f)));
    }

    /// Post-processor that can merge additional entries into `getState` (e.g. remote sessions & forwards).
    pub fn state_merger(&self, f: impl Fn(&Arc<Core>, &mut Map<String, Value>) + Send + Sync + 'static) {
        self.state_mergers.write().unwrap().push(Arc::new(f));
    }

    /// Registers a dispatcher interceptor called before local API handlers (used for remote TermClaw proxying).
    pub fn set_api_interceptor(&self, f: crate::api::ApiInterceptor) {
        *self.api_interceptor.write().unwrap() = Some(f);
    }

    /// Decrypts the stored access token for a remote TermClaw connection (`remote:<id>`).
    pub fn remote_token(&self, remote_id: &str) -> String {
        if remote_id.is_empty() {
            return String::new();
        }
        let blob = self.store().get_credential(&format!("remote:{remote_id}"));
        if blob.is_empty() {
            return String::new();
        }
        util::s(&self.secrets.decrypt(&blob), "token").to_string()
    }

    /// Encrypts and stores (or removes when empty) the access token for a remote TermClaw connection.
    pub fn set_remote_token(&self, remote_id: &str, token: &str) {
        let key = format!("remote:{remote_id}");
        let blob = if token.is_empty() {
            String::new()
        } else {
            self.secrets.encrypt(&json!({ "token": token }))
        };
        self.store().set_credential(&key, &blob);
    }

    pub fn send(&self, channel: &str, payload: Value) {
        self.events.send(channel, payload);
    }

    pub fn public_config(&self) -> Value {
        let data = self.store().data.clone();
        public_config(&data, &self.secrets)
    }

    /// The Web UI status as the renderer shows it (the web module stores its status in this ext).
    pub fn web_status_info(&self) -> Value {
        let st = self
            .try_ext::<WebStatus>()
            .map(|w| w.0.lock().unwrap().clone())
            .unwrap_or_else(|| json!({"running": false, "url": "", "bind": "127.0.0.1", "port": 47901, "error": ""}));
        let tok = self.store().get_web_token();
        let url = util::s(&st, "url").to_string();
        let mut out = st.as_object().cloned().unwrap_or_default();
        out.insert("token".into(), json!(tok));
        out.insert("loginUrl".into(), json!(if url.is_empty() { String::new() } else { format!("{url}/?token={tok}") }));
        out.insert("cliOverride".into(), json!(self.cli.web_enabled.is_some()));
        Value::Object(out)
    }

    pub fn is_background_mode(&self) -> bool {
        if self.cli.headless {
            return true;
        }
        let st = self.store();
        let w = util::get(st.settings(), "web");
        util::truthy(util::get(w, "background")) || util::truthy(util::get(w, "startHidden"))
    }

    /// Desktop notification (logged always; shown when enabled and not suppressed for tests).
    pub fn notify(&self, title: &str, body: &str, on_click: Option<(String, Value)>) {
        self.notification_log.lock().unwrap().push(json!({"title": title, "body": body, "time": util::now_ms()}));
        let enabled = util::truthy(util::get(self.store().settings(), "notifications"));
        if !enabled || std::env::var_os("TERMCLAW_NO_DESKTOP_NOTIFICATIONS").is_some() {
            return;
        }
        self.platform.notify(title, body, on_click);
    }

    /// `storedPassword(key)`: the decrypted ssh password for `host:<id>` / `project:<id>`.
    pub fn stored_password(&self, key: &str) -> String {
        if key.is_empty() {
            return String::new();
        }
        let blob = self.store().get_credential(key);
        if blob.is_empty() {
            return String::new();
        }
        util::s(&self.secrets.decrypt(&blob), "password").to_string()
    }

    /// The askpass password for a connection: the project's own, else its host's.
    pub fn askpass_password(&self, project: &Value, host: Option<&Value>) -> String {
        let pid = util::s(project, "id");
        let own = if pid.is_empty() { String::new() } else { self.stored_password(&format!("project:{pid}")) };
        if !own.is_empty() {
            return own;
        }
        host.map(|h| self.stored_password(&format!("host:{}", util::s(h, "id")))).unwrap_or_default()
    }

    pub fn audit(&self, source: &str, action: &str, detail: impl Into<String>) -> Value {
        self.audit.add(json!({"source": source, "action": action, "detail": detail.into()}))
    }

    pub fn get_state(self: &Arc<Self>) -> Value {
        let mut out = Map::new();
        out.insert("config".into(), self.public_config());
        for k in ["sessions", "hosts", "forwards", "mcp", "web", "tokens", "orchestrators", "templates", "schedules"] {
            out.insert(k.into(), Value::Null);
        }
        out.insert("web".into(), self.web_status_info());
        let parts = self.state_parts.read().unwrap().clone();
        for (k, f) in parts {
            out.insert(k, f(self));
        }
        // defaults for parts no module filled
        for (k, d) in [
            ("sessions", json!([])),
            ("hosts", json!({})),
            ("forwards", json!({})),
            ("mcp", json!({"running": false, "url": "", "error": ""})),
            ("tokens", json!([])),
            ("orchestrators", json!([])),
            ("templates", json!([])),
            ("schedules", json!([])),
            ("remotes", json!([])),
        ] {
            if out.get(k).is_none_or(Value::is_null) {
                out.insert(k.into(), d);
            }
        }
        let mergers = self.state_mergers.read().unwrap().clone();
        for m in mergers {
            m(self, &mut out);
        }
        out.insert("platform".into(), json!(platform_name()));
        out.insert("version".into(), json!(self.version));
        out.insert("dataDir".into(), json!(self.data_dir.to_string_lossy()));
        out.insert("stdioBridge".into(), json!(stdio_bridge_path()));
        Value::Object(out)
    }

    /// Runs on quit: modules stop their background work, then the store is flushed.
    pub fn shutdown(self: &Arc<Self>) {
        self.fire("shutdown", &Value::Null);
        self.store().save_now();
    }
}

/// The Web UI status (`running`, `url`, `bind`, `port`, `error`), written by the web module.
#[derive(Default)]
pub struct WebStatus(pub Mutex<Value>);

/// `process.platform`.
pub fn platform_name() -> &'static str {
    match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        o => o,
    }
}

/// Path of the stdio MCP bridge binary next to the app executable.
pub fn stdio_bridge_path() -> String {
    let exe = std::env::current_exe().unwrap_or_default();
    let name = if cfg!(windows) { "termclaw-mcp-stdio.exe" } else { "termclaw-mcp-stdio" };
    exe.parent().map(|d| d.join(name).to_string_lossy().into_owned()).unwrap_or_default()
}

/// `publicConfig()`: the config without tokens, OAuth data, credentials and the Web UI token;
/// MCP library entries show only which env/header keys exist.
pub fn public_config(data: &Value, secrets: &Secrets) -> Value {
    let mut out = Map::new();
    for (k, v) in data.as_object().into_iter().flatten() {
        if ["tokens", "oauthClients", "oauthGrants", "mcpLibrary", "credentials", "webToken", "remoteShares"].contains(&k.as_str()) {
            continue;
        }
        out.insert(k.clone(), v.clone());
    }
    let shares: Vec<Value> = util::get(data, "remoteShares")
        .as_array()
        .into_iter()
        .flatten()
        .map(|sh| {
            let mut m = sh.as_object().cloned().unwrap_or_default();
            m.remove("hash");
            Value::Object(m)
        })
        .collect();
    out.insert("remoteShares".into(), Value::Array(shares));
    let lib: Vec<Value> = util::get(data, "mcpLibrary")
        .as_array()
        .into_iter()
        .flatten()
        .map(|e| {
            let mut m = e.as_object().cloned().unwrap_or_default();
            let blob = m.remove("secrets").and_then(|b| b.as_str().map(str::to_string)).unwrap_or_default();
            let s = secrets.decrypt(&blob);
            let keys = |k: &str| -> Value {
                json!(util::get(&s, k).as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default())
            };
            m.insert("envKeys".into(), keys("env"));
            m.insert("headerKeys".into(), keys("headers"));
            Value::Object(m)
        })
        .collect();
    out.insert("mcpLibrary".into(), Value::Array(lib));
    let pw: Vec<Value> = util::get(data, "credentials").as_object().map(|o| o.keys().map(|k| json!(k)).collect()).unwrap_or_default();
    out.insert("storedPasswords".into(), Value::Array(pw));
    Value::Object(out)
}

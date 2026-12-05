//! Persistent configuration (port of `src/main/store.js`): one `config.json` in the data directory,
//! same schema, defaults and normalization as the Electron app, so both builds share the file.
use crate::util::{self, get, num_or, or, spread, truthy};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

pub const HOSTS_PROJECT_ID: &str = "__hosts__";

pub fn default_settings() -> Value {
    json!({
        "defaultThresholdSec": 5,
        "notifications": true,
        "sortProjectsByName": false,
        "menuShells": null,
        "macOptionMeta": false,
        "fontSize": 13,
        "terminalScheme": "default",
        "terminalContrast": false,
        "opencodePath": "",
        "skillsDir": "",
        "mcp": {
            "enabled": true,
            "port": 47900,
            "bind": "127.0.0.1",
            "allowSend": true,
            "allowOpenSession": true,
            "allowCreateProject": false,
            "allowCreateDirectory": false,
            "allowRunCommand": false,
            "restrictToShared": true,
            "oauth": false,
            "oauthMode": "builtin",
            "oauthIssuer": "",
            "oauthAudience": "",
            "oauthGroupsClaim": "groups",
            "oauthAllowedGroup": "",
            "oauthFullGroup": "",
            "oauthScopes": "openid profile email",
            "publicUrl": "",
            "endpoints": []
        },
        "web": {
            "enabled": false,
            "port": 47901,
            "bind": "127.0.0.1",
            "background": false,
            "startHidden": false
        }
    })
}

pub fn project_defaults() -> Value {
    json!({
        "type": "local",
        "hostId": "",
        "hosts": [],
        "host": "",
        "user": "",
        "port": 22,
        "directory": "",
        "wslDistro": "",
        "keepAlive": true,
        "keepAliveInterval": 30,
        "keepAliveCountMax": 3,
        "x11": "off",
        "x11Display": "",
        "docker": { "enabled": false, "command": "" },
        "remoteOs": "posix",
        "localShell": { "shell": "", "directory": "" },
        "git": { "enabled": false, "paths": "", "depth": 3 },
        "monitor": { "enabled": false },
        "tmux": true,
        "autoReconnect": false,
        "colorScheme": "",
        "thresholdSec": null,
        "defaultSession": { "name": "shell", "command": "", "kind": "terminal" },
        "terminals": [],
        "commands": [],
        "forwards": [],
        "agentCommand": "opencode",
        "layout": { "mode": "tabs", "active": null, "openTools": [] },
        "openSessions": [],
        "agentSetup": { "scope": "project", "agents": "auto", "mcp": [], "skills": [], "apm": [] }
    })
}

fn dedup_strings(v: &Value, non_empty: bool) -> Value {
    let mut out: Vec<Value> = vec![];
    if let Value::Array(a) = v {
        for x in a {
            if let Value::String(s) = x {
                if non_empty && s.is_empty() {
                    continue;
                }
                if !out.iter().any(|o| o.as_str() == Some(s)) {
                    out.push(x.clone());
                }
            }
        }
    }
    Value::Array(out)
}

pub fn normalize_project(p: &Value) -> Value {
    let d = project_defaults();
    let mut out = spread(&d, p);
    let o = out.as_object_mut().unwrap();
    if !truthy(o.get("id").unwrap_or(&Value::Null)) {
        o.insert("id".into(), Value::String(util::uid()));
    }
    for key in ["defaultSession", "layout", "agentSetup", "docker", "monitor", "git", "localShell"] {
        o.insert(key.into(), spread(&d[key], get(p, key)));
    }
    let open_tools = dedup_strings(&o["layout"]["openTools"], false);
    o.get_mut("layout").unwrap()["openTools"] = open_tools;
    if o.get("type").and_then(Value::as_str) == Some("psremote") {
        o.insert("type".into(), json!("ssh"));
        o.insert("remoteOs".into(), json!("windows"));
        o.insert("port".into(), json!(22));
        o.insert("tmux".into(), json!(false));
    }
    o.remove("psremote");
    let port = num_or(o.get("port").unwrap_or(&Value::Null), 22);
    o.insert("port".into(), port);
    o.insert("hosts".into(), dedup_strings(get(p, "hosts"), true));
    if o.get("remoteOs").and_then(Value::as_str) != Some("windows") {
        o.insert("remoteOs".into(), json!("posix"));
    }
    out
}

pub fn normalize_host(h: &Value) -> Value {
    let id = if truthy(get(h, "id")) { get(h, "id").clone() } else { Value::String(util::uid()) };
    let name = or(get(h, "name"), or(get(h, "hostname"), &json!("host"))).clone();
    let tags = match get(h, "tags") {
        Value::Array(a) => Value::Array(a.clone()),
        t => {
            let s = if truthy(t) { util::js_string(t) } else { String::new() };
            Value::Array(
                s.split(',')
                    .map(str::trim)
                    .filter(|x| !x.is_empty())
                    .map(|x| Value::String(x.into()))
                    .collect(),
            )
        }
    };
    json!({
        "id": id,
        "name": name,
        "hostname": or(get(h, "hostname"), &json!("")),
        "port": num_or(get(h, "port"), 22),
        "user": or(get(h, "user"), &json!("")),
        "workspace": or(get(h, "workspace"), &json!("")),
        "tags": tags,
    })
}

pub fn normalize_remote(r: &Value) -> Value {
    let id = if truthy(get(r, "id")) { get(r, "id").clone() } else { Value::String(util::uid()) };
    let url = util::s(r, "url").trim().trim_end_matches('/').to_string();
    let name = if truthy(get(r, "name")) {
        util::js_string(get(r, "name"))
    } else if !url.is_empty() {
        url.clone()
    } else {
        "Remote".into()
    };
    let enabled = r.get("enabled").is_none_or(truthy);
    let insecure_tls = truthy(get(r, "insecureTls"));
    let selected_projects = dedup_strings(get(r, "selectedProjects"), true);
    let layouts = if get(r, "layouts").is_object() { get(r, "layouts").clone() } else { json!({}) };
    json!({
        "id": id,
        "name": name,
        "url": url,
        "enabled": enabled,
        "insecureTls": insecure_tls,
        "selectedProjects": selected_projects,
        "layouts": layouts,
    })
}

pub fn normalize_remote_share(sh: &Value) -> Value {
    let id = if truthy(get(sh, "id")) { get(sh, "id").clone() } else { Value::String(util::uid()) };
    let name = if truthy(get(sh, "name")) { util::js_string(get(sh, "name")) } else { "Share".into() };
    json!({
        "id": id,
        "name": name,
        "hash": util::s(sh, "hash"),
        "prefix": util::s(sh, "prefix"),
        "projectIds": dedup_strings(get(sh, "projectIds"), true),
        "allProjects": truthy(get(sh, "allProjects")),
        "allowEditProject": truthy(get(sh, "allowEditProject")),
        "createdAt": num_or(get(sh, "createdAt"), util::now_ms()),
    })
}

fn arr_or_empty(v: &Value) -> Value {
    if truthy(v) {
        v.clone()
    } else {
        json!([])
    }
}

fn map_arr(v: &Value, f: fn(&Value) -> Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(f).collect()),
        _ => json!([]),
    }
}

pub fn normalize(data: &Value) -> Value {
    let empty = json!({});
    let d = if data.is_object() { data } else { &empty };
    let ds = default_settings();
    let s = get(d, "settings");
    let mut settings = spread(&ds, s);
    settings["mcp"] = spread(&ds["mcp"], get(s, "mcp"));
    settings["web"] = spread(&ds["web"], get(s, "web"));
    json!({
        "version": 1,
        "settings": settings,
        "hosts": map_arr(get(d, "hosts"), normalize_host),
        "hostSessions": if get(d, "hostSessions").is_array() { get(d, "hostSessions").clone() } else { json!([]) },
        "hostLayout": spread(&json!({ "mode": "tabs", "active": null }), get(d, "hostLayout")),
        "projects": map_arr(get(d, "projects"), normalize_project),
        "remotes": map_arr(get(d, "remotes"), normalize_remote),
        "remoteShares": map_arr(get(d, "remoteShares"), normalize_remote_share),
        "tokens": arr_or_empty(get(d, "tokens")),
        "oauthClients": arr_or_empty(get(d, "oauthClients")),
        "oauthGrants": arr_or_empty(get(d, "oauthGrants")),
        "orchestrators": arr_or_empty(get(d, "orchestrators")),
        "schedules": arr_or_empty(get(d, "schedules")),
        "mcpLibrary": arr_or_empty(get(d, "mcpLibrary")),
        "apmLibrary": arr_or_empty(get(d, "apmLibrary")),
        "skillSources": arr_or_empty(get(d, "skillSources")),
        "credentials": if get(d, "credentials").is_object() { get(d, "credentials").clone() } else { json!({}) },
        "webToken": if get(d, "webToken").is_string() { get(d, "webToken").clone() } else { json!("") },
    })
}

fn is_secret_key(k: &str) -> bool {
    matches!(k.to_ascii_lowercase().as_str(), "password" | "passwd" | "passphrase")
}

/// Removes every `password|passwd|passphrase` key, recursively.
pub fn strip_secrets(v: &Value) -> Value {
    match v {
        Value::Array(a) => Value::Array(a.iter().map(strip_secrets).collect()),
        Value::Object(m) => {
            let mut out = Map::new();
            for (k, x) in m {
                if !is_secret_key(k) {
                    out.insert(k.clone(), strip_secrets(x));
                }
            }
            Value::Object(out)
        }
        other => other.clone(),
    }
}

/// The data directory: `TERMCLAW_USER_DATA`, else the Electron `userData` folder (`<appData>/TermClaw`),
/// moving a pre-rename `Agent Terminal Manager` folder over like main.js does.
pub fn data_dir() -> PathBuf {
    if let Ok(d) = std::env::var("TERMCLAW_USER_DATA") {
        if !d.is_empty() {
            let p = PathBuf::from(d);
            return std::path::absolute(&p).unwrap_or(p);
        }
    }
    let app_data = dirs::config_dir().unwrap_or_else(|| PathBuf::from("."));
    let dir = app_data.join("TermClaw");
    let old = app_data.join("Agent Terminal Manager");
    if old.join("config.json").exists() && !dir.join("config.json").exists() {
        if !dir.exists() {
            let _ = std::fs::rename(&old, &dir);
        }
        for f in ["config.json", "audit.log", "skills"] {
            let (src, dst) = (old.join(f), dir.join(f));
            if src.exists() && !dst.exists() {
                let _ = copy_recursive(&src, &dst);
            }
        }
    }
    dir
}

fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for e in std::fs::read_dir(src)? {
            let e = e?;
            copy_recursive(&e.path(), &dst.join(e.file_name()))?;
        }
        Ok(())
    } else {
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p)?;
        }
        std::fs::copy(src, dst).map(|_| ())
    }
}

type ChangeHook = Box<dyn Fn(&Value) + Send + Sync>;

/// Debounced writer shared by the store and its saver thread.
struct Saver {
    state: Mutex<SaverState>,
    cv: Condvar,
}
struct SaverState {
    pending: Option<(Value, std::time::Instant)>,
    shutdown: bool,
}

pub struct Store {
    pub dir: PathBuf,
    pub file: PathBuf,
    pub data: Value,
    saver: Arc<Saver>,
    on_change: Vec<ChangeHook>,
}

fn write_atomic(file: &Path, data: &Value) -> std::io::Result<()> {
    let tmp = PathBuf::from(format!("{}.tmp", file.display()));
    std::fs::write(&tmp, util::pretty(&strip_secrets(data)))?;
    std::fs::rename(&tmp, file)
}

impl Store {
    pub fn new(dir: impl Into<PathBuf>) -> Store {
        let dir = dir.into();
        let file = dir.join("config.json");
        let _ = std::fs::create_dir_all(&dir);
        let raw = Self::read(&file);
        let saver = Arc::new(Saver { state: Mutex::new(SaverState { pending: None, shutdown: false }), cv: Condvar::new() });
        let s2 = saver.clone();
        let f2 = file.clone();
        std::thread::Builder::new()
            .name("store-saver".into())
            .spawn(move || saver_loop(s2, f2))
            .expect("spawn saver");
        Store { dir, file, data: normalize(&raw), saver, on_change: vec![] }
    }

    fn read(file: &Path) -> Value {
        match std::fs::read_to_string(file) {
            Ok(t) => match serde_json::from_str::<Value>(&t) {
                Ok(v) => v,
                Err(_) => {
                    let _ = std::fs::copy(file, format!("{}.broken-{}", file.display(), util::now_ms()));
                    json!({})
                }
            },
            Err(e) => {
                if e.kind() != std::io::ErrorKind::NotFound {
                    let _ = std::fs::copy(file, format!("{}.broken-{}", file.display(), util::now_ms()));
                }
                json!({})
            }
        }
    }

    /// Registers a listener for the 'changed' event (called on every `save()`).
    pub fn on_change(&mut self, f: impl Fn(&Value) + Send + Sync + 'static) {
        self.on_change.push(Box::new(f));
    }

    pub fn save_now(&mut self) {
        self.saver.state.lock().unwrap().pending = None;
        if let Err(e) = write_atomic(&self.file, &self.data) {
            eprintln!("[store] save failed: {e}");
        }
    }

    pub fn save(&mut self) {
        {
            let mut st = self.saver.state.lock().unwrap();
            st.pending = Some((self.data.clone(), std::time::Instant::now() + Duration::from_millis(200)));
        }
        self.saver.cv.notify_all();
        for f in &self.on_change {
            f(&self.data);
        }
    }

    pub fn settings(&self) -> &Value {
        &self.data["settings"]
    }

    pub fn update_settings(&mut self, patch: &Value) -> Value {
        let cur = self.data["settings"].clone();
        let mcp = spread(&cur["mcp"], get(patch, "mcp"));
        let web = spread(&cur["web"], get(patch, "web"));
        let mut s = spread(&cur, patch);
        s["mcp"] = mcp;
        s["web"] = web;
        self.data["settings"] = s;
        self.save();
        self.data["settings"].clone()
    }

    pub fn get_web_token(&mut self) -> String {
        if !truthy(&self.data["webToken"]) {
            self.data["webToken"] = json!(util::random_hex(24));
            self.save();
        }
        self.data["webToken"].as_str().unwrap_or_default().to_string()
    }

    pub fn regenerate_web_token(&mut self) -> String {
        let t = util::random_hex(24);
        self.data["webToken"] = json!(t);
        self.save();
        t
    }

    // ---- projects

    pub fn hosts_project(&self) -> Value {
        json!({
            "id": HOSTS_PROJECT_ID,
            "name": "Hosts",
            "type": "local",
            "tmux": false,
            "keepAlive": true,
            "keepAliveInterval": 30,
            "keepAliveCountMax": 3,
            "x11": "off",
            "autoReconnect": false,
            "layout": self.data["hostLayout"],
            "openSessions": self.data["hostSessions"],
        })
    }

    pub fn projects(&self) -> &Vec<Value> {
        self.data["projects"].as_array().expect("projects array")
    }
    fn projects_mut(&mut self) -> &mut Vec<Value> {
        self.data["projects"].as_array_mut().expect("projects array")
    }
    pub fn hosts(&self) -> &Vec<Value> {
        self.data["hosts"].as_array().expect("hosts array")
    }
    fn hosts_mut(&mut self) -> &mut Vec<Value> {
        self.data["hosts"].as_array_mut().expect("hosts array")
    }

    pub fn get_project(&self, id: &str) -> Option<&Value> {
        self.projects().iter().find(|p| p["id"].as_str() == Some(id))
    }
    pub fn get_project_mut(&mut self, id: &str) -> Option<&mut Value> {
        self.projects_mut().iter_mut().find(|p| p["id"].as_str() == Some(id))
    }
    pub fn get_session_project(&self, id: &str) -> Option<Value> {
        if id == HOSTS_PROJECT_ID {
            Some(self.hosts_project())
        } else {
            self.get_project(id).cloned()
        }
    }
    pub fn find_project(&self, id_or_name: &str) -> Option<&Value> {
        self.get_project(id_or_name)
            .or_else(|| self.projects().iter().find(|p| p["name"].as_str() == Some(id_or_name)))
    }

    pub fn save_project(&mut self, p: &Value) -> Value {
        let proj = normalize_project(&strip_secrets(p));
        let id = proj["id"].clone();
        let arr = self.projects_mut();
        match arr.iter().position(|x| x["id"] == id) {
            Some(i) => arr[i] = proj.clone(),
            None => arr.push(proj.clone()),
        }
        if truthy(&self.data["settings"]["sortProjectsByName"]) {
            self.sort_projects();
        }
        self.save();
        proj
    }

    pub fn patch_project(&mut self, id: &str, patch: &Value) -> Option<Value> {
        let p = self.get_project_mut(id)?;
        if let (Value::Object(m), Value::Object(pm)) = (p, patch) {
            for (k, v) in pm {
                m.insert(k.clone(), v.clone());
            }
        }
        if truthy(&self.data["settings"]["sortProjectsByName"]) && patch.get("name").is_some() {
            self.sort_projects();
        }
        self.save();
        self.get_project(id).cloned()
    }

    fn sort_projects(&mut self) {
        self.projects_mut().sort_by(|a, b| {
            let an = a["name"].as_str().map(str::to_string).unwrap_or_else(|| name_string(&a["name"]));
            let bn = b["name"].as_str().map(str::to_string).unwrap_or_else(|| name_string(&b["name"]));
            util::natural_cmp(&an, &bn)
        });
    }

    pub fn set_sort_projects_by_name(&mut self, on: bool) -> bool {
        self.data["settings"]["sortProjectsByName"] = json!(on);
        if on {
            self.sort_projects();
        }
        self.save();
        on
    }

    pub fn delete_project(&mut self, id: &str) {
        self.projects_mut().retain(|p| p["id"].as_str() != Some(id));
        if let Some(c) = self.data["credentials"].as_object_mut() {
            c.remove(&format!("project:{id}"));
        }
        if let Some(shares) = self.data["remoteShares"].as_array_mut() {
            for sh in shares {
                if let Some(pids) = sh["projectIds"].as_array_mut() {
                    pids.retain(|x| x.as_str() != Some(id));
                }
            }
        }
        self.save();
    }

    pub fn move_project_to(&mut self, id: &str, before_id: &str) {
        let arr = self.projects_mut();
        let Some(i) = arr.iter().position(|p| p["id"].as_str() == Some(id)) else { return };
        if id == before_id {
            return;
        }
        let p = arr.remove(i);
        let j = if before_id.is_empty() { None } else { arr.iter().position(|x| x["id"].as_str() == Some(before_id)) };
        match j {
            Some(j) => arr.insert(j, p),
            None => arr.push(p),
        }
        self.data["settings"]["sortProjectsByName"] = json!(false);
        self.save();
    }

    pub fn move_project(&mut self, id: &str, delta: i64) {
        let arr = self.projects_mut();
        let Some(i) = arr.iter().position(|p| p["id"].as_str() == Some(id)) else { return };
        let j = i as i64 + delta;
        if j < 0 || j >= arr.len() as i64 {
            return;
        }
        arr.swap(i, j as usize);
        self.data["settings"]["sortProjectsByName"] = json!(false);
        self.save();
    }

    // ---- hosts

    pub fn get_host(&self, id: &str) -> Option<&Value> {
        self.hosts().iter().find(|h| h["id"].as_str() == Some(id))
    }
    pub fn find_host(&self, id_or_name: &str) -> Option<&Value> {
        self.get_host(id_or_name).or_else(|| {
            self.hosts()
                .iter()
                .find(|h| h["name"].as_str() == Some(id_or_name) || h["hostname"].as_str() == Some(id_or_name))
        })
    }
    pub fn save_host(&mut self, h: &Value) -> Value {
        let host = normalize_host(&strip_secrets(h));
        let id = host["id"].clone();
        let arr = self.hosts_mut();
        match arr.iter().position(|x| x["id"] == id) {
            Some(i) => arr[i] = host.clone(),
            None => arr.push(host.clone()),
        }
        self.save();
        host
    }
    pub fn delete_host(&mut self, id: &str) {
        self.hosts_mut().retain(|h| h["id"].as_str() != Some(id));
        for p in self.projects_mut() {
            if p["hostId"].as_str() == Some(id) {
                p["hostId"] = json!("");
            }
            let hosts: Vec<Value> = p["hosts"].as_array().cloned().unwrap_or_default().into_iter().filter(|x| x.as_str() != Some(id)).collect();
            p["hosts"] = Value::Array(hosts);
            let terms: Vec<Value> = p["terminals"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter(|t| t["hostId"].as_str() != Some(id))
                .collect();
            p["terminals"] = Value::Array(terms);
        }
        if let Some(c) = self.data["credentials"].as_object_mut() {
            c.remove(&format!("host:{id}"));
        }
        self.save();
    }
    pub fn move_host_to(&mut self, id: &str, before_id: &str) {
        let arr = self.hosts_mut();
        let Some(i) = arr.iter().position(|p| p["id"].as_str() == Some(id)) else { return };
        if id == before_id {
            return;
        }
        let h = arr.remove(i);
        let j = if before_id.is_empty() { None } else { arr.iter().position(|x| x["id"].as_str() == Some(before_id)) };
        match j {
            Some(j) => arr.insert(j, h),
            None => arr.push(h),
        }
        self.save();
    }
    pub fn move_host(&mut self, id: &str, delta: i64) {
        let arr = self.hosts_mut();
        let Some(i) = arr.iter().position(|p| p["id"].as_str() == Some(id)) else { return };
        let j = i as i64 + delta;
        if j < 0 || j >= arr.len() as i64 {
            return;
        }
        arr.swap(i, j as usize);
        self.save();
    }

    // ---- remotes & remote shares

    pub fn remotes(&self) -> &Vec<Value> {
        self.data["remotes"].as_array().expect("remotes array")
    }
    fn remotes_mut(&mut self) -> &mut Vec<Value> {
        self.data["remotes"].as_array_mut().expect("remotes array")
    }
    pub fn get_remote(&self, id: &str) -> Option<&Value> {
        self.remotes().iter().find(|r| r["id"].as_str() == Some(id))
    }
    pub fn get_remote_mut(&mut self, id: &str) -> Option<&mut Value> {
        self.remotes_mut().iter_mut().find(|r| r["id"].as_str() == Some(id))
    }
    pub fn save_remote(&mut self, r: &Value) -> Value {
        let mut item = normalize_remote(&strip_secrets(r));
        let id = item["id"].clone();
        // Preserve existing per-project local layouts when caller does not send them.
        if r.get("layouts").is_none() {
            if let Some(prev) = self.get_remote(id.as_str().unwrap_or_default()) {
                item["layouts"] = prev["layouts"].clone();
            }
        }
        let arr = self.remotes_mut();
        match arr.iter().position(|x| x["id"] == id) {
            Some(i) => arr[i] = item.clone(),
            None => arr.push(item.clone()),
        }
        self.save();
        item
    }
    pub fn delete_remote(&mut self, id: &str) {
        self.remotes_mut().retain(|r| r["id"].as_str() != Some(id));
        if let Some(c) = self.data["credentials"].as_object_mut() {
            c.remove(&format!("remote:{id}"));
        }
        self.save();
    }

    pub fn remote_shares(&self) -> &Vec<Value> {
        self.data["remoteShares"].as_array().expect("remoteShares array")
    }
    fn remote_shares_mut(&mut self) -> &mut Vec<Value> {
        self.data["remoteShares"].as_array_mut().expect("remoteShares array")
    }
    pub fn get_remote_share(&self, id: &str) -> Option<&Value> {
        self.remote_shares().iter().find(|s| s["id"].as_str() == Some(id))
    }
    pub fn save_remote_share(&mut self, sh: &Value) -> Value {
        let item = normalize_remote_share(sh);
        let id = item["id"].clone();
        let arr = self.remote_shares_mut();
        match arr.iter().position(|x| x["id"] == id) {
            Some(i) => arr[i] = item.clone(),
            None => arr.push(item.clone()),
        }
        self.save();
        item
    }
    pub fn delete_remote_share(&mut self, id: &str) {
        self.remote_shares_mut().retain(|s| s["id"].as_str() != Some(id));
        self.save();
    }

    // ---- credentials

    /// Rewrites every secret blob (`credentials`, `mcpLibrary[].secrets`) with `f`, which returns
    /// the replacement or `None` to keep a blob. Saves once when anything changed; returns the count.
    pub fn rewrite_secret_blobs(&mut self, f: impl Fn(&str) -> Option<String>) -> usize {
        let mut n = 0;
        if let Some(c) = self.data["credentials"].as_object_mut() {
            for v in c.values_mut() {
                if let Some(new) = v.as_str().and_then(&f) {
                    *v = Value::String(new);
                    n += 1;
                }
            }
        }
        if let Some(lib) = self.data["mcpLibrary"].as_array_mut() {
            for e in lib.iter_mut() {
                if let Some(new) = e.get("secrets").and_then(Value::as_str).and_then(&f) {
                    e["secrets"] = Value::String(new);
                    n += 1;
                }
            }
        }
        if n > 0 {
            self.save_now();
        }
        n
    }

    pub fn get_credential(&self, key: &str) -> String {
        self.data["credentials"][key].as_str().unwrap_or_default().to_string()
    }
    pub fn set_credential(&mut self, key: &str, blob: &str) {
        let c = self.data["credentials"].as_object_mut().expect("credentials object");
        if blob.is_empty() {
            c.remove(key);
        } else {
            c.insert(key.into(), json!(blob));
        }
        self.save();
    }

    // ---- import / export

    pub fn export_json(&self) -> String {
        let mut rest = self.data.as_object().cloned().unwrap_or_default();
        for k in ["tokens", "oauthClients", "oauthGrants", "credentials", "webToken", "remoteShares"] {
            rest.remove(k);
        }
        let lib = rest.shift_remove("mcpLibrary").unwrap_or(json!([]));
        let lib: Vec<Value> = lib
            .as_array()
            .cloned()
            .unwrap_or_default()
            .into_iter()
            .map(|mut e| {
                if let Some(m) = e.as_object_mut() {
                    m.shift_remove("secrets");
                }
                e
            })
            .collect();
        rest.insert("mcpLibrary".into(), Value::Array(lib));
        util::pretty(&strip_secrets(&Value::Object(rest)))
    }

    pub fn import_json(&mut self, text: &str, merge: bool) -> Result<(), String> {
        let parsed: Value = serde_json::from_str(text).map_err(|e| e.to_string())?;
        let mut incoming = normalize(&parsed);
        if merge {
            for key in ["projects", "hosts", "orchestrators", "schedules", "remotes"] {
                let items = incoming[key].as_array().cloned().unwrap_or_default();
                let arr = self.data[key].as_array_mut().expect("array");
                for it in items {
                    match arr.iter().position(|x| x["id"] == it["id"]) {
                        Some(i) => arr[i] = it,
                        None => arr.push(it),
                    }
                }
            }
        } else {
            for k in ["tokens", "oauthClients", "oauthGrants", "credentials", "webToken", "remoteShares"] {
                incoming[k] = self.data[k].clone();
            }
            let local: Vec<(Value, Value)> = self.data["mcpLibrary"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|e| (e["id"].clone(), e.get("secrets").cloned().unwrap_or(Value::Null)))
                .collect();
            let lib: Vec<Value> = incoming["mcpLibrary"]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .map(|mut e| {
                    let m = e.as_object_mut();
                    if let Some(m) = m {
                        m.shift_remove("secrets");
                        let id = m.get("id").cloned().unwrap_or(Value::Null);
                        if let Some((_, s)) = local.iter().find(|(i, _)| *i == id) {
                            if truthy(s) {
                                m.insert("secrets".into(), s.clone());
                            }
                        }
                    }
                    e
                })
                .collect();
            incoming["mcpLibrary"] = Value::Array(lib);
            self.data = incoming;
        }
        if truthy(&self.data["settings"]["sortProjectsByName"]) {
            self.sort_projects();
        }
        self.save();
        Ok(())
    }
}

fn name_string(v: &Value) -> String {
    if truthy(v) {
        util::js_string(v)
    } else {
        String::new()
    }
}

impl Drop for Store {
    fn drop(&mut self) {
        let pending = self.saver.state.lock().unwrap().pending.is_some();
        if pending {
            self.save_now();
        }
        self.saver.state.lock().unwrap().shutdown = true;
        self.saver.cv.notify_all();
    }
}

fn saver_loop(s: Arc<Saver>, file: PathBuf) {
    let mut st = s.state.lock().unwrap();
    loop {
        if st.shutdown {
            return;
        }
        match &st.pending {
            None => st = s.cv.wait(st).unwrap(),
            Some((_, due)) => {
                let now = std::time::Instant::now();
                if now >= *due {
                    let (data, _) = st.pending.take().unwrap();
                    drop(st);
                    if let Err(e) = write_atomic(&file, &data) {
                        eprintln!("[store] save failed: {e}");
                    }
                    st = s.state.lock().unwrap();
                } else {
                    let d = *due - now;
                    st = s.cv.wait_timeout(st, d).unwrap().0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_defaults_and_psremote() {
        let p = normalize_project(&json!({"name": "x", "type": "psremote", "port": "2222", "psremote": {"a": 1}, "hosts": ["a", "", "a", 3], "layout": {"openTools": ["git", "git", 1]}}));
        assert_eq!(p["type"], "ssh");
        assert_eq!(p["remoteOs"], "windows");
        assert_eq!(p["port"], 22);
        assert_eq!(p["tmux"], false);
        assert!(p.get("psremote").is_none());
        assert_eq!(p["hosts"], json!(["a"]));
        assert_eq!(p["layout"], json!({"mode": "tabs", "active": null, "openTools": ["git"]}));
        assert_eq!(p["defaultSession"]["name"], "shell");
        assert!(p["id"].as_str().unwrap().len() > 10);
        let p = normalize_project(&json!({"port": "2222", "remoteOs": "mac"}));
        assert_eq!(p["port"], 2222);
        assert_eq!(p["remoteOs"], "posix");
    }

    #[test]
    fn normalizes_hosts() {
        let h = normalize_host(&json!({"hostname": "box", "tags": "a, b,,c", "port": "x"}));
        assert_eq!(h["name"], "box");
        assert_eq!(h["tags"], json!(["a", "b", "c"]));
        assert_eq!(h["port"], 22);
        assert_eq!(normalize_host(&json!({}))["name"], "host");
    }

    #[test]
    fn strips_secrets_recursively() {
        let v = strip_secrets(&json!({"a": {"Password": 1, "b": [{"passphrase": 2, "c": 3}]}, "passwd": 4}));
        assert_eq!(v, json!({"a": {"b": [{"c": 3}]}}));
    }

    #[test]
    fn normalize_merges_nested_settings() {
        let n = normalize(&json!({"settings": {"fontSize": 15, "mcp": {"port": 1}}, "credentials": [], "webToken": 5}));
        assert_eq!(n["settings"]["fontSize"], 15);
        assert_eq!(n["settings"]["mcp"]["port"], 1);
        assert_eq!(n["settings"]["mcp"]["bind"], "127.0.0.1");
        assert_eq!(n["settings"]["web"]["port"], 47901);
        assert_eq!(n["credentials"], json!({}));
        assert_eq!(n["webToken"], "");
        assert_eq!(normalize(&json!(null))["projects"], json!([]));
    }

    #[test]
    fn persists_atomically_and_keeps_broken_files() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("config.json"), "{not json").unwrap();
        {
            let mut s = Store::new(dir.path());
            assert!(std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("config.json.broken-")));
            s.save_project(&json!({"id": "p1", "name": "P", "password": "x"}));
        } // drop flushes the pending save
        let text = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
        assert!(text.contains("\"p1\"") && !text.contains("password"));
        let s = Store::new(dir.path());
        assert_eq!(s.get_project("p1").unwrap()["name"], "P");
    }

    #[test]
    fn debounced_save_writes_after_200ms() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        s.save_host(&json!({"id": "h1", "hostname": "x"}));
        assert!(!dir.path().join("config.json").exists());
        std::thread::sleep(Duration::from_millis(450));
        assert!(std::fs::read_to_string(dir.path().join("config.json")).unwrap().contains("h1"));
    }

    #[test]
    fn export_import_rules() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        s.data["mcpLibrary"] = json!([{"id": "m1", "name": "a", "secrets": "enc:LOCAL"}]);
        s.data["tokens"] = json!([{"id": "t"}]);
        s.set_credential("host:h", "enc:x");
        let out = s.export_json();
        assert!(!out.contains("enc:LOCAL") && !out.contains("tokens") && !out.contains("credentials"));
        s.import_json(r#"{"projects":[{"id":"p2","name":"b"}],"mcpLibrary":[{"id":"m1","secrets":"enc:OTHER"},{"id":"m2","secrets":"enc:Y"}]}"#, false).unwrap();
        assert_eq!(s.data["mcpLibrary"][0]["secrets"], "enc:LOCAL");
        assert!(s.data["mcpLibrary"][1].get("secrets").is_none());
        assert_eq!(s.data["tokens"][0]["id"], "t");
        assert_eq!(s.get_credential("host:h"), "enc:x");
        s.import_json(r#"{"projects":[{"id":"p3","name":"c"}]}"#, true).unwrap();
        assert_eq!(s.projects().len(), 2);
    }

    #[test]
    fn rewrite_secret_blobs_covers_credentials_and_library() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        s.data["mcpLibrary"] = json!([{"id": "m1", "secrets": "enc:A"}, {"id": "m2"}, {"id": "m3", "secrets": "plain:e30="}]);
        s.set_credential("host:h", "enc:B");
        s.set_credential("project:p", "enc2:C");
        let f = |b: &str| b.strip_prefix("enc:").map(|r| format!("enc2:{r}"));
        assert_eq!(s.rewrite_secret_blobs(f), 2);
        assert_eq!(s.data["mcpLibrary"][0]["secrets"], "enc2:A");
        assert!(s.data["mcpLibrary"][1].get("secrets").is_none());
        assert_eq!(s.data["mcpLibrary"][2]["secrets"], "plain:e30=");
        assert_eq!(s.get_credential("host:h"), "enc2:B");
        assert_eq!(s.get_credential("project:p"), "enc2:C");
        assert!(std::fs::read_to_string(dir.path().join("config.json")).unwrap().contains("enc2:B"));
        assert_eq!(s.rewrite_secret_blobs(f), 0);
    }

    #[test]
    fn ordering_and_delete_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        for (id, n) in [("a", "b10"), ("b", "B2"), ("c", "a")] {
            s.save_project(&json!({"id": id, "name": n, "hostId": "h", "hosts": ["h", "k"], "terminals": [{"hostId": "h"}, {"name": "t"}]}));
        }
        s.set_sort_projects_by_name(true);
        let names: Vec<_> = s.projects().iter().map(|p| p["name"].as_str().unwrap().to_string()).collect();
        assert_eq!(names, ["a", "B2", "b10"]);
        s.move_project_to("c", "");
        assert_eq!(s.projects()[2]["id"], "c");
        assert_eq!(s.settings()["sortProjectsByName"], false);
        s.move_project("c", -1);
        assert_eq!(s.projects()[1]["id"], "c");
        s.delete_host("h");
        let p = s.get_project("a").unwrap();
        assert_eq!(p["hostId"], "");
        assert_eq!(p["hosts"], json!(["k"]));
        assert_eq!(p["terminals"], json!([{"name": "t"}]));
    }

    #[test]
    fn remotes_and_shares_roundtrip_and_export_rules() {
        let dir = tempfile::tempdir().unwrap();
        let mut s = Store::new(dir.path());
        s.save_project(&json!({"id": "p1", "name": "Alpha"}));
        s.save_project(&json!({"id": "p2", "name": "Beta"}));
        let sh = s.save_remote_share(&json!({
            "id": "sh1",
            "name": "Laptop",
            "hash": "deadbeef",
            "prefix": "tcr_12345678",
            "projectIds": ["p1", "p2", "p1"],
            "allProjects": false,
            "allowEditProject": false,
        }));
        assert_eq!(sh["projectIds"], json!(["p1", "p2"]));
        let rem = s.save_remote(&json!({
            "id": "r1",
            "name": "Home",
            "url": "https://home.example:47901/",
            "selectedProjects": ["p1", "p1"],
        }));
        assert_eq!(rem["url"], "https://home.example:47901");
        assert_eq!(rem["selectedProjects"], json!(["p1"]));
        s.set_credential("remote:r1", "enc:SECRET");

        // Deleting a project prunes it from remoteShares.
        s.delete_project("p2");
        assert_eq!(s.get_remote_share("sh1").unwrap()["projectIds"], json!(["p1"]));

        // Export strips remoteShares and credentials, keeps remotes.
        let exported = s.export_json();
        assert!(!exported.contains("remoteShares") && !exported.contains("deadbeef") && !exported.contains("enc:SECRET"));
        assert!(exported.contains("\"r1\""));

        // Import replace preserves local remoteShares.
        s.import_json(r#"{"projects":[],"remotes":[{"id":"r2","url":"http://box:47901"}]}"#, false).unwrap();
        assert!(s.get_remote_share("sh1").is_some());
        assert_eq!(s.remotes().len(), 1);
        assert_eq!(s.remotes()[0]["id"], "r2");

        // Deleting a remote also removes its stored token credential.
        s.set_credential("remote:r2", "enc:TOK2");
        s.delete_remote("r2");
        assert!(s.get_credential("remote:r2").is_empty());
    }
}

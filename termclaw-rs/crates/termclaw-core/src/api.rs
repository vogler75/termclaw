//! The renderer API (`window.api.<method>(...args)`), shared by Tauri IPC and the Web UI server.
//! Modules register their methods in a [`Registry`]; [`dispatch`] calls them by name.
use crate::core::Core;
use crate::store::HOSTS_PROJECT_ID;
use crate::util;
use futures::future::BoxFuture;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::Arc;

pub type ApiResult = Result<Value, String>;
type Handler = Arc<dyn Fn(Arc<Core>, Args) -> BoxFuture<'static, ApiResult> + Send + Sync>;

/// Positional arguments of an API call (missing ones read as `undefined` → Null).
#[derive(Clone, Debug, Default)]
pub struct Args(pub Vec<Value>);

impl Args {
    pub fn get(&self, i: usize) -> &Value {
        static NULL: Value = Value::Null;
        self.0.get(i).unwrap_or(&NULL)
    }
    pub fn value(&self, i: usize) -> Value {
        self.get(i).clone()
    }
    /// `String(arg)`, "" for null/undefined.
    pub fn str(&self, i: usize) -> String {
        match self.get(i) {
            Value::Null => String::new(),
            v => util::js_string(v),
        }
    }
    pub fn bool(&self, i: usize) -> bool {
        util::truthy(self.get(i))
    }
    pub fn f64(&self, i: usize) -> f64 {
        util::js_number(self.get(i)).unwrap_or(0.0)
    }
    pub fn i64(&self, i: usize) -> i64 {
        self.f64(i) as i64
    }
    /// An object argument (`args = {}` default).
    pub fn obj(&self, i: usize) -> Value {
        match self.get(i) {
            Value::Object(_) => self.value(i),
            _ => json!({}),
        }
    }
}

#[derive(Default, Clone)]
pub struct Registry {
    methods: HashMap<String, Handler>,
}

impl Registry {
    /// A synchronous method.
    pub fn sync<F>(&mut self, name: &str, f: F)
    where
        F: Fn(&Arc<Core>, &Args) -> ApiResult + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        self.methods.insert(
            name.into(),
            Arc::new(move |core, args| {
                let f = f.clone();
                Box::pin(async move { f(&core, &args) })
            }),
        );
    }

    /// An async method.
    pub fn r#async<F, Fut>(&mut self, name: &str, f: F)
    where
        F: Fn(Arc<Core>, Args) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = ApiResult> + Send + 'static,
    {
        let f = Arc::new(f);
        self.methods.insert(name.into(), Arc::new(move |core, args| Box::pin(f(core, args))));
    }

    /// A blocking method (runs on the blocking thread pool: ssh/git/docker commands, file IO).
    pub fn blocking<F>(&mut self, name: &str, f: F)
    where
        F: Fn(&Arc<Core>, &Args) -> ApiResult + Send + Sync + 'static,
    {
        let f = Arc::new(f);
        self.methods.insert(
            name.into(),
            Arc::new(move |core, args| {
                let f = f.clone();
                Box::pin(async move {
                    tokio::task::spawn_blocking(move || f(&core, &args)).await.map_err(|e| e.to_string())?
                })
            }),
        );
    }

    pub fn has(&self, name: &str) -> bool {
        self.methods.contains_key(name)
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.methods.keys().cloned().collect();
        v.sort();
        v
    }
}

/// Calls an API method by name (`Unknown API method X` for names nobody registered).
pub async fn dispatch(core: &Arc<Core>, method: &str, args: Vec<Value>) -> ApiResult {
    let h = core.api.read().unwrap().methods.get(method).cloned();
    match h {
        Some(h) => h(core.clone(), Args(args)).await,
        None => Err(format!("Unknown API method {method}")),
    }
}

/// Names of all registered methods.
pub fn methods(core: &Core) -> Vec<String> {
    core.api.read().unwrap().names()
}

pub fn ok() -> ApiResult {
    Ok(Value::Null)
}

/// JSON.stringify of selected fields, to compare connection settings.
fn conn_key(p: &Value, fields: &[&str]) -> String {
    Value::Array(fields.iter().map(|f| util::get(p, f).clone()).collect()).to_string()
}

const CONN: [&str; 7] = ["type", "hostId", "host", "user", "hostUser", "port", "wslDistro"];

/// The methods that only need the store, secrets and platform.
pub fn register_base(core: &Arc<Core>, r: &mut Registry) {
    crate::sessions::register(core, r);
    r.sync("getState", |c, _| Ok(c.get_state()));
    r.sync("methods", |c, _| Ok(json!(methods(c))));

    // projects
    r.sync("saveProject", |c, a| {
        let p = a.obj(0);
        let id = util::s(&p, "id").to_string();
        let before = if id.is_empty() { None } else { c.store().get_project(&id).cloned() };
        let saved = c.store().save_project(&p);
        if let Some(before) = before {
            let sid = util::s(&saved, "id");
            if util::get(&before, "forwards") != util::get(&saved, "forwards") {
                c.fire("forwards:restart", &json!(sid));
            }
            let with = |x: &'static str| {
                let mut f = CONN.to_vec();
                f.push(x);
                f
            };
            if conn_key(&before, &with("docker")) != conn_key(&saved, &with("docker")) {
                c.fire("docker:reset", &json!(sid));
            }
            if conn_key(&before, &with("monitor")) != conn_key(&saved, &with("monitor")) {
                c.fire("monitor:reset", &json!(sid));
            }
            let mut g = CONN.to_vec();
            g.extend(["directory", "git"]);
            if conn_key(&before, &g) != conn_key(&saved, &g) {
                c.fire("git:reset", &json!(sid));
            }
        }
        Ok(saved)
    });
    r.sync("deleteProject", |c, a| {
        let id = a.str(0);
        c.fire("project:deleting", &json!(id));
        for k in ["docker:reset", "monitor:reset", "git:reset"] {
            c.fire(k, &json!(id));
        }
        c.store().delete_project(&id);
        ok()
    });
    r.sync("moveProject", |c, a| {
        c.store().move_project(&a.str(0), a.i64(1));
        ok()
    });
    r.sync("moveProjectTo", |c, a| {
        c.store().move_project_to(&a.str(0), &a.str(1));
        ok()
    });
    r.sync("setSortProjectsByName", |c, a| Ok(json!(c.store().set_sort_projects_by_name(a.bool(0)))));
    r.sync("setLayout", |c, a| {
        let (id, layout) = (a.str(0), a.value(1));
        let mut st = c.store();
        if id == HOSTS_PROJECT_ID {
            let merged = util::spread(util::get(&st.data, "hostLayout"), &layout);
            st.data["hostLayout"] = merged;
            st.save();
        } else if let Some(p) = st.get_project_mut(&id) {
            p["layout"] = util::spread(util::get(p, "layout"), &layout);
            st.save();
        }
        ok()
    });

    // hosts
    r.sync("saveHost", |c, a| {
        let h = c.store().save_host(&a.obj(0));
        c.fire("host:saved", &h);
        Ok(h)
    });
    r.sync("deleteHost", |c, a| {
        c.store().delete_host(&a.str(0));
        ok()
    });
    r.sync("moveHost", |c, a| {
        c.store().move_host(&a.str(0), a.i64(1));
        ok()
    });
    r.sync("moveHostTo", |c, a| {
        c.store().move_host_to(&a.str(0), &a.str(1));
        ok()
    });
    r.sync("setSshPassword", |c, a| {
        let key = a.str(0);
        let re = regex::Regex::new(r"^(host|project):([\w-]+)$").unwrap();
        let m = re.captures(&key).ok_or("invalid key")?;
        let (kind, id) = (m[1].to_string(), m[2].to_string());
        let pw = a.get(1);
        let has = util::truthy(pw);
        let blob = if has { c.secrets.encrypt(&json!({"password": util::js_string(pw)})) } else { String::new() };
        c.store().set_credential(&key, &blob);
        let affected: Vec<String> = c
            .store()
            .projects()
            .iter()
            .filter(|p| if kind == "host" { util::s(p, "hostId") == id } else { util::s(p, "id") == id })
            .map(|p| util::s(p, "id").to_string())
            .collect();
        for pid in affected {
            for k in ["docker:reset", "monitor:reset", "git:reset"] {
                c.fire(k, &json!(pid));
            }
        }
        Ok(json!({"stored": has, "encrypted": c.secrets.available()}))
    });

    // settings, web token, import/export
    r.sync("webStatus", |c, _| Ok(c.web_status_info()));
    r.sync("webRegenerateToken", |c, _| {
        c.store().regenerate_web_token();
        let info = c.web_status_info();
        c.send("web:status", info.clone());
        c.platform.sync_tray();
        Ok(info)
    });
    r.r#async("updateSettings", |c, a| async move {
        let listener = |m: &Value| conn_key(m, &["enabled", "port", "bind"]);
        let (prev_mcp, prev_web) = {
            let st = c.store();
            (listener(util::get(st.settings(), "mcp")), listener(util::get(st.settings(), "web")))
        };
        let s = c.store().update_settings(&a.obj(0));
        if listener(util::get(&s, "mcp")) != prev_mcp {
            c.fire("mcp:restart", &Value::Null);
        }
        if listener(util::get(&s, "web")) != prev_web {
            c.fire("web:restart", &Value::Null);
        }
        c.fire("settings:changed", &s);
        c.platform.sync_tray();
        Ok(s)
    });
    r.blocking("exportConfig", |c, _| {
        let Some(path) = c.platform.save_dialog("Export configuration", "termclaw.json")? else { return ok() };
        let text = c.store().export_json();
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok(json!(path.to_string_lossy()))
    });
    r.blocking("importConfig", |c, a| {
        let files = c.platform.open_file_dialog("Import configuration", false)?;
        let Some(path) = files.first() else { return ok() };
        let text = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        c.store().import_json(&text, a.bool(0))?;
        c.fire("config:imported", &Value::Null);
        Ok(json!(path.to_string_lossy()))
    });
    r.sync("importConfigText", |c, a| {
        c.store().import_json(&a.str(0), a.bool(1))?;
        c.fire("config:imported", &Value::Null);
        ok()
    });
    r.sync("exportConfigText", |c, _| Ok(json!(c.store().export_json())));
    r.sync("openDataDir", |c, _| Ok(json!(c.platform.open_path(&c.data_dir.to_string_lossy()))));
    r.sync("copy", |c, a| {
        c.platform.copy_text(&a.str(0));
        ok()
    });
    r.sync("paste", |c, _| {
        c.platform.trigger_paste();
        ok()
    });
    r.sync("openExternal", |c, a| {
        let url = a.str(0);
        if url.starts_with("http://") || url.starts_with("https://") {
            c.platform.open_external(&url);
        }
        ok()
    });
    r.sync("showInFolder", |c, a| {
        c.platform.show_in_folder(&a.str(0));
        ok()
    });
    // bytes: an array of numbers (JSON) — the Tauri bridge also has a raw binary route.
    r.blocking("saveImage", |c, a| {
        let bytes = json_bytes(a.get(0));
        let dir = c.platform.temp_dir().join("termclaw-paste");
        crate::images::save_image(&dir, &bytes, &a.str(1)).map(|p| json!(p.to_string_lossy()))
    });
    r.sync("setActive", |c, a| {
        let id = a.str(0);
        *c.active_session.lock().unwrap() = if id.is_empty() { None } else { Some(id) };
        ok()
    });
    r.sync("auditList", |c, _| Ok(json!(c.audit.list(usize::MAX))));

    // MCP library (servers to deploy to coding agents)
    r.sync("libraryGet", |c, a| {
        let id = a.str(0);
        let e = c.store().data["mcpLibrary"].as_array().and_then(|l| l.iter().find(|x| util::s(x, "id") == id).cloned());
        let Some(mut e) = e else { return ok() };
        let blob = e.as_object_mut().and_then(|m| m.remove("secrets")).and_then(|b| b.as_str().map(str::to_string)).unwrap_or_default();
        Ok(util::spread(&e, &c.secrets.decrypt(&blob)))
    });
    r.sync("librarySave", |c, a| {
        let entry = a.obj(0);
        let mut rest = entry.as_object().cloned().unwrap_or_default();
        let env = rest.remove("env").filter(util::truthy).unwrap_or(json!({}));
        let headers = rest.remove("headers").filter(util::truthy).unwrap_or(json!({}));
        rest.remove("envKeys");
        rest.remove("headerKeys");
        let id = Some(util::s(&entry, "id").to_string()).filter(|s| !s.is_empty()).unwrap_or_else(util::uid);
        let mut e = serde_json::Map::new();
        for (k, v) in rest {
            e.insert(k, v);
        }
        e.insert("id".into(), json!(id));
        e.insert("secrets".into(), json!(c.secrets.encrypt(&json!({"env": env, "headers": headers}))));
        let e = Value::Object(e);
        let mut st = c.store();
        if !st.data["mcpLibrary"].is_array() {
            st.data["mcpLibrary"] = json!([]);
        }
        let list = st.data["mcpLibrary"].as_array_mut().unwrap();
        match list.iter().position(|x| util::s(x, "id") == id) {
            Some(i) => list[i] = e,
            None => list.push(e),
        }
        st.save();
        Ok(json!(id))
    });
    r.sync("libraryDelete", |c, a| {
        let id = a.str(0);
        let mut st = c.store();
        if let Some(l) = st.data["mcpLibrary"].as_array_mut() {
            l.retain(|x| util::s(x, "id") != id);
        }
        remove_from_agent_setup(&mut st.data, "mcp", &id);
        st.save();
        ok()
    });
}

/// Removes a library id from every project's `agentSetup.<key>` list.
pub fn remove_from_agent_setup(data: &mut Value, key: &str, id: &str) {
    if let Some(ps) = data["projects"].as_array_mut() {
        for p in ps {
            if let Some(setup) = p.get_mut("agentSetup").filter(|s| s.is_object()) {
                let list: Vec<Value> = setup[key].as_array().cloned().unwrap_or_default().into_iter().filter(|x| x.as_str() != Some(id)).collect();
                setup[key] = Value::Array(list);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::CliOptions;
    use crate::platform::HeadlessPlatform;

    fn core() -> (tempfile::TempDir, Arc<Core>) {
        std::env::set_var("TERMCLAW_SECRETS", "plain");
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[]);
        (d, c)
    }

    #[tokio::test]
    async fn state_and_unknown_method() {
        let (_d, c) = core();
        let st = dispatch(&c, "getState", vec![]).await.unwrap();
        assert!(st["config"]["projects"].is_array());
        assert!(st["config"].get("webToken").is_none());
        assert_eq!(st["sessions"], json!([]));
        assert!(dispatch(&c, "nope", vec![]).await.unwrap_err().contains("Unknown API method nope"));
    }

    #[tokio::test]
    async fn library_secrets_stay_private() {
        let (_d, c) = core();
        let id = dispatch(&c, "librarySave", vec![json!({"name": "x", "env": {"TOKEN": "s3cret"}})]).await.unwrap();
        let cfg = c.public_config();
        let e = &cfg["mcpLibrary"][0];
        assert_eq!(e["envKeys"], json!(["TOKEN"]));
        assert!(e.get("secrets").is_none());
        let full = dispatch(&c, "libraryGet", vec![id.clone()]).await.unwrap();
        assert_eq!(full["env"]["TOKEN"], "s3cret");
        dispatch(&c, "libraryDelete", vec![id]).await.unwrap();
        assert_eq!(c.public_config()["mcpLibrary"], json!([]));
    }

    #[tokio::test]
    async fn ssh_password_and_lookup() {
        let (_d, c) = core();
        assert!(dispatch(&c, "setSshPassword", vec![json!("bad key"), json!("x")]).await.is_err());
        let r = dispatch(&c, "setSshPassword", vec![json!("host:h1"), json!("pw")]).await.unwrap();
        assert_eq!(r["stored"], true);
        assert_eq!(c.askpass_password(&json!({"id": "p"}), Some(&json!({"id": "h1"}))), "pw");
        dispatch(&c, "setSshPassword", vec![json!("project:p"), json!("own")]).await.unwrap();
        assert_eq!(c.askpass_password(&json!({"id": "p"}), Some(&json!({"id": "h1"}))), "own");
        assert_eq!(c.public_config()["storedPasswords"], json!(["host:h1", "project:p"]));
    }

    #[test]
    fn cli_parse() {
        let o = CliOptions::parse(&["x".into(), "--web-port=5000".into(), "--headless".into()]);
        assert_eq!(o.web_enabled, Some(true));
        assert_eq!(o.web_port, Some(5000));
        assert!(o.headless);
    }
}

/// Image bytes from JSON: an array of numbers, or a JSON-serialized `Uint8Array`
/// (`{"0":137,"1":80,...}`, what the Web UI bridge sends).
fn json_bytes(v: &Value) -> Vec<u8> {
    if let Some(arr) = v.as_array() {
        return arr.iter().map(|b| b.as_u64().unwrap_or(0) as u8).collect();
    }
    let Some(obj) = v.as_object() else { return Vec::new() };
    let mut out = vec![0u8; obj.len()];
    for (k, b) in obj {
        match k.parse::<usize>() {
            Ok(i) if i < out.len() => out[i] = b.as_u64().unwrap_or(0) as u8,
            _ => return Vec::new(),
        }
    }
    out
}

#[cfg(test)]
mod json_bytes_tests {
    use super::*;
    #[test]
    fn array_and_typed_array_object() {
        assert_eq!(json_bytes(&json!([137, 80, 78])), vec![137, 80, 78]);
        assert_eq!(json_bytes(&json!({"1": 80, "0": 137, "2": 78})), vec![137, 80, 78]);
        assert!(json_bytes(&json!({"x": 1})).is_empty());
        assert!(json_bytes(&json!(null)).is_empty());
    }
}

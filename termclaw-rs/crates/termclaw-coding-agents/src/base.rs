//! Port of coding-agents/base.js: the coding agent description and the pure config merge helpers.
//!
//! An agent describes one CLI coding agent: how to detect and install it, where it keeps MCP
//! configuration and skills, and how to merge our managed MCP servers into its config.
//! Merging is pure (file content in, file content out); the deploy runner does all I/O on the target.
//!
//! MCP server (library entry, resolved): `{ name, type: 'stdio' | 'http', command, args: [], env: {}, url, headers: {} }`
use crate::target::{Detect, Kind, Loc};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::OnceLock;
use termclaw_core::util::js_string;

/// Install commands per shell kind (`npm` is the fallback for both).
#[derive(Clone, Debug, Default)]
pub struct Install {
    pub posix: Option<&'static str>,
    pub powershell: Option<&'static str>,
    pub npm: Option<&'static str>,
}

impl Install {
    pub fn to_json(&self) -> Value {
        let mut m = Map::new();
        for (k, v) in [("posix", self.posix), ("powershell", self.powershell), ("npm", self.npm)] {
            if let Some(v) = v {
                m.insert(k.into(), json!(v));
            }
        }
        Value::Object(m)
    }
}

/// Format of an MCP config file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Json,
    Toml,
}

/// MCP config file of an agent in one scope.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct McpFile {
    pub loc: Loc,
    pub format: Format,
}

/// Result of a merge: new content, and the names added / removed / skipped (`{name, reason}`).
#[derive(Clone, Debug, Default)]
pub struct MergeResult {
    pub content: String,
    pub added: Vec<String>,
    pub removed: Vec<String>,
    pub skipped: Vec<Value>,
}

pub type EntryFn = fn(&Value, &Detect) -> Value;

/// How an agent stores MCP servers.
#[derive(Clone, Copy)]
pub enum Style {
    /// A JSON map of servers at a dotted key path (chosen by the detected version).
    Json { key: fn(&Detect) -> &'static str, stdio: EntryFn, http: EntryFn },
    /// Codex: `[mcp_servers.<name>]` tables inside our managed TOML block.
    Toml,
}

/// One supported coding agent (base.js `CodingAgent` and its registry subclasses).
#[derive(Clone)]
pub struct CodingAgent {
    pub id: &'static str,
    pub name: &'static str,
    pub bin: &'static str,
    pub version_args: &'static str,
    pub homepage: &'static str,
    pub install: Install,
    /// Scopes the agent supports for MCP config: "project" and/or "user".
    pub mcp_scopes: Vec<&'static str>,
    pub skill_scopes: Vec<&'static str>,
    pub notes: &'static str,
    pub(crate) mcp_project: Option<McpFile>,
    pub(crate) mcp_user: Option<McpFile>,
    pub(crate) skills_project: Option<Loc>,
    pub(crate) skills_user: Option<Loc>,
    pub(crate) style: Style,
}

impl CodingAgent {
    pub fn install_command(&self, kind: Kind) -> Option<&'static str> {
        let k = match kind {
            Kind::Posix => self.install.posix,
            Kind::PowerShell => self.install.powershell,
        };
        k.or(self.install.npm)
    }

    /// Config file for MCP servers, or None if not supported in this scope.
    pub fn mcp_file(&self, scope: &str) -> Option<McpFile> {
        match scope {
            "project" => self.mcp_project.clone(),
            "user" => self.mcp_user.clone(),
            _ => None,
        }
    }

    /// Directory that holds skill folders, or None.
    pub fn skills_dir(&self, scope: &str) -> Option<Loc> {
        match scope {
            "project" => self.skills_project.clone(),
            "user" => self.skills_user.clone(),
            _ => None,
        }
    }

    pub fn supports_mcp(&self, scope: &str) -> bool {
        self.mcp_scopes.contains(&scope)
    }
    pub fn supports_skills(&self, scope: &str) -> bool {
        self.skill_scopes.contains(&scope)
    }

    /// The JSON key path for the servers map (JSON agents only).
    pub fn key_for(&self, det: &Detect) -> Option<&'static str> {
        match self.style {
            Style::Json { key, .. } => Some(key(det)),
            Style::Toml => None,
        }
    }

    /// Merge servers into the config file content. `managed` = names this app added before (to remove).
    pub fn apply_mcp(&self, content: Option<&str>, servers: &[Value], managed: &[String], _kind: Kind, det: &Detect) -> Result<MergeResult, String> {
        match self.style {
            Style::Json { key, stdio, http } => {
                let path: Vec<&str> = key(det).split('.').collect();
                merge_json_servers(content, servers, managed, &path, |s| if s["type"] == "http" { http(s, det) } else { stdio(s, det) })
            }
            Style::Toml => Ok(merge_toml_block(content.unwrap_or(""), servers, "mcp_servers", codex_lines)),
        }
    }
}

fn codex_lines(s: &Value) -> Vec<String> {
    if s["type"] == "http" {
        let mut l = vec![format!("url = {}", toml_str(&s["url"]))];
        if non_empty(&s["headers"]).is_some() {
            l.push(format!("http_headers = {}", toml_inline(&s["headers"])));
        }
        l
    } else {
        let mut l = vec![format!("command = {}", toml_str(&s["command"])), format!("args = {}", toml_arr(&s["args"]))];
        if non_empty(&s["env"]).is_some() {
            l.push(format!("env = {}", toml_inline(&s["env"])));
        }
        l
    }
}

/// `o` if it is a non-empty object (JS `nonEmpty`).
pub fn non_empty(v: &Value) -> Option<&Value> {
    v.as_object().filter(|m| !m.is_empty()).map(|_| v)
}

/// Builds a JSON object, leaving out keys whose value is None or Null (JS `undefined`).
pub fn entry(pairs: Vec<(&str, Option<Value>)>) -> Value {
    let mut m = Map::new();
    for (k, v) in pairs {
        if let Some(v) = v.filter(|v| !v.is_null()) {
            m.insert(k.into(), v);
        }
    }
    Value::Object(m)
}

// ---------- helpers ----------

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

/// Parse JSON that may contain comments / trailing commas (JSONC). Empty input = {}.
pub fn parse_jsonc(text: Option<&str>) -> Result<Value, String> {
    let text = match text {
        Some(t) if !t.trim().is_empty() => t,
        _ => return Ok(json!({})),
    };
    if let Ok(v) = serde_json::from_str(text) {
        return Ok(v);
    }
    static C: OnceLock<Regex> = OnceLock::new();
    static T: OnceLock<Regex> = OnceLock::new();
    let stripped = re(&C, r#"("(?:\\.|[^"\\])*")|//[^\n]*|/\*[\s\S]*?\*/"#)
        .replace_all(text, |c: &regex::Captures| c.get(1).map(|m| m.as_str().to_string()).unwrap_or_default());
    let stripped = re(&T, r",(\s*[}\]])").replace_all(&stripped, "$1");
    serde_json::from_str(&stripped).map_err(|e| e.to_string())
}

/// Generic JSON merge: obj[key] is a map of servers; replace managed ones, keep everything else.
/// `path` is the key path (e.g. `["mcp", "servers"]`).
pub fn merge_json_servers(
    content: Option<&str>,
    servers: &[Value],
    managed: &[String],
    path: &[&str],
    to_entry: impl Fn(&Value) -> Value,
) -> Result<MergeResult, String> {
    let mut data = parse_jsonc(content)?;
    if !data.is_object() {
        return Err("the config file does not contain a JSON object".into());
    }
    let mut container = &mut data;
    for k in path {
        if !container.get(*k).is_some_and(|v| v.is_object() || v.is_array()) {
            container[*k] = json!({});
        }
        container = container.get_mut(*k).unwrap();
    }
    let map = match container {
        Value::Object(m) => m,
        _ => return Err("the MCP server list is not a JSON object".into()),
    };
    let name = |s: &Value| js_string(&s["name"]);
    let wanted: Vec<String> = servers.iter().map(name).collect();
    let mut removed = vec![];
    for n in managed {
        if !wanted.contains(n) && map.contains_key(n) {
            map.shift_remove(n);
            removed.push(n.clone());
        }
    }
    let mut added = vec![];
    let mut skipped = vec![];
    for s in servers {
        let n = name(s);
        if map.contains_key(&n) && !managed.contains(&n) {
            skipped.push(json!({"name": n, "reason": "already defined by the user — left unchanged"}));
            continue;
        }
        map.insert(n.clone(), to_entry(s));
        added.push(n);
    }
    let content = serde_json::to_string_pretty(&data).map_err(|e| e.to_string())? + "\n";
    Ok(MergeResult { content, added, removed, skipped })
}

pub const BLOCK_START: &str = "# >>> termclaw (managed, do not edit) >>>";
pub const BLOCK_END: &str = "# <<< termclaw <<<";

/// TOML basic string (JSON-compatible escapes).
pub fn toml_str(v: &Value) -> String {
    let s = match v {
        Value::String(s) => s.clone(),
        Value::Null => "undefined".into(),
        other => js_string(other),
    };
    serde_json::to_string(&s).unwrap()
}

pub fn toml_key(k: &str) -> String {
    if !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        k.to_string()
    } else {
        serde_json::to_string(k).unwrap()
    }
}

pub fn toml_arr(a: &Value) -> String {
    let items: Vec<String> = a.as_array().map(|a| a.iter().map(toml_str).collect()).unwrap_or_default();
    format!("[{}]", items.join(", "))
}

pub fn toml_inline(o: &Value) -> String {
    let items: Vec<String> =
        o.as_object().map(|m| m.iter().map(|(k, v)| format!("{} = {}", toml_key(k), toml_str(v))).collect()).unwrap_or_default();
    format!("{{ {} }}", items.join(", "))
}

/// TOML: we own a marked block; everything outside it stays untouched.
pub fn merge_toml_block(text: &str, servers: &[Value], table_prefix: &str, to_lines: impl Fn(&Value) -> Vec<String>) -> MergeResult {
    let block = Regex::new(&format!(r"\n?{}[\s\S]*?{}\n?", regex::escape(BLOCK_START), regex::escape(BLOCK_END))).unwrap();
    static NL3: OnceLock<Regex> = OnceLock::new();
    let outside = block.replace_all(text, "\n");
    let outside = re(&NL3, r"\n{3,}").replace_all(&outside, "\n\n").into_owned();
    let prev = block.find_iter(text).map(|m| m.as_str()).collect::<Vec<_>>().join("\n");
    let p = regex::escape(table_prefix);
    let names_re = Regex::new(&format!(r#"(?m)^\[{p}\.(?:"([^\]"]+)"|([^\]"]+))\]"#)).unwrap();
    let prev_names: Vec<String> =
        names_re.captures_iter(&prev).map(|c| c.get(1).or(c.get(2)).unwrap().as_str().to_string()).collect();
    let mut added = vec![];
    let mut skipped = vec![];
    let mut lines: Vec<String> = vec![];
    for s in servers {
        let n = js_string(&s["name"]);
        let e = regex::escape(&n);
        let header = Regex::new(&format!(r#"(?m)^\[{p}\.(?:"{e}"|{e})\]"#)).unwrap();
        if header.is_match(&outside) {
            skipped.push(json!({"name": n, "reason": "already defined by the user — left unchanged"}));
            continue;
        }
        lines.push(format!("[{table_prefix}.{}]", toml_key(&n)));
        lines.extend(to_lines(s));
        lines.push(String::new());
        added.push(n);
    }
    let removed = prev_names.into_iter().filter(|n| !added.contains(n)).collect();
    let mut body = outside.trim_end().to_string();
    if !lines.is_empty() {
        if !body.is_empty() {
            body.push_str("\n\n");
        }
        body.push_str(BLOCK_START);
        body.push('\n');
        body.push_str(lines.join("\n").trim_end_matches('\n'));
        body.push('\n');
        body.push_str(BLOCK_END);
    }
    MergeResult { content: body + "\n", added, removed, skipped }
}

/// Compiles a JavaScript-style pattern: `\w` and `\d` are ASCII-only in JS (nested classes are fine in Rust).
pub(crate) fn js_regex(pat: &str) -> Regex {
    Regex::new(&pat.replace(r"\w", "[A-Za-z0-9_]").replace(r"\d", "[0-9]")).unwrap()
}

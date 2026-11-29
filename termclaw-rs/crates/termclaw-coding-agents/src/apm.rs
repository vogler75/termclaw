//! Port of coding-agents/apm.js. APM (Agent Package Manager, github.com/microsoft/apm) installs packages of
//! agent primitives (skills, prompts, instructions, agents, MCP servers) from Git repositories into each
//! agent's own folders, with a lockfile (apm.lock.yaml). The app keeps a library of package references,
//! lets a project select some of them, and runs apm on the project's machine to install, remove and update them.
use crate::base::{js_regex, Install};
use regex::Regex;
use serde_json::{json, Value};
use std::sync::OnceLock;

/// The APM tool itself.
pub struct ApmTool {
    pub id: &'static str,
    pub name: &'static str,
    pub bin: &'static str,
    pub homepage: &'static str,
    pub install: Install,
}

pub const APM: ApmTool = ApmTool {
    id: "apm",
    name: "APM (Agent Package Manager)",
    bin: "apm",
    homepage: "https://github.com/microsoft/apm",
    install: Install {
        posix: Some("curl -sSL https://aka.ms/apm-unix | sh"),
        powershell: Some("irm https://aka.ms/apm-windows | iex"),
        npm: None,
    },
};

/// Our agent ids -> APM target names (agents APM has no target for are left out).
pub const TARGETS: &[(&str, &str)] =
    &[("claude", "claude"), ("copilot", "copilot"), ("codex", "codex"), ("opencode", "opencode"), ("cursor", "cursor"), ("agy", "antigravity")];

fn ref_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| {
        js_regex(r"^(?:[A-Za-z0-9][\w.-]*/[\w.-]+(?:/[\w./-]+)?(?:#[\w./-]+)?|[\w.-]+@[\w.-]+|(?:https://|git@)[\w.@:/~-]+(?:#[\w./-]+)?)$")
    })
}

/// Accepted references: owner/repo[/path][#ref], plugin@marketplace, or an https/ssh Git URL.
/// Only shell-safe characters, because references end up on a command line.
pub fn valid_ref(r: &str) -> bool {
    ref_re().is_match(r.trim())
}

/// `validRef` on any JSON value (non-strings are invalid).
pub fn valid_ref_value(v: &Value) -> bool {
    v.as_str().is_some_and(valid_ref)
}

/// An APM reference as a Git source the app can download itself.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RefSource {
    pub url: String,
    pub path: String,
    pub r#ref: String,
    pub name: String,
}

impl RefSource {
    pub fn to_json(&self) -> Value {
        json!({"url": self.url, "path": self.path, "ref": self.r#ref, "name": self.name})
    }
}

fn split_pin(r: &str) -> (&str, &str) {
    match r.split_once('#') {
        Some((b, p)) => (b, p.split('#').next().unwrap_or("")),
        None => (r, ""),
    }
}

/// GitHub shorthand owner/repo[/path][#ref] and Git URLs work; marketplace plugins need APM.
pub fn ref_to_source(input: &str) -> Result<RefSource, String> {
    let r = input.trim();
    if !valid_ref(r) {
        return Err("Invalid package reference".into());
    }
    let (base, pin) = split_pin(r);
    if base.starts_with("https://") || base.starts_with("git@") {
        let name = base.strip_suffix(".git").unwrap_or(base).split(['/', ':']).rfind(|x| !x.is_empty()).unwrap_or("").to_string();
        return Ok(RefSource { url: base.into(), path: String::new(), r#ref: pin.into(), name });
    }
    if base.contains('@') {
        return Err("Marketplace plugins can only be installed with APM on the target".into());
    }
    let parts: Vec<&str> = base.split('/').collect();
    let (owner, repo, sub) = (parts[0], parts.get(1).copied().unwrap_or(""), &parts[2.min(parts.len())..]);
    Ok(RefSource {
        url: format!("https://github.com/{owner}/{repo}.git"),
        path: sub.join("/"),
        r#ref: pin.into(),
        name: sub.last().copied().unwrap_or(repo).to_string(),
    })
}

/// What kind of reference was entered (for the live hint in the dialog): `{valid, message}`.
pub fn describe_ref(input: &str) -> Value {
    let r = input.trim();
    if r.is_empty() {
        return json!({"valid": false, "message": ""});
    }
    if !valid_ref(r) {
        let shellish = r.chars().any(|c| c.is_whitespace() || ";&|$`'\"<>()".contains(c));
        let message = if shellish {
            "Spaces and shell characters ( ; & | $ quotes ) are not allowed"
        } else {
            "Not a package reference: use owner/repo, a Git URL or plugin@marketplace"
        };
        return json!({"valid": false, "message": message});
    }
    let (base, pin) = split_pin(r);
    let at = if pin.is_empty() { " · latest commit (pinned in apm.lock.yaml)".to_string() } else { format!(" · pinned to {pin}") };
    if let Some(rest) = base.strip_prefix("https://") {
        let host = rest.split('/').next().unwrap_or("");
        return json!({"valid": true, "message": format!("Git repository over HTTPS ({host}){at}")});
    }
    if let Some(rest) = base.strip_prefix("git@") {
        let host = rest.split(':').next().unwrap_or("");
        return json!({"valid": true, "message": format!("Git repository over SSH ({host}){at}")});
    }
    if let Some((plugin, market)) = base.split_once('@') {
        let market = market.split('@').next().unwrap_or("");
        return json!({"valid": true, "message": format!("Plugin \"{plugin}\" from marketplace \"{market}\"")});
    }
    let parts: Vec<&str> = base.split('/').collect();
    let sub = if parts.len() > 2 { format!(", sub-folder {}", parts[2..].join("/")) } else { String::new() };
    json!({"valid": true, "message": format!("GitHub {}/{}{sub}{at}", parts[0], parts.get(1).unwrap_or(&""))})
}

/// APM target names for our agent ids (unique, in order).
pub fn apm_targets<S: AsRef<str>>(agent_ids: &[S]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for id in agent_ids {
        if let Some((_, t)) = TARGETS.iter().find(|(a, _)| *a == id.as_ref()) {
            if !out.iter().any(|x| x == t) {
                out.push(t.to_string());
            }
        }
    }
    out
}

/// What to change compared to the last deploy.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ApmPlan {
    pub add: Vec<String>,
    pub remove: Vec<String>,
    pub keep: Vec<String>,
}

fn unique(v: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for x in v {
        if !out.contains(x) {
            out.push(x.clone());
        }
    }
    out
}

pub fn plan_apm(selected: &[String], managed: &[String]) -> ApmPlan {
    let sel = unique(selected);
    let prev = unique(managed);
    ApmPlan {
        add: sel.iter().filter(|r| !prev.contains(r)).cloned().collect(),
        remove: prev.iter().filter(|r| !sel.contains(r)).cloned().collect(),
        keep: sel.iter().filter(|r| prev.contains(r)).cloned().collect(),
    }
}

fn flags(targets: &[String], global: bool) -> (&'static str, String) {
    let g = if global { " -g" } else { "" };
    let t = if targets.is_empty() { String::new() } else { format!(" --target {}", targets.join(",")) };
    (g, t)
}

/// Commands for a deploy: remove deselected, add new, otherwise sync with the lockfile.
pub fn apm_deploy_commands(add: &[String], remove: &[String], targets: &[String], global: bool) -> Vec<String> {
    let (g, t) = flags(targets, global);
    let mut cmds = vec![];
    if !remove.is_empty() {
        cmds.push(format!("apm uninstall{g} {}", remove.join(" ")));
    }
    if !add.is_empty() {
        cmds.push(format!("apm install{g}{t} {}", add.join(" ")));
    } else {
        cmds.push(format!("apm install{g}{t}"));
    }
    cmds
}

pub fn apm_action_command(action: &str, targets: &[String], global: bool) -> Result<String, String> {
    let (g, t) = flags(targets, global);
    match action {
        "outdated" => Ok(format!("apm outdated{g}")),
        "update" => Ok(format!("apm update --yes{g}{t}")),
        "list" => Ok(format!("apm deps list{g}")),
        "self-update" => Ok("apm self-update".into()),
        _ => Err(format!("unknown APM action {action}")),
    }
}

/// APM prints colors and box characters; keep the useful lines for reports.
pub fn clean_output(text: &str) -> String {
    static ANSI: OnceLock<Regex> = OnceLock::new();
    let t = ANSI.get_or_init(|| Regex::new(r"\x1b\[[0-9;]*m").unwrap()).replace_all(text, "");
    let lines: Vec<&str> = t.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).filter(|l| !l.trim().is_empty()).collect();
    lines[lines.len().saturating_sub(60)..].join("\n")
}

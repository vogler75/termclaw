//! Port of coding-agents/deploy.js. Deploys the project's selected MCP servers and skills to all coding
//! agents found on the project's machine. Two round trips: (1) detect agents + read config files and our
//! manifest, (2) write merged files.
use crate::apm;
use crate::base::CodingAgent;
use crate::registry;
use crate::skills::{SkillFile, SkillsRepo};
use crate::target::{parse_sections, Detect, Kind, Loc, Target};
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};
use termclaw_core::core::Core;
use termclaw_core::util::{get, s, truthy};

pub const NOT_INSTALLED_APM: &str = "APM is not installed on this machine. Install it with Agents ▾ → Install APM.";

/// Manifest of what this app deployed, stored next to the configs it manages.
pub fn manifest_loc(scope: &str) -> Loc {
    if scope == "user" {
        Loc::home(".config/termclaw/deployed.json")
    } else {
        Loc::project(".termclaw/deployed.json")
    }
}

/// trim, runs of other characters -> '-', no leading/trailing dashes, lower case.
pub fn sanitize_name(n: &str) -> String {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| Regex::new(r"[^A-Za-z0-9_-]+").unwrap());
    re.replace_all(n.trim(), "-").trim_matches('-').to_lowercase()
}

fn str_list(v: &Value) -> Vec<String> {
    v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default()
}

fn head(text: &str, n: usize) -> String {
    text.chars().take(n).collect()
}
fn tail(text: &str, n: usize) -> String {
    let c: Vec<char> = text.chars().collect();
    c[c.len().saturating_sub(n)..].iter().collect()
}
fn err_or_out<'a>(err: &'a str, out: &'a str) -> &'a str {
    if err.is_empty() {
        out
    } else {
        err
    }
}

fn now_iso() -> String {
    chrono::Utc::now().format("%Y-%m-%dT%H:%M:%S%.3fZ").to_string()
}

/// `{scope: 'project', ...project.agentSetup}` with the scope normalised to "user" | "project".
fn scope_of(project: &Value) -> &'static str {
    if s(get(project, "agentSetup"), "scope") == "user" {
        "user"
    } else {
        "project"
    }
}

/// Agent setup of the app: detect, install, deploy, APM actions. Holds the core for store, secrets and audit.
pub struct AgentSetup {
    pub core: Arc<Core>,
    pub skills: SkillsRepo,
}

enum Write {
    Remove(Loc),
    Text(Loc, String),
    B64(Loc, String),
}

struct Cmd {
    key: String,
    agent: String,
    cmd: String,
    cwd: Option<Loc>,
}

impl AgentSetup {
    pub fn new(core: Arc<Core>, skills: SkillsRepo) -> AgentSetup {
        AgentSetup { core, skills }
    }

    pub fn agents(&self) -> Value {
        Value::Array(
            registry::agents()
                .iter()
                .map(|a| {
                    json!({
                        "id": a.id, "name": a.name, "bin": a.bin, "homepage": a.homepage, "notes": a.notes,
                        "install": a.install.to_json(), "mcpScopes": a.mcp_scopes, "skillScopes": a.skill_scopes,
                    })
                })
                .collect(),
        )
    }

    /// Tools besides the coding agents that can be installed from the Agents menu.
    pub fn tools(&self) -> Value {
        json!([{ "id": apm::APM.id, "name": apm::APM.name, "homepage": apm::APM.homepage, "install": apm::APM.install.to_json() }])
    }

    /// APM package references selected for a project (only valid, shell-safe references).
    pub fn resolve_apm(&self, ids: &Value) -> Vec<String> {
        let st = self.core.store();
        let lib = get(&st.data, "apmLibrary").as_array().cloned().unwrap_or_default();
        str_list(ids)
            .iter()
            .filter_map(|id| lib.iter().find(|x| s(x, "id") == id))
            .filter(|e| apm::valid_ref_value(get(e, "ref")))
            .map(|e| s(e, "ref").trim().to_string())
            .collect()
    }

    /// MCP library entries with decrypted env/headers, ready for adapters.
    pub fn resolve_servers(&self, ids: &Value) -> Vec<Value> {
        let lib = {
            let st = self.core.store();
            get(&st.data, "mcpLibrary").as_array().cloned().unwrap_or_default()
        };
        str_list(ids)
            .iter()
            .filter_map(|id| lib.iter().find(|x| s(x, "id") == id))
            .map(|e| {
                let sec = self.core.secrets.decrypt(s(e, "secrets"));
                let or = |v: &Value, d: Value| if truthy(v) { v.clone() } else { d };
                json!({
                    "name": sanitize_name(s(e, "name")),
                    "type": if s(e, "type") == "http" { "http" } else { "stdio" },
                    "command": s(e, "command"),
                    "args": or(get(e, "args"), json!([])),
                    "env": or(get(&sec, "env"), json!({})),
                    "url": s(e, "url"),
                    "headers": or(get(&sec, "headers"), json!({})),
                })
            })
            .collect()
    }

    pub fn target(&self, project: &Value) -> Target {
        let host_id = s(project, "hostId");
        let host = if host_id.is_empty() { None } else { self.core.store().get_host(host_id).cloned() };
        Target::new(project, host.as_ref())
    }

    fn selected_agents(setup: &Value) -> Vec<&'static CodingAgent> {
        let ids = get(setup, "agents").as_array().filter(|a| !a.is_empty()).map(|_| str_list(get(setup, "agents")));
        registry::agents().iter().filter(|a| ids.as_ref().is_none_or(|ids| ids.iter().any(|i| i == a.id))).collect()
    }

    /// `[{id, name, tool, installed, working?, version?, problem?}]` for all agents and APM.
    pub async fn detect(&self, project: &Value) -> Result<Vec<Value>, String> {
        let t = self.target(project);
        let mut parts = vec![t.preamble()];
        parts.extend(registry::agents().iter().map(|a| t.detect_snippet(a.id, a.bin, a.version_args)));
        parts.push(t.detect_snippet("apm", "apm", "--version"));
        let r = t.run(&parts.join("\n"), 60000).await;
        let parsed = parse_sections(&r.out);
        if parsed.detect.is_empty() {
            return Err(format!("Could not run on the target: {}", head(err_or_out(&r.err, &r.out).trim(), 400)));
        }
        let mut list: Vec<(&str, &str, bool)> = registry::agents().iter().map(|a| (a.id, a.name, false)).collect();
        list.push(("apm", apm::APM.name, true));
        Ok(list
            .into_iter()
            .map(|(id, name, tool)| {
                let det = parsed.detect.get(id).map(|d| d.to_json()).unwrap_or_else(|| json!({"installed": false}));
                termclaw_core::util::spread(&json!({"id": id, "name": name, "tool": tool}), &det)
            })
            .collect())
    }

    /// `{command, kind}` to install an agent (or "apm") on the project's machine.
    pub fn install_command(&self, project: &Value, agent_id: &str) -> Result<Value, String> {
        let t = self.target(project);
        if agent_id == "apm" {
            let c = match t.kind {
                Kind::Posix => apm::APM.install.posix,
                Kind::PowerShell => apm::APM.install.powershell,
            };
            return Ok(json!({"command": c, "kind": t.kind.as_str()}));
        }
        let a = registry::by_id(agent_id).ok_or_else(|| format!("unknown agent {agent_id}"))?;
        let cmd = a.install_command(t.kind).ok_or_else(|| {
            format!("{} has no install command for {}", a.name, if t.kind == Kind::PowerShell { "Windows PowerShell" } else { "Linux/macOS" })
        })?;
        Ok(json!({"command": cmd, "kind": t.kind.as_str()}))
    }

    /// Runs one APM action in the project folder (or home for user scope) and returns its output.
    pub async fn apm_action(&self, project: &Value, action: &str) -> Result<Value, String> {
        let scope = scope_of(project);
        let t = self.target(project);
        let det = self.detect(project).await?;
        let apm_det = det.iter().find(|x| s(x, "id") == "apm").cloned().unwrap_or(Value::Null);
        if !truthy(get(&apm_det, "installed")) {
            return Err(NOT_INSTALLED_APM.into());
        }
        let ids: Vec<&str> = det.iter().filter(|x| truthy(get(x, "installed")) && !truthy(get(x, "tool"))).map(|x| s(x, "id")).collect();
        let targets = apm::apm_targets(&ids);
        let cmd = apm::apm_action_command(action, &targets, scope == "user")?;
        let cwd = if scope == "user" { Loc::home("") } else { Loc::project("") };
        let script = [t.preamble(), t.command_snippet("a", &cmd, Some(&cwd))].join("\n");
        let r = t.run(&script, if action == "update" { 900000 } else { 180000 }).await;
        let res = parse_sections(&r.out).cmd.remove("a");
        let ok = res.as_ref().is_some_and(|x| x.ok);
        let mut entry = json!({"source": "app", "action": format!("apm.{action}"), "detail": format!("{}: {}", s(project, "name"), cmd)});
        if !ok {
            entry["error"] = json!("failed");
        }
        self.core.audit.add(entry);
        let output = match &res {
            Some(x) => apm::clean_output(&x.output),
            None => apm::clean_output(err_or_out(&r.err, &r.out)),
        };
        Ok(json!({"command": cmd, "ok": ok, "output": output, "version": get(&apm_det, "version")}))
    }

    /// Deploys MCP servers, skills and APM packages; returns the report.
    pub async fn deploy(&self, project: &Value) -> Result<Value, String> {
        let setup = termclaw_core::util::spread(&json!({"scope": "project", "agents": "auto", "mcp": [], "skills": []}), get(project, "agentSetup"));
        let scope = scope_of(project);
        let t = self.target(project);
        let agents = Self::selected_agents(&setup);
        let servers = self.resolve_servers(get(&setup, "mcp"));
        let skill_names: Vec<String> = str_list(get(&setup, "skills")).into_iter().filter(|n| !n.is_empty()).collect();
        let mut skill_files: HashMap<String, Vec<SkillFile>> = HashMap::new();
        for n in &skill_names {
            skill_files.insert(n.clone(), self.skills.load(n)?);
        }
        let mut report = json!({"project": s(project, "name"), "scope": scope, "target": t.kind.as_str(), "dir": t.dir, "agents": [], "errors": []});

        // ---- 1. read ----
        let manifest_l = manifest_loc(scope);
        let mut file_keys: Vec<(String, Loc)> = vec![("manifest".into(), manifest_l.clone())];
        for a in &agents {
            if let Some(f) = a.supports_mcp(scope).then(|| a.mcp_file(scope)).flatten() {
                let k = f.loc.key();
                if !file_keys.iter().any(|(x, _)| *x == k) {
                    file_keys.push((k, f.loc));
                }
            }
        }
        let key_id = |k: &str| format!("f{}", file_keys.iter().position(|(x, _)| x == k).unwrap_or(0));
        let mut parts = vec![t.preamble()];
        parts.extend(agents.iter().map(|a| t.detect_snippet(a.id, a.bin, a.version_args)));
        parts.push(t.detect_snippet("apm", "apm", "--version"));
        parts.extend(file_keys.iter().map(|(k, loc)| t.read_snippet(&key_id(k), loc)));
        let r1 = t.run(&parts.join("\n"), 90000).await;
        let read = parse_sections(&r1.out);
        if read.detect.is_empty() {
            return Err(format!("Could not run on the target: {}", head(err_or_out(&r1.err, &r1.out).trim(), 400)));
        }

        let manifest: Value = read
            .file
            .get(&key_id("manifest"))
            .cloned()
            .flatten()
            .and_then(|txt| serde_json::from_str::<Value>(if txt.is_empty() { "{}" } else { &txt }).ok())
            .filter(|v| v.is_object())
            .unwrap_or_else(|| json!({}));
        let mut files: HashMap<String, Option<String>> = HashMap::new();
        for (k, _) in file_keys.iter().skip(1) {
            files.insert(k.clone(), read.file.get(&key_id(k)).cloned().flatten());
        }
        let mut changed: Vec<String> = vec![];
        let mut writes: Vec<Write> = vec![];
        let mut commands: Vec<Cmd> = vec![];
        let mut next_manifest = Map::new();
        let mut entries: Vec<Value> = vec![];

        // ---- 2. plan per agent ----
        let mut skill_dirs_done: HashMap<String, &str> = HashMap::new();
        for a in &agents {
            let det = read.detect.get(a.id).cloned().unwrap_or_else(Detect::missing);
            let prev = manifest.get(a.id).cloned().unwrap_or_else(|| json!({"mcp": [], "skills": []}));
            let mut entry = json!({
                "id": a.id, "name": a.name, "installed": det.installed, "working": det.working,
                "version": det.version, "mcp": null, "skills": null, "warnings": [],
            });
            let mut warnings: Vec<String> = vec![];
            if det.installed && !det.working {
                warnings.push(format!("Found but not working: {}", det.problem));
            }
            if !det.installed {
                // Keep the previous manifest entry so a later deploy can still clean up.
                if manifest.get(a.id).is_some() {
                    next_manifest.insert(a.id.into(), prev);
                }
                entries.push(entry);
                continue;
            }
            let mut record = json!({"mcp": [], "skills": []});

            // MCP
            let prev_mcp = str_list(get(&prev, "mcp"));
            match a.supports_mcp(scope).then(|| a.mcp_file(scope)).flatten() {
                Some(f) => {
                    let k = f.loc.key();
                    let cur = files.get(&k).cloned().flatten();
                    match a.apply_mcp(cur.as_deref(), &servers, &prev_mcp, t.kind, &det) {
                        Ok(res) => {
                            if Some(&res.content) != cur.as_ref() {
                                files.insert(k.clone(), Some(res.content.clone()));
                                if !changed.contains(&k) {
                                    changed.push(k);
                                }
                            }
                            entry["mcp"] = json!({"file": t.display_path(&f.loc), "added": res.added, "removed": res.removed, "skipped": res.skipped});
                            record["mcp"] = json!(res.added);
                        }
                        Err(e) => {
                            entry["mcp"] = json!({"file": t.display_path(&f.loc), "error": e});
                            record["mcp"] = json!(prev_mcp);
                        }
                    }
                }
                None if !servers.is_empty() => warnings.push(format!("MCP is not supported for {} in {} scope", a.name, scope)),
                None => {}
            }

            // Skills
            match a.supports_skills(scope).then(|| a.skills_dir(scope)).flatten() {
                Some(dir) => {
                    let dk = dir.key();
                    let shared = skill_dirs_done.get(&dk).copied();
                    let removed: Vec<String> = str_list(get(&prev, "skills")).into_iter().filter(|n| !skill_names.contains(n)).collect();
                    if shared.is_none() {
                        skill_dirs_done.insert(dk, a.name);
                        for n in &removed {
                            writes.push(Write::Remove(dir.join(n)));
                        }
                        for n in &skill_names {
                            writes.push(Write::Remove(dir.join(n)));
                            for f in &skill_files[n] {
                                writes.push(Write::B64(dir.join(&format!("{n}/{}", f.rel)), f.content.clone()));
                            }
                        }
                    }
                    entry["skills"] = json!({"dir": t.display_path(&dir), "written": skill_names, "removed": removed, "sharedWith": shared});
                    record["skills"] = json!(skill_names);
                }
                None if !skill_names.is_empty() => warnings.push(format!("Skills are not supported for {} in {} scope", a.name, scope)),
                None => {}
            }
            entry["warnings"] = json!(warnings);
            entries.push(entry);
            next_manifest.insert(a.id.into(), record);
        }

        // ---- APM packages ----
        // All selected packages are installed on every deploy (idempotent, repairs a failed run);
        // deselected ones are uninstalled, which also removes their deployed files.
        let apm_refs = self.resolve_apm(get(&setup, "apm"));
        let prev_apm = str_list(get(&manifest, "_apm"));
        let mut apm_report: Option<Value> = None;
        if !apm_refs.is_empty() || !prev_apm.is_empty() {
            let det = read.detect.get("apm").cloned().unwrap_or_else(Detect::missing);
            let installed = det.installed && det.working;
            let mut rep = json!({"installed": installed, "version": det.version, "packages": apm_refs, "added": [], "removed": [], "commands": [], "ok": true});
            if !installed {
                rep["ok"] = json!(false);
                rep["error"] = json!(if det.installed { format!("APM was found but does not work: {}", det.problem) } else { NOT_INSTALLED_APM.into() });
                next_manifest.insert("_apm".into(), json!(prev_apm));
            } else {
                let plan = apm::plan_apm(&apm_refs, &prev_apm);
                let ids: Vec<&str> = entries.iter().filter(|e| truthy(get(e, "installed"))).map(|e| s(e, "id")).collect();
                let targets = apm::apm_targets(&ids);
                rep["added"] = json!(plan.add);
                rep["removed"] = json!(plan.remove);
                rep["targets"] = json!(targets);
                let cwd = if scope == "user" { Loc::home("") } else { Loc::project("") };
                for (i, cmd) in apm::apm_deploy_commands(&apm_refs, &plan.remove, &targets, scope == "user").into_iter().enumerate() {
                    commands.push(Cmd { key: format!("apm-{i}"), agent: "apm".into(), cmd, cwd: Some(cwd.clone()) });
                }
                next_manifest.insert("_apm".into(), json!(apm_refs));
            }
            apm_report = Some(rep);
        }

        // ---- 3. write ----
        for k in &changed {
            let loc = file_keys.iter().find(|(x, _)| x == k).map(|(_, l)| l.clone()).unwrap();
            writes.push(Write::Text(loc, files.get(k).cloned().flatten().unwrap_or_default()));
        }
        let mut m = next_manifest.clone();
        m.insert("_updated".into(), json!(now_iso()));
        writes.push(Write::Text(manifest_l, termclaw_core::util::pretty(&Value::Object(m)) + "\n"));
        let mut parts = vec![t.preamble(), t.strict(true)];
        for w in &writes {
            parts.push(match w {
                Write::Remove(l) => t.remove_dir_snippet(l),
                Write::Text(l, c) => t.write_snippet(l, c),
                Write::B64(l, b) => t.write_snippet_b64(l, b),
            });
        }
        parts.push(t.strict(false));
        parts.extend(commands.iter().map(|c| t.command_snippet(&c.key, &c.cmd, c.cwd.as_ref())));
        parts.push(t.echo("@@TERMCLAW_DONE"));
        // APM downloads packages from Git; give it time.
        let timeout = if commands.iter().any(|c| c.agent == "apm") { 900000 } else { 120000 };
        let r2 = t.run(&parts.join("\n"), timeout).await;
        let done = r2.out.contains("@@TERMCLAW_DONE");
        let mut errors: Vec<String> = vec![];
        if !done || (r2.code != 0 && t.kind == Kind::Posix) {
            errors.push(format!("Writing failed: {}", tail(err_or_out(&r2.err, &r2.out).trim(), 600)));
        }
        let cmd_res = parse_sections(&r2.out).cmd;
        for c in &commands {
            let res = cmd_res.get(&c.key);
            let ok = res.is_some_and(|r| r.ok);
            if c.agent == "apm" {
                if let Some(rep) = apm_report.as_mut() {
                    let output = apm::clean_output(res.map_or("no output", |r| r.output.as_str()));
                    rep["commands"].as_array_mut().unwrap().push(json!({"cmd": c.cmd, "ok": ok, "output": output}));
                    if !ok {
                        rep["ok"] = json!(false);
                    }
                }
                continue;
            }
            if !ok {
                if let Some(e) = entries.iter_mut().find(|e| s(e, "id") == c.agent) {
                    let out = res.map_or_else(|| "no output".to_string(), |r| tail(&r.output, 400));
                    e["warnings"].as_array_mut().unwrap().push(json!(format!("Command failed: {}\n{}", c.cmd, out)));
                }
            }
        }
        let ok = errors.is_empty()
            && entries.iter().all(|e| get(get(e, "mcp"), "error").is_null())
            && apm_report.as_ref().is_none_or(|r| truthy(get(r, "ok")));
        let installed_names: Vec<&str> = entries.iter().filter(|e| truthy(get(e, "installed"))).map(|e| s(e, "name")).collect();
        report["agents"] = json!(entries);
        report["errors"] = json!(errors);
        if let Some(rep) = apm_report {
            report["apm"] = rep;
        }
        report["ok"] = json!(ok);
        report["time"] = json!(termclaw_core::util::now_ms());
        let names = if installed_names.is_empty() { "no agents found".to_string() } else { installed_names.join(", ") };
        let mut audit = json!({"source": "app", "action": "agents.deploy", "detail": format!("{}: {}", s(project, "name"), names)});
        if !ok {
            audit["error"] = json!("see report");
        }
        self.core.audit.add(audit);
        Ok(report)
    }
}

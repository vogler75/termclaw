//! Coding agents (port of src/main/coding-agents/*): detect, install and configure coding agents (MCP servers,
//! skills, APM packages) on a project's machine, plus the skills repository and its Git sources.
//! The API glue (agentSetup(), skillsRepo() and the agents/skills/apm methods) comes from main.js.
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Arc;
use termclaw_core::api::{self, remove_from_agent_setup, Registry};
use termclaw_core::core::Core;
use termclaw_core::sessions;
use termclaw_core::util::{get, s, spread, truthy, uid};

pub mod apm;
pub mod base;
pub mod deploy;
pub mod registry;
pub mod skills;
pub mod target;

pub use deploy::AgentSetup;
pub use skills::SkillsRepo;
pub use target::{parse_sections, Base, Kind, Loc, Target};

/// The skills repository: `settings.skillsDir`, else `<data dir>/skills`, with the configured Git sources.
pub fn skills_repo(core: &Core) -> SkillsRepo {
    let st = core.store();
    let dir = s(st.settings(), "skillsDir");
    let dir = if dir.is_empty() { core.data_dir.join("skills") } else { PathBuf::from(dir) };
    SkillsRepo::new(dir, get(&st.data, "skillSources").as_array().cloned().unwrap_or_default())
}

pub fn agent_setup(core: &Arc<Core>) -> AgentSetup {
    AgentSetup::new(core.clone(), skills_repo(core))
}

fn project(core: &Core, id: &str) -> Result<Value, String> {
    core.store().get_project(id).cloned().ok_or_else(|| format!("Unknown project {id}"))
}

fn sources(core: &Core) -> Vec<Value> {
    get(&core.store().data, "skillSources").as_array().cloned().unwrap_or_default()
}

/// `apmLibrarySave(entry)` → id.
pub fn apm_library_save(core: &Core, entry: &Value) -> Result<String, String> {
    let r = if truthy(get(entry, "ref")) { termclaw_core::util::js_string(get(entry, "ref")).trim().to_string() } else { String::new() };
    if !apm::valid_ref(&r) {
        return Err("Invalid package reference. Use owner/repo[/path][#ref], plugin@marketplace or a Git URL.".into());
    }
    let id = if truthy(get(entry, "id")) { termclaw_core::util::js_string(get(entry, "id")) } else { uid() };
    let e = json!({"id": id, "ref": r, "description": s(entry, "description").trim()});
    let mut st = core.store();
    let list = st.data["apmLibrary"].as_array_mut().ok_or("no apmLibrary")?;
    match list.iter().position(|x| s(x, "id") == id) {
        Some(i) => list[i] = e,
        None => list.push(e),
    }
    st.save();
    Ok(id)
}

/// `skillSourceSave(entry)` → id. APM notation (owner/repo[/path][#ref]) is converted to a GitHub source.
pub fn skill_source_save(core: &Core, entry: &Value) -> Result<String, String> {
    let mut entry = entry.clone();
    let mut url = s(&entry, "url").trim().to_string();
    if skills::valid_source(&json!({"url": url})).is_some() && apm::valid_ref(&url) {
        let conv = apm::ref_to_source(&url)?;
        url = conv.url.clone();
        let pick = |k: &str, d: &str| if truthy(get(&entry, k)) { get(&entry, k).clone() } else { json!(d) };
        let patch = json!({"ref": pick("ref", &conv.r#ref), "path": pick("path", &conv.path), "name": pick("name", &conv.name)});
        entry = spread(&entry, &patch);
    }
    let mut name = s(&entry, "name").trim().to_string();
    if name.is_empty() {
        let u = url.strip_suffix(".git").unwrap_or(&url);
        name = u.split(['/', ':', '\\']).rfind(|x| !x.is_empty()).unwrap_or("source").to_string();
    }
    let id = if truthy(get(&entry, "id")) { s(&entry, "id").to_string() } else { uid() };
    let path = s(&entry, "path").trim().trim_start_matches(['\\', '/']).to_string();
    let src = json!({"id": id, "name": name, "url": url, "ref": s(&entry, "ref").trim(), "path": path});
    if let Some(err) = skills::valid_source(&src) {
        return Err(err.into());
    }
    let list = sources(core);
    if list.iter().any(|x| s(x, "id") != id && s(x, "name").to_lowercase() == name.to_lowercase()) {
        return Err("A source with this name already exists".into());
    }
    let prev = list.iter().find(|x| s(x, "id") == id).cloned();
    let same = |p: &Value| s(p, "url") == s(&src, "url") && s(p, "ref") == s(&src, "ref") && s(p, "name") == s(&src, "name");
    if let Some(p) = prev.as_ref().filter(|p| !same(p)) {
        skills_repo(core).remove_source(p); // download again
    }
    let mut st = core.store();
    let list = st.data["skillSources"].as_array_mut().ok_or("no skillSources")?;
    match (list.iter().position(|x| s(x, "id") == id), prev) {
        (Some(i), Some(p)) => {
            let last = if same(&p) { get(&p, "lastSync").clone() } else { Value::Null };
            let mut merged = spread(&p, &src);
            merged["lastSync"] = last;
            list[i] = merged;
        }
        _ => list.push(src),
    }
    st.save();
    Ok(id)
}

/// `skillSourceSync(id)`: downloads a Git source and records the result in the store.
pub async fn skill_source_sync(core: &Arc<Core>, id: &str) -> Result<Value, String> {
    let src = sources(core).into_iter().find(|x| s(x, "id") == id).ok_or("unknown source")?;
    let res = skills_repo(core).sync_source(&src).await;
    let mut st = core.store();
    let list = st.data["skillSources"].as_array_mut().ok_or("no skillSources")?;
    let item = list.iter_mut().find(|x| s(x, "id") == id);
    match res {
        Ok(r) => {
            let skills = get(&r, "skills").as_array().map_or(0, |a| a.len());
            let conflicts = get(&r, "conflicts").as_array().map_or(0, |a| a.len());
            if let Some(it) = item {
                *it = spread(
                    it,
                    &json!({"lastSync": termclaw_core::util::now_ms(), "commit": get(&r, "commit"), "error": null,
                            "skillCount": skills as i64 - conflicts as i64, "conflictCount": conflicts}),
                );
            }
            st.save();
            drop(st);
            core.audit.add(json!({"source": "app", "action": "skills.source-sync", "detail": format!("{}: {}", s(&src, "name"), s(&r, "commit"))}));
            Ok(r)
        }
        Err(e) => {
            if let Some(it) = item {
                *it = spread(it, &json!({"lastSync": termclaw_core::util::now_ms(), "error": e}));
            }
            st.save();
            Err(e)
        }
    }
}

/// `apmToSkillSource(apmId)`: downloads the skills of an APM package with the app's own Git (as a Git source).
pub async fn apm_to_skill_source(core: &Arc<Core>, apm_id: &str) -> Result<Value, String> {
    let e = get(&core.store().data, "apmLibrary").as_array().and_then(|l| l.iter().find(|x| s(x, "id") == apm_id).cloned());
    let e = e.ok_or("unknown APM package")?;
    let conv = apm::ref_to_source(s(&e, "ref"))?;
    let found = sources(core).into_iter().find(|x| {
        s(x, "fromApm") == apm_id || (s(x, "url") == conv.url && s(x, "path") == conv.path && s(x, "ref") == conv.r#ref)
    });
    let id = match found {
        Some(x) => s(&x, "id").to_string(),
        None => {
            let list = sources(core);
            let taken = |n: &str| list.iter().any(|x| s(x, "name").to_lowercase() == n.to_lowercase());
            let mut name = conv.name.clone();
            let mut i = 2;
            while taken(&name) {
                name = format!("{}-{i}", conv.name);
                i += 1;
            }
            skill_source_save(core, &spread(&conv.to_json(), &json!({"name": name})))?
        }
    };
    let name = {
        let mut st = core.store();
        let mut name = String::new();
        if let Some(x) = st.data["skillSources"].as_array_mut().and_then(|l| l.iter_mut().find(|x| s(x, "id") == id)) {
            x["fromApm"] = json!(apm_id);
            name = s(x, "name").to_string();
        }
        st.save();
        name
    };
    let r = skill_source_sync(core, &id).await?;
    Ok(spread(&r, &json!({"source": name})))
}

/// `agentsDeploy(projectId)`: deploys and stores `agentSetup.lastDeploy`.
pub async fn agents_deploy(core: &Arc<Core>, project_id: &str) -> Result<Value, String> {
    let p = project(core, project_id)?;
    let report = agent_setup(core).deploy(&p).await?;
    let mut st = core.store();
    if let Some(p) = st.get_project_mut(project_id) {
        let last = json!({"lastDeploy": {"time": get(&report, "time"), "ok": get(&report, "ok")}});
        p["agentSetup"] = spread(get(p, "agentSetup"), &last);
    }
    st.save();
    Ok(report)
}

/// `agentsInstall(projectId, agentId, sessionId)`: types the install command into a visible terminal,
/// because installers may ask questions.
pub async fn agents_install(core: &Arc<Core>, project_id: &str, agent_id: &str, session_id: &str) -> Result<Value, String> {
    let p = project(core, project_id)?;
    let cmd = agent_setup(core).install_command(&p, agent_id)?;
    let command = s(&cmd, "command").to_string();
    let mgr = sessions::manager(core);
    let existing = if session_id.is_empty() { None } else { mgr.get(session_id) }.filter(|x| x.base().kind == "terminal" && x.is_running());
    let sess = match existing {
        Some(x) => x,
        None => {
            let (c, pid) = (core.clone(), project_id.to_string());
            tokio::task::spawn_blocking(move || sessions::manager(&c).open(&c, &pid, &json!({"name": "install", "command": ""})))
                .await
                .map_err(|e| e.to_string())??
        }
    };
    if !sess.is_running() {
        return Err("Could not start a terminal for the installation".into());
    }
    let delay = if sess.base().created_at > termclaw_core::util::now_ms() - 1500 { 1500 } else { 0 };
    let (s2, c2) = (sess.clone(), command.clone());
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(delay)).await;
        let _ = s2.send(c2, true).await;
    });
    core.audit.add(json!({"source": "app", "action": "agents.install", "detail": format!("{}: {}", s(&p, "name"), agent_id)}));
    Ok(json!({"sessionId": sess.base().id, "command": command}))
}

pub fn register(_core: &Arc<Core>, r: &mut Registry) {
    // APM package library (libraryGet/librarySave/libraryDelete for MCP are in core)
    r.sync("apmLibrarySave", |c, a| apm_library_save(c, &a.obj(0)).map(Value::from));
    r.sync("apmLibraryDelete", |c, a| {
        let id = a.str(0);
        let mut st = c.store();
        let list: Vec<Value> = get(&st.data, "apmLibrary").as_array().cloned().unwrap_or_default().into_iter().filter(|x| s(x, "id") != id).collect();
        st.data["apmLibrary"] = Value::Array(list);
        remove_from_agent_setup(&mut st.data, "apm", &id);
        st.save();
        api::ok()
    });
    r.sync("apmDescribeRef", |_, a| Ok(apm::describe_ref(&a.str(0))));
    r.r#async("apmAction", |c, a| async move {
        let p = project(&c, &a.str(0))?;
        agent_setup(&c).apm_action(&p, &a.str(1)).await
    });
    r.sync("agentsTools", |c, _| Ok(agent_setup(c).tools()));

    // Git sources for skills
    r.blocking("skillSourceSave", |c, a| skill_source_save(c, &a.obj(0)).map(Value::from));
    r.r#async("apmToSkillSource", |c, a| async move { apm_to_skill_source(&c, &a.str(0)).await });
    r.blocking("skillSourceDelete", |c, a| {
        let id = a.str(0);
        if let Some(src) = sources(c).into_iter().find(|x| s(x, "id") == id) {
            skills_repo(c).remove_source(&src);
        }
        let mut st = c.store();
        let list: Vec<Value> = get(&st.data, "skillSources").as_array().cloned().unwrap_or_default().into_iter().filter(|x| s(x, "id") != id).collect();
        st.data["skillSources"] = Value::Array(list);
        st.save();
        api::ok()
    });
    r.r#async("skillSourceSync", |c, a| async move { skill_source_sync(&c, &a.str(0)).await });
    // Updates the Git sources of the project's selected skills (all sources if unsure), then deploys.
    r.r#async("agentsUpdateSkillsAndDeploy", |c, a| async move {
        let pid = a.str(0);
        let p = project(&c, &pid)?;
        let selected: Vec<String> = get(get(&p, "agentSetup"), "skills").as_array().map(|l| l.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default();
        let used: Vec<String> = skills_repo(&c).list().into_iter().filter(|x| selected.contains(&x.name)).filter_map(|x| x.source).collect();
        let todo: Vec<Value> = sources(&c).into_iter().filter(|x| used.iter().any(|u| u == s(x, "name")) || !truthy(get(x, "lastSync"))).collect();
        let mut synced = vec![];
        for src in todo {
            match skill_source_sync(&c, s(&src, "id")).await {
                Ok(r) => synced.push(json!({"name": s(&src, "name"), "commit": get(&r, "commit"), "ok": true})),
                Err(e) => synced.push(json!({"name": s(&src, "name"), "ok": false, "error": e})),
            }
        }
        let mut report = agents_deploy(&c, &pid).await?;
        report["sources"] = Value::Array(synced);
        Ok(report)
    });

    // Skills repository
    r.blocking("skillsList", |c, _| {
        let repo = skills_repo(c);
        let list: Vec<Value> = repo.list().iter().map(|x| x.to_json()).collect();
        Ok(json!({"dir": repo.dir.to_string_lossy(), "skills": list}))
    });
    r.blocking("skillsCreate", |c, a| {
        let f = skills_repo(c).create(&a.str(0), &a.str(1))?;
        let f = f.to_string_lossy().to_string();
        c.platform.open_path(&f);
        Ok(json!(f))
    });
    r.blocking("skillsImport", |c, _| {
        let Some(dir) = c.platform.open_dir_dialog("Import skills (a skill folder or a folder of skills)", "")? else { return api::ok() };
        Ok(json!(skills_repo(c).import_from(&dir)?))
    });
    r.blocking("skillsOpenDir", |c, _| {
        let repo = skills_repo(c);
        repo.ensure();
        Ok(json!(c.platform.open_path(&repo.dir.to_string_lossy())))
    });
    r.blocking("skillsChooseDir", |c, _| {
        let Some(dir) = c.platform.open_dir_dialog("Skills repository folder", "")? else { return api::ok() };
        let d = dir.to_string_lossy().to_string();
        c.store().update_settings(&json!({"skillsDir": d}));
        Ok(json!(d))
    });

    // Coding agents: install, detect, deploy MCP servers + skills
    r.sync("agentsList", |c, _| Ok(agent_setup(c).agents()));
    r.r#async("agentsDetect", |c, a| async move {
        let p = project(&c, &a.str(0))?;
        Ok(Value::Array(agent_setup(&c).detect(&p).await?))
    });
    r.r#async("agentsInstall", |c, a| async move { agents_install(&c, &a.str(0), &a.str(1), &a.str(2)).await });
    r.r#async("agentsDeploy", |c, a| async move { agents_deploy(&c, &a.str(0)).await });
}

#[cfg(test)]
mod tests;

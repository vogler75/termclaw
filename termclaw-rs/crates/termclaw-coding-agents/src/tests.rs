//! Ports of test/agents-core.test.js, agents-adapters.test.js, apm.test.js and skill-sources.test.js,
//! plus API tests through `dispatch`.
use crate::apm::*;
use crate::base::*;
use crate::registry::{agents, by_id};
use crate::skills::{find_skill_dirs, source_slug, valid_source, SkillsRepo};
use crate::target::*;
use base64::Engine;
use serde_json::{json, Value};
use std::fs;
use std::sync::Arc;
use termclaw_core::api::dispatch;
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::platform::HeadlessPlatform;

fn to_entry(s: &Value) -> Value {
    json!({"command": s["command"], "args": s["args"]})
}
fn keys(v: &Value) -> Vec<String> {
    let mut k: Vec<String> = v.as_object().unwrap().keys().cloned().collect();
    k.sort();
    k
}
fn names(v: &[Value]) -> Vec<String> {
    v.iter().map(|x| x["name"].as_str().unwrap().to_string()).collect()
}

// ---------- agents-core ----------

#[test]
fn parse_jsonc_accepts_comments_and_trailing_commas() {
    assert_eq!(parse_jsonc(Some("{\n // c\n \"a\": \"x//y\", /* b */ \"b\": [1,],\n}")).unwrap(), json!({"a": "x//y", "b": [1]}));
    assert_eq!(parse_jsonc(Some("")).unwrap(), json!({}));
    assert_eq!(parse_jsonc(None).unwrap(), json!({}));
}

#[test]
fn json_merge_keeps_user_entries_replaces_managed_removes_deselected() {
    let content = json!({"theme": "dark", "mcpServers": {"mine": {"command": "x"}, "old": {"command": "o"}, "keep": {"command": "k"}}}).to_string();
    let servers = [json!({"name": "gh", "command": "npx", "args": ["-y", "gh"]}), json!({"name": "mine", "command": "y", "args": []})];
    let r = merge_json_servers(Some(&content), &servers, &["old".into(), "keep-gone".into()], &["mcpServers"], to_entry).unwrap();
    let d: Value = serde_json::from_str(&r.content).unwrap();
    assert_eq!(d["theme"], "dark");
    assert_eq!(keys(&d["mcpServers"]), ["gh", "keep", "mine"]);
    assert_eq!(d["mcpServers"]["mine"], json!({"command": "x"}), "user-defined server untouched");
    assert_eq!(r.added, ["gh"]);
    assert_eq!(r.removed, ["old"]);
    assert_eq!(r.skipped[0]["name"], "mine");
}

#[test]
fn json_merge_creates_nested_keys_in_an_empty_file() {
    let r = merge_json_servers(None, &[json!({"name": "a", "command": "c", "args": []})], &[], &["mcp", "servers"], to_entry).unwrap();
    assert_eq!(serde_json::from_str::<Value>(&r.content).unwrap(), json!({"mcp": {"servers": {"a": {"command": "c", "args": []}}}}));
}

#[test]
fn toml_managed_block_is_replaced_idempotently_and_user_tables_are_kept() {
    let to_lines = |s: &Value| vec![format!("command = {}", toml_str(&s["command"])), format!("args = {}", toml_arr(&s["args"]))];
    let user = "model = \"o3\"\n\n[mcp_servers.mine]\ncommand = \"x\"\n";
    let gh = json!({"name": "gh", "command": "npx", "args": ["-y", "a b"]});
    let r1 = merge_toml_block(user, &[gh.clone(), json!({"name": "mine", "command": "y", "args": []})], "mcp_servers", to_lines);
    assert!(r1.content.starts_with("model = \"o3\""));
    assert!(r1.content.contains("[mcp_servers.gh]\ncommand = \"npx\"\nargs = [\"-y\", \"a b\"]"), "{}", r1.content);
    assert_eq!(r1.content.split(BLOCK_START).count(), 2);
    assert_eq!(names(&r1.skipped), ["mine"]);
    let r2 = merge_toml_block(&r1.content, &[gh], "mcp_servers", to_lines);
    assert_eq!(r2.content, r1.content, "second run is a no-op");
    let r3 = merge_toml_block(&r2.content, &[], "mcp_servers", to_lines);
    assert_eq!(r3.removed, ["gh"]);
    assert!(!r3.content.contains(BLOCK_START));
    assert!(r3.content.contains("[mcp_servers.mine]"));
}

#[test]
fn path_expressions_for_posix_and_powershell_targets() {
    let posix = Target::new(&json!({"type": "ssh", "host": "h", "directory": "~/work/my app", "tmux": false}), None);
    assert_eq!(posix.kind, Kind::Posix);
    assert_eq!(posix.path_expr(&Loc::project(".mcp.json")), "\"$HOME/work/my app/.mcp.json\"");
    assert_eq!(posix.path_expr(&Loc::home(".claude/skills/x")), "\"$HOME/.claude/skills/x\"");
    let abs = Target::new(&json!({"type": "ssh", "host": "h", "directory": "/srv/$x", "tmux": false}), None);
    assert_eq!(abs.path_expr(&Loc::project("a")), "\"/srv/\\$x/a\"");
    if cfg!(windows) {
        let ps = Target::new(&json!({"type": "local", "directory": "C:\\Users\\o'neil\\proj"}), None);
        assert_eq!(ps.kind, Kind::PowerShell);
        assert_eq!(ps.path_expr(&Loc::project(".claude/skills")), "(Join-Path 'C:\\Users\\o''neil\\proj' '.claude\\skills')");
        assert_eq!(ps.path_expr(&Loc::home(".codex/config.toml")), "(Join-Path $HOME '.codex\\config.toml')");
    }
}

#[test]
fn script_output_sections_are_parsed() {
    let b64 = base64::engine::general_purpose::STANDARD.encode("{\"a\":1}");
    let out = [
        "noise",
        "@@TERMCLAW detect claude",
        "@@V 2.1.0 (Claude Code)",
        "@@RC 0",
        "@@TERMCLAW detect codex",
        "@@NONE",
        "@@TERMCLAW detect oc",
        "@@V Error: postinstall not run",
        "@@RC 1",
        "@@TERMCLAW file f0",
        &format!("@@B {b64}"),
        "@@TERMCLAW file f1",
        "@@NONE",
        "@@TERMCLAW cmd c1",
        "Added server",
        "@@EXIT 0",
        "@@TERMCLAW cmd c2",
        "boom",
        "@@EXIT 1",
    ]
    .join("\r\n");
    let p = parse_sections(&out);
    assert_eq!(p.detect["claude"].to_json(), json!({"installed": true, "working": true, "version": "2.1.0 (Claude Code)"}));
    assert_eq!(p.detect["oc"].to_json(), json!({"installed": true, "working": false, "version": "", "problem": "Error: postinstall not run"}));
    assert_eq!(p.detect["codex"].to_json(), json!({"installed": false}));
    assert_eq!(p.file["f0"].as_deref(), Some("{\"a\":1}"));
    assert_eq!(p.file["f1"], None);
    assert!(p.cmd["c1"].ok);
    assert_eq!(p.cmd["c1"].output, "Added server");
    assert!(!p.cmd["c2"].ok);
}

#[tokio::test]
async fn a_failing_file_write_stops_the_write_phase() {
    let d = tempfile::tempdir().unwrap();
    let dir = d.path();
    fs::write(dir.join("blocker"), "a file, not a folder").unwrap();
    let t = Target::new(&json!({"type": "local", "directory": dir.to_string_lossy()}), None);
    let script = [
        t.preamble(),
        t.strict(true),
        t.write_snippet(&Loc::project("blocker/sub/x.txt"), "cannot be written"),
        t.strict(false),
        t.echo("@@TERMCLAW_DONE"),
    ]
    .join("\n");
    let r = t.run(&script, 30000).await;
    assert!(!r.out.contains("@@TERMCLAW_DONE"), "done marker must not be printed after a failed write: {}", r.out);
    let script = [t.preamble(), t.strict(true), t.write_snippet(&Loc::project("good/x.txt"), "hi"), t.strict(false), t.echo("@@TERMCLAW_DONE")].join("\n");
    let ok = t.run(&script, 30000).await;
    assert!(ok.out.contains("@@TERMCLAW_DONE"), "{} {}", ok.out, ok.err);
    assert_eq!(fs::read_to_string(dir.join("good").join("x.txt")).unwrap(), "hi");
}

// ---------- agents-adapters ----------

fn stdio() -> Value {
    json!({"name": "gh", "type": "stdio", "command": "npx", "args": ["-y", "@mcp/github"], "env": {"TOKEN": "abc"}, "url": "", "headers": {}})
}
fn http() -> Value {
    json!({"name": "docs", "type": "http", "command": "", "args": [], "env": {}, "url": "https://x.dev/mcp", "headers": {"Authorization": "Bearer t"}})
}
fn det(version: &str) -> Detect {
    Detect { installed: true, working: true, version: version.into(), problem: String::new() }
}
fn apply(id: &str, content: Option<&str>, servers: &[Value], managed: &[&str], version: &str) -> MergeResult {
    let managed: Vec<String> = managed.iter().map(|x| x.to_string()).collect();
    by_id(id).unwrap().apply_mcp(content, servers, &managed, Kind::Posix, &det(version)).unwrap()
}
fn j(r: &MergeResult) -> Value {
    serde_json::from_str(&r.content).unwrap()
}

#[test]
fn every_adapter_is_complete() {
    for a in agents() {
        assert!(!a.id.is_empty() && !a.name.is_empty() && !a.bin.is_empty(), "{}", a.id);
        assert!(a.install_command(Kind::Posix).is_some(), "{} posix install", a.id);
        assert!(a.install_command(Kind::PowerShell).is_some(), "{} powershell install", a.id);
        for scope in &a.mcp_scopes {
            let f = a.mcp_file(scope).unwrap_or_else(|| panic!("{} mcp file {scope}", a.id));
            assert!(!f.loc.rel.is_empty(), "{} mcp file {scope}", a.id);
            let mut r = apply(a.id, None, &[stdio(), http()], &[], "9.9.9");
            r.added.sort();
            assert_eq!(r.added, ["docs", "gh"], "{}", a.id);
        }
        for scope in &a.skill_scopes {
            assert!(!a.skills_dir(scope).unwrap().rel.is_empty(), "{} skills {scope}", a.id);
        }
    }
    let mut ids: Vec<&str> = agents().iter().map(|a| a.id).collect();
    ids.dedup();
    assert_eq!(ids.len(), agents().len());
}

#[test]
fn claude_mcp_json_with_typed_entries() {
    let r = apply("claude", Some("{\"mcpServers\":{\"own\":{\"command\":\"x\"}}}"), &[stdio(), http()], &[], "");
    assert_eq!(j(&r)["mcpServers"]["gh"], json!({"type": "stdio", "command": "npx", "args": ["-y", "@mcp/github"], "env": {"TOKEN": "abc"}}));
    assert_eq!(j(&r)["mcpServers"]["docs"], json!({"type": "http", "url": "https://x.dev/mcp", "headers": {"Authorization": "Bearer t"}}));
    assert!(j(&r)["mcpServers"]["own"].is_object());
    assert_eq!(by_id("claude").unwrap().mcp_file("project").unwrap().loc.rel, ".mcp.json");
}

#[test]
fn opencode_v2_uses_mcp_servers_v1_uses_mcp_with_enabled() {
    let v2 = j(&apply("opencode", None, &[stdio(), http()], &[], "opencode v2.0.30"));
    assert_eq!(v2["mcp"]["servers"]["gh"], json!({"type": "local", "command": ["npx", "-y", "@mcp/github"], "environment": {"TOKEN": "abc"}}));
    assert_eq!(v2["mcp"]["servers"]["docs"], json!({"type": "remote", "url": "https://x.dev/mcp", "headers": {"Authorization": "Bearer t"}}));
    let v1 = j(&apply("opencode", Some("{\"$schema\":\"https://opencode.ai/config.json\"}"), &[stdio()], &[], "1.19.5"));
    assert_eq!(v1["mcp"]["gh"]["enabled"], true);
    assert_eq!(v1["$schema"], "https://opencode.ai/config.json");
}

#[test]
fn codex_toml_block_global_only() {
    let c = by_id("codex").unwrap();
    assert!(c.mcp_file("project").is_none());
    let r = apply("codex", Some("model = \"gpt-5\"\n"), &[stdio(), http()], &[], "");
    assert!(r.content.contains("[mcp_servers.gh]\ncommand = \"npx\"\nargs = [\"-y\", \"@mcp/github\"]\nenv = { TOKEN = \"abc\" }"), "{}", r.content);
    assert!(r.content.contains("[mcp_servers.docs]\nurl = \"https://x.dev/mcp\"\nhttp_headers = { Authorization = \"Bearer t\" }"), "{}", r.content);
    assert_eq!(c.skills_dir("user").unwrap().rel, ".agents/skills");
}

#[test]
fn agy_uses_server_url_copilot_adds_tools() {
    assert_eq!(j(&apply("agy", None, &[http()], &[], ""))["mcpServers"]["docs"], json!({"serverUrl": "https://x.dev/mcp", "headers": {"Authorization": "Bearer t"}}));
    assert_eq!(j(&apply("copilot", None, &[stdio()], &[], ""))["mcpServers"]["gh"]["tools"], json!(["*"]));
    assert!(by_id("amp").is_none(), "Amp is no longer offered");
    assert!(by_id("gemini").is_none(), "Gemini CLI is no longer offered (replaced by agy)");
    assert_eq!(j(&apply("qwen", None, &[http()], &[], ""))["mcpServers"]["docs"], json!({"httpUrl": "https://x.dev/mcp", "headers": {"Authorization": "Bearer t"}}));
}

#[test]
fn removing_a_deselected_managed_server_keeps_user_servers() {
    let first = apply("cursor", Some("{\"mcpServers\":{\"own\":{\"command\":\"x\"}}}"), &[stdio(), http()], &[], "");
    let second = apply("cursor", Some(&first.content), &[http()], &["gh", "docs"], "");
    assert_eq!(keys(&j(&second)["mcpServers"]), ["docs", "own"]);
    assert_eq!(second.removed, ["gh"]);
}

// ---------- apm ----------

#[test]
fn apm_references_accepted_and_rejected() {
    for ok in [
        "microsoft/apm-sample-package",
        "microsoft/apm-sample-package#v1.0.0",
        "github/awesome-copilot/skills/review-and-refactor",
        "anthropics/skills/skills/frontend-design#a1b2c3d",
        "azure-cloud-development@awesome-copilot",
        "https://gitlab.com/team/pkg.git#main",
        "git@github.com:team/pkg.git",
    ] {
        assert!(valid_ref(ok), "{ok}");
    }
    for bad in ["", "just-a-name", "owner/repo; rm -rf ~", "owner/repo && x", "owner/repo $(id)", "owner/'repo'", "owner/repo|x", "owner /repo"] {
        assert!(!valid_ref(bad), "{bad}");
    }
}

#[test]
fn apm_reference_descriptions() {
    let m = |r: &str| describe_ref(r)["message"].as_str().unwrap().to_string();
    assert_eq!(m("microsoft/apm-sample-package#v1.0.0"), "GitHub microsoft/apm-sample-package · pinned to v1.0.0");
    assert!(m("anthropics/skills/skills/frontend-design").contains("sub-folder skills/frontend-design"));
    assert!(m("https://code.example.com/team/skills.git").starts_with("Git repository over HTTPS (code.example.com)"));
    assert_eq!(m("git@gitlab.example.com:team/skills.git#main"), "Git repository over SSH (gitlab.example.com) · pinned to main");
    assert!(m("azure-cloud-development@awesome-copilot").contains("marketplace \"awesome-copilot\""));
    assert_eq!(describe_ref("owner/repo; rm -rf ~")["valid"], false);
    assert_eq!(describe_ref(""), json!({"valid": false, "message": ""}));
}

#[test]
fn apm_references_become_git_sources() {
    let j = |r: &str| ref_to_source(r).unwrap().to_json();
    assert_eq!(j("microsoft/apm-sample-package#v1.0.0"), json!({"url": "https://github.com/microsoft/apm-sample-package.git", "path": "", "ref": "v1.0.0", "name": "apm-sample-package"}));
    assert_eq!(j("anthropics/skills/skills/frontend-design"), json!({"url": "https://github.com/anthropics/skills.git", "path": "skills/frontend-design", "ref": "", "name": "frontend-design"}));
    assert_eq!(j("git@gitlab.example.com:team/skills.git#main"), json!({"url": "git@gitlab.example.com:team/skills.git", "path": "", "ref": "main", "name": "skills"}));
    assert!(ref_to_source("azure-cloud-development@awesome-copilot").unwrap_err().contains("only be installed with APM"));
}

#[test]
fn skill_md_without_frontmatter_uses_first_paragraph() {
    let d = tempfile::tempdir().unwrap();
    fs::create_dir(d.path().join("x")).unwrap();
    fs::write(d.path().join("x").join("SKILL.md"), "# Style Checker\n\nCheck code against the style guide.\n\n## When\n- a\n").unwrap();
    assert_eq!(SkillsRepo::new(d.path(), vec![]).list()[0].description, "Check code against the style guide.");
}

#[test]
fn apm_targets_map_agents() {
    assert_eq!(apm_targets(&["claude", "copilot", "agy", "pi", "qwen", "claude"]), ["claude", "copilot", "antigravity"]);
}

#[test]
fn apm_deploy_plan() {
    let sv = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();
    let plan = plan_apm(&sv(&["a/b", "c/d"]), &sv(&["c/d", "x/y"]));
    assert_eq!((plan.add.clone(), plan.remove.clone(), plan.keep.clone()), (sv(&["a/b"]), sv(&["x/y"]), sv(&["c/d"])));
    assert_eq!(
        apm_deploy_commands(&sv(&["a/b", "c/d"]), &sv(&["x/y"]), &sv(&["claude", "copilot"]), false),
        ["apm uninstall x/y", "apm install --target claude,copilot a/b c/d"]
    );
    assert_eq!(apm_deploy_commands(&[], &sv(&["x/y"]), &[], true), ["apm uninstall -g x/y", "apm install -g"]);
    assert_eq!(apm_action_command("update", &sv(&["claude"]), false).unwrap(), "apm update --yes --target claude");
    assert_eq!(apm_action_command("outdated", &[], true).unwrap(), "apm outdated -g");
}

#[test]
fn apm_output_is_cleaned() {
    assert_eq!(clean_output("\x1b[32m[*] Installed\x1b[0m\n\n  done  \n"), "[*] Installed\n  done  ");
}

// ---------- skill-sources ----------

#[test]
fn source_validation() {
    for url in ["https://code.example.com/team/skills.git", "git@gitlab.example.com:team/skills.git", "ssh://git@host/team/skills.git", "C:\\repos\\skills", "/srv/repos/skills"] {
        assert_eq!(valid_source(&json!({"url": url})), None, "{url}");
    }
    assert!(valid_source(&json!({"url": "skills"})).is_some());
    assert!(valid_source(&json!({"url": "https://x/y.git", "ref": "main; rm -rf ~"})).is_some());
    assert!(valid_source(&json!({"url": "https://x/y.git", "path": "../etc"})).is_some());
    assert_eq!(valid_source(&json!({"url": "https://x/y.git", "ref": "release/1.2", "path": "skills/team"})), None);
    assert_eq!(source_slug(&json!({"name": "Team Skills!"})), "team-skills");
}

#[test]
fn skill_folders_are_found_at_any_depth() {
    let d = tempfile::tempdir().unwrap();
    let root = d.path();
    let mk = |rel: &str| {
        fs::create_dir_all(root.join(rel)).unwrap();
        fs::write(root.join(rel).join("SKILL.md"), "---\nname: x\n---\n").unwrap();
    };
    mk("skills/a");
    mk("skills/group/b");
    mk("skills/a/nested-should-be-ignored");
    fs::create_dir_all(root.join(".git").join("x")).unwrap();
    fs::write(root.join(".git").join("x").join("SKILL.md"), "").unwrap();
    let mut found: Vec<String> =
        find_skill_dirs(root).iter().map(|p| p.strip_prefix(root).unwrap().to_string_lossy().replace('\\', "/")).collect();
    found.sort();
    assert_eq!(found, ["skills/a", "skills/group/b"]);
    let single = tempfile::tempdir().unwrap();
    fs::write(single.path().join("SKILL.md"), "---\nname: one\n---\n").unwrap();
    assert_eq!(find_skill_dirs(single.path()), [single.path().to_path_buf()]);
}

// ---------- deploy helpers + API ----------

#[test]
fn sanitize_name_like_js() {
    assert_eq!(crate::deploy::sanitize_name("  My Server!! v2 "), "my-server-v2");
    assert_eq!(crate::deploy::sanitize_name("--a_b--"), "a_b");
}

fn core() -> (tempfile::TempDir, Arc<Core>) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    let d = tempfile::tempdir().unwrap();
    let c = Core::new(d.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[crate::register]);
    (d, c)
}

#[tokio::test]
async fn apm_library_save_and_delete() {
    let (_d, c) = core();
    let err = dispatch(&c, "apmLibrarySave", vec![json!({"ref": "owner/repo; rm -rf ~"})]).await.unwrap_err();
    assert_eq!(err, "Invalid package reference. Use owner/repo[/path][#ref], plugin@marketplace or a Git URL.");
    let id = dispatch(&c, "apmLibrarySave", vec![json!({"ref": " microsoft/apm-sample-package ", "description": " d "})]).await.unwrap();
    let id = id.as_str().unwrap().to_string();
    c.store().save_project(&json!({"id": "p1", "name": "proj", "type": "local", "path": "/tmp", "agentSetup": {"apm": [id.clone(), "other"]}}));
    assert_eq!(c.store().data["apmLibrary"][0], json!({"id": id, "ref": "microsoft/apm-sample-package", "description": "d"}));
    dispatch(&c, "apmLibraryDelete", vec![json!(id)]).await.unwrap();
    assert_eq!(c.store().data["apmLibrary"], json!([]));
    assert_eq!(c.store().get_project("p1").unwrap()["agentSetup"]["apm"], json!(["other"]));
    let d = dispatch(&c, "apmDescribeRef", vec![json!("")]).await.unwrap();
    assert_eq!(d, json!({"valid": false, "message": ""}));
}

#[tokio::test]
async fn skill_sources_api() {
    let (_d, c) = core();
    // APM notation is converted to a GitHub source
    let id = dispatch(&c, "skillSourceSave", vec![json!({"url": "anthropics/skills/skills/frontend-design"})]).await.unwrap();
    let src = c.store().data["skillSources"][0].clone();
    assert_eq!(src["id"], id);
    assert_eq!(src["url"], "https://github.com/anthropics/skills.git");
    assert_eq!(src["path"], "skills/frontend-design");
    assert_eq!(src["name"], "frontend-design");
    let err = dispatch(&c, "skillSourceSave", vec![json!({"url": "https://x/y.git", "name": "Frontend-Design"})]).await.unwrap_err();
    assert_eq!(err, "A source with this name already exists");
    let err = dispatch(&c, "skillSourceSave", vec![json!({"url": "skills"})]).await.unwrap_err();
    assert!(!err.is_empty());
    let err = dispatch(&c, "skillSourceSave", vec![json!({"url": "azure-cloud-development@awesome-copilot"})]).await.unwrap_err();
    assert!(err.contains("only be installed with APM"), "{err}");
    assert_eq!(dispatch(&c, "skillSourceSync", vec![json!("nope")]).await.unwrap_err(), "unknown source");
    assert_eq!(dispatch(&c, "apmToSkillSource", vec![json!("nope")]).await.unwrap_err(), "unknown APM package");
    dispatch(&c, "skillSourceDelete", vec![id]).await.unwrap();
    assert_eq!(c.store().data["skillSources"], json!([]));
}

#[tokio::test]
async fn skills_and_agents_api() {
    let (d, c) = core();
    let list = dispatch(&c, "skillsList", vec![]).await.unwrap();
    assert_eq!(list["dir"], d.path().join("skills").to_string_lossy().to_string());
    assert_eq!(list["skills"], json!([]));
    let f = dispatch(&c, "skillsCreate", vec![json!("my-skill"), json!("Does things")]).await.unwrap();
    assert!(std::path::Path::new(f.as_str().unwrap()).exists());
    let list = dispatch(&c, "skillsList", vec![]).await.unwrap();
    assert_eq!(list["skills"][0]["name"], "my-skill");
    // Headless: dialogs fail with an error
    assert!(dispatch(&c, "skillsImport", vec![]).await.is_err());

    let agents = dispatch(&c, "agentsList", vec![]).await.unwrap();
    assert_eq!(agents.as_array().unwrap().len(), crate::registry::agents().len());
    assert_eq!(agents[0]["id"], "claude");
    assert_eq!(agents[0]["mcpScopes"], json!(["project", "user"]));
    let tools = dispatch(&c, "agentsTools", vec![]).await.unwrap();
    assert_eq!(tools[0]["id"], "apm");
}

/// A full deploy against a local project folder; agents found on this machine vary, so only
/// the parts that do not depend on them are checked.
#[cfg(unix)]
#[tokio::test]
async fn deploy_writes_manifest_to_local_project() {
    let (_d, c) = core();
    let proj = tempfile::tempdir().unwrap();
    c.store().save_project(&json!({
        "id": "p1", "name": "proj", "type": "local", "directory": proj.path().to_string_lossy(), "path": proj.path().to_string_lossy(),
        "agentSetup": {"scope": "project", "agents": ["qwen"], "mcp": [], "skills": []}
    }));
    let setup = crate::agent_setup(&c);
    let p = c.store().get_project("p1").cloned().unwrap();
    let ic = setup.install_command(&p, "apm").unwrap();
    assert_eq!(ic["kind"], "posix");
    assert_eq!(setup.install_command(&p, "nope").unwrap_err(), "unknown agent nope");
    let report = dispatch(&c, "agentsDeploy", vec![json!("p1")]).await.unwrap();
    assert_eq!(report["scope"], "project");
    assert_eq!(report["agents"][0]["id"], "qwen");
    assert_eq!(report["errors"], json!([]), "{report}");
    let m: Value = serde_json::from_str(&fs::read_to_string(proj.path().join(".termclaw/deployed.json")).unwrap()).unwrap();
    assert!(m["_updated"].is_string());
    let last = c.store().get_project("p1").unwrap()["agentSetup"]["lastDeploy"].clone();
    assert_eq!(last["ok"], report["ok"]);
}

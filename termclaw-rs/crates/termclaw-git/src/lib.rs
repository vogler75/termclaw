//! Git tab: port of src/main/git.js (GitManager) plus the git API methods and `gitAction` glue of main.js.
mod manager;
mod parse;

pub use manager::Git;
use serde_json::Value;
use std::sync::Arc;
use termclaw_core::api::{Args, Registry};
use termclaw_core::core::Core;
use termclaw_core::util::{get, js_string, truthy};

fn git(core: &Arc<Core>) -> Arc<Git> {
    core.ext(Git::default)
}

/// `[...].join(', ')` of JS: null / undefined items become "".
fn join_js<'a>(items: impl Iterator<Item = &'a Value>) -> String {
    items.map(|v| if v.is_null() { String::new() } else { js_string(v) }).collect::<Vec<_>>().join(", ")
}

/// Audit detail of a git action (same texts as main.js).
fn action_detail(action: &str, a: &Value) -> String {
    let list = |k: &str| get(a, k).as_array().cloned().unwrap_or_default();
    match action {
        "commit" => {
            let what = if truthy(get(a, "all")) {
                "all files".to_string()
            } else {
                let n = match get(a, "files") {
                    Value::Array(v) => v.len(),
                    Value::String(s) if !s.is_empty() => s.encode_utf16().count(),
                    _ => 0,
                };
                format!("{n} files")
            };
            format!("\"{}\" ({what})", parse::tpl(a.get("summary")))
        }
        "discard" => join_js(list("files").iter().map(|f| f.get("path").unwrap_or(&Value::Null))),
        "ignore" => {
            let n = list("untrack").len();
            let extra = if n > 0 { format!(" (untracked {n})") } else { String::new() };
            join_js(list("patterns").iter()) + &extra
        }
        _ => {
            let v = if truthy(get(a, "name")) { get(a, "name") } else { get(a, "hash") };
            if truthy(v) {
                js_string(v)
            } else {
                String::new()
            }
        }
    }
}

const ACTIONS: [&str; 21] = [
    "commit", "push", "pull", "fetch", "discard", "checkout", "createBranch", "deleteBranch", "mergeBranch",
    "rebaseBranch", "renameBranch", "stashPush", "stashApply", "stashDrop", "resolveConflict", "continueOp",
    "abortOp", "prCheckout", "undoCommit", "revertCommit", "ignore",
];

async fn run_action(core: &Arc<Core>, g: &Git, pid: &str, repo: &Value, action: &str, a: &Value) -> Result<Value, String> {
    match action {
        "commit" => g.commit(core, pid, repo, a).await,
        "push" => g.push(core, pid, repo, a).await,
        "pull" => g.pull(core, pid, repo, a).await,
        "fetch" => g.fetch(core, pid, repo).await,
        "discard" => g.discard(core, pid, repo, get(a, "files"), a).await,
        "checkout" => g.checkout(core, pid, repo, a).await,
        "createBranch" => g.create_branch(core, pid, repo, get(a, "name")).await,
        "deleteBranch" => g.delete_branch(core, pid, repo, get(a, "name"), a).await,
        "mergeBranch" => g.merge_branch(core, pid, repo, get(a, "name")).await,
        "rebaseBranch" => g.rebase_branch(core, pid, repo, get(a, "name")).await,
        "renameBranch" => g.rename_branch(core, pid, repo, a).await,
        "stashPush" => g.stash_push(core, pid, repo, a).await,
        "stashApply" => g.stash_apply(core, pid, repo, a).await,
        "stashDrop" => g.stash_drop(core, pid, repo, a).await,
        "resolveConflict" => g.resolve_conflict(core, pid, repo, a).await,
        "continueOp" => g.continue_op(core, pid, repo, get(a, "op")).await,
        "abortOp" => g.abort_op(core, pid, repo, get(a, "op")).await,
        "prCheckout" => g.pr_checkout(core, pid, repo, get(a, "number")).await,
        "undoCommit" => g.undo_commit(core, pid, repo).await,
        "revertCommit" => g.revert_commit(core, pid, repo, get(a, "hash")).await,
        "ignore" => g.ignore(core, pid, repo, a).await,
        _ => unreachable!(),
    }
}

/// gitAction(projectId, repo, action, args): runs the action and writes an audit entry (also on failure).
async fn git_action(core: Arc<Core>, args: Args) -> Result<Value, String> {
    let pid = args.str(0);
    let repo = args.value(1);
    let p = core.store().get_project(&pid).cloned();
    let action = args.0.get(2);
    let name = match action.and_then(Value::as_str) {
        Some(a) if ACTIONS.contains(&a) => a.to_string(),
        _ => return Err(format!("Unknown git action {}", parse::tpl(action))),
    };
    let a = args.obj(3);
    let detail = action_detail(&name, &a);
    let who = match &p {
        Some(p) => parse::tpl(p.get("name")),
        None => pid.clone(),
    };
    let base = format!("{who}: {}{}", js_string(&repo), if detail.is_empty() { String::new() } else { format!(" · {detail}") });
    let g = git(&core);
    match run_action(&core, &g, &pid, &repo, &name, &a).await {
        Ok(v) => {
            core.audit("app", &format!("git.{name}"), base);
            Ok(v)
        }
        Err(e) => {
            let first = e.split('\n').next().unwrap_or("");
            core.audit("app", &format!("git.{name}"), format!("{base} · failed: {first}"));
            Err(e)
        }
    }
}

pub fn register(core: &Arc<Core>, reg: &mut Registry) {
    let reset = |c: &Arc<Core>, v: &Value| {
        if let Some(g) = c.try_ext::<Git>() {
            g.reset(&js_string(v));
        }
    };
    core.on("git:reset", reset);
    core.on("project:deleting", reset);

    reg.r#async("gitRepos", |c, a| async move { git(&c).repos(&c, &a.str(0), a.bool(1)).await });
    reg.r#async("gitState", |c, a| async move { git(&c).state(&c, &a.str(0), a.get(1)).await });
    reg.r#async("gitDiff", |c, a| async move { git(&c).diff(&c, &a.str(0), a.get(1), a.get(2)).await });
    reg.r#async("gitCommitInfo", |c, a| async move { git(&c).commit_info(&c, &a.str(0), a.get(1), a.get(2)).await });
    reg.r#async("gitCommitDiff", |c, a| async move {
        git(&c).commit_diff(&c, &a.str(0), a.get(1), a.get(2), a.get(3)).await
    });
    reg.r#async("gitStashShow", |c, a| async move {
        let r = a.0.get(2).filter(|v| !v.is_null());
        git(&c).stash_show(&c, &a.str(0), a.get(1), r).await
    });
    reg.r#async("gitPrStatus", |c, a| async move { git(&c).pr_status(&c, &a.str(0), a.get(1)).await });
    reg.r#async("gitPrList", |c, a| async move { git(&c).pr_list(&c, &a.str(0), a.get(1)).await });
    reg.r#async("gitAction", git_action);
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::path::Path;
    use std::process::Command;
    use termclaw_core::api::dispatch;
    use termclaw_core::{core::CliOptions, platform::HeadlessPlatform};

    fn has_git() -> bool {
        Command::new("git").arg("--version").output().map(|o| o.status.success()).unwrap_or(false)
    }

    fn sh(dir: &Path, args: &[&str]) -> String {
        let o = Command::new("git").arg("-C").arg(dir).args(args).output().unwrap();
        assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
        String::from_utf8_lossy(&o.stdout).into_owned()
    }

    fn init_repo(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        sh(dir, &["init", "-q", "-b", "main"]);
        for (k, v) in [("user.email", "t@example.com"), ("user.name", "Tester"), ("core.autocrlf", "false"), ("commit.gpgsign", "false")] {
            sh(dir, &["config", k, v]);
        }
    }

    fn setup(paths: &Path) -> (tempfile::TempDir, Arc<Core>, String) {
        std::env::set_var("TERMCLAW_SECRETS", "plain");
        let d = tempfile::tempdir().unwrap();
        let c = Core::new(d.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[register]);
        let p = c.store().save_project(&json!({
            "id": "p1", "name": "proj", "type": "local", "path": paths.to_string_lossy(),
            "git": {"enabled": true, "paths": paths.to_string_lossy(), "depth": 3}
        }));
        let id = p["id"].as_str().unwrap().to_string();
        (d, c, id)
    }

    async fn call(c: &Arc<Core>, m: &str, args: Vec<Value>) -> Result<Value, String> {
        dispatch(c, m, args).await
    }

    async fn act(c: &Arc<Core>, pid: &str, repo: &str, action: &str, a: Value) -> Result<Value, String> {
        call(c, "gitAction", vec![json!(pid), json!(repo), json!(action), a]).await
    }

    #[test]
    fn audit_details() {
        assert_eq!(action_detail("commit", &json!({"summary": "Fix", "files": [{}, {}]})), "\"Fix\" (2 files)");
        assert_eq!(action_detail("commit", &json!({"summary": "Fix", "all": true})), "\"Fix\" (all files)");
        assert_eq!(action_detail("commit", &json!({})), "\"undefined\" (0 files)");
        assert_eq!(action_detail("discard", &json!({"files": [{"path": "a"}, {"path": "b"}, {}]})), "a, b, ");
        assert_eq!(action_detail("ignore", &json!({"patterns": ["*.log", "x"], "untrack": ["x"]})), "*.log, x (untracked 1)");
        assert_eq!(action_detail("ignore", &json!({"patterns": ["*.log"]})), "*.log");
        assert_eq!(action_detail("checkout", &json!({"name": "dev"})), "dev");
        assert_eq!(action_detail("revertCommit", &json!({"hash": "abc123"})), "abc123");
        assert_eq!(action_detail("fetch", &json!({})), "");
    }

    #[tokio::test]
    async fn validation_and_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let (_d, c, pid) = setup(tmp.path());
        assert_eq!(call(&c, "gitState", vec![json!("nope"), json!("/x")]).await.unwrap_err(), "Unknown project");
        assert_eq!(call(&c, "gitState", vec![json!(pid), json!("-x")]).await.unwrap_err(), "Invalid repository path");
        assert_eq!(call(&c, "gitState", vec![json!(pid), json!(null)]).await.unwrap_err(), "Invalid repository path");
        assert_eq!(act(&c, &pid, "/x", "bogus", json!({})).await.unwrap_err(), "Unknown git action bogus");
        assert_eq!(call(&c, "gitAction", vec![json!(pid), json!("/x")]).await.unwrap_err(), "Unknown git action undefined");
        assert_eq!(call(&c, "gitStashShow", vec![json!(pid), json!("/x"), json!("HEAD")]).await.unwrap_err(), "Invalid stash reference");
        assert_eq!(act(&c, &pid, "/x", "prCheckout", json!({"number": "1.5"})).await.unwrap_err(), "Invalid pull request number");
        assert_eq!(act(&c, &pid, "/x", "commit", json!({"summary": "  "})).await.unwrap_err(), "A commit summary is needed");
        assert_eq!(act(&c, &pid, "/x", "commit", json!({"summary": "s"})).await.unwrap_err(), "No files selected");
        assert_eq!(act(&c, &pid, "/x", "continueOp", json!({"op": "bisect"})).await.unwrap_err(), "Unknown operation");
        assert_eq!(act(&c, &pid, "/x", "ignore", json!({"patterns": ["a\nb"]})).await.unwrap_err(), "Nothing to ignore");
        assert_eq!(call(&c, "gitCommitInfo", vec![json!(pid), json!("/x"), json!("--all")]).await.unwrap_err(), "Invalid commit");
        let audit = c.audit.list(usize::MAX);
        assert!(audit.iter().any(|e| e["action"] == "git.commit"
            && e["detail"].as_str().unwrap().contains("proj: /x · \"s\" (0 files) · failed: No files selected")));
        // disabled git
        c.store().save_project(&json!({"id": pid, "name": "proj", "type": "local", "git": {"enabled": false}}));
        assert_eq!(call(&c, "gitRepos", vec![json!(pid)]).await.unwrap_err(), "Git is not enabled for this project");
    }

    #[tokio::test]
    async fn real_repo_workflow() {
        if !has_git() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let repo_dir = root.join("app");
        init_repo(&repo_dir);
        init_repo(&root.join("node_modules").join("dep"));
        std::fs::write(repo_dir.join("a.txt"), "one\n").unwrap();
        sh(&repo_dir, &["add", "-A"]);
        sh(&repo_dir, &["commit", "-q", "-m", "init"]);
        let repo = repo_dir.to_string_lossy().to_string();
        let (_d, c, pid) = setup(&root);

        let scan = call(&c, "gitRepos", vec![json!(pid), json!(true)]).await.unwrap();
        let repos = scan["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1, "{scan}");
        assert_eq!(repos[0]["path"], repo.as_str());
        assert_eq!(repos[0]["name"], "app");
        assert_eq!(repos[0]["head"], "main");

        std::fs::write(repo_dir.join("a.txt"), "one\ntwo\n").unwrap();
        std::fs::write(repo_dir.join("b.txt"), "new\n").unwrap();
        std::fs::write(repo_dir.join("x.log"), "log\n").unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["branch"]["head"], "main");
        assert_eq!(st["inProgress"], "");
        assert_eq!(st["log"].as_array().unwrap().len(), 1);
        let files = st["files"].as_array().unwrap();
        let fa = files.iter().find(|f| f["path"] == "a.txt").unwrap().clone();
        let fb = files.iter().find(|f| f["path"] == "b.txt").unwrap().clone();
        assert_eq!(fa["status"], "modified");
        assert_eq!(fb["status"], "new");

        let d = call(&c, "gitDiff", vec![json!(pid), json!(repo), fa.clone()]).await.unwrap();
        assert!(d["diff"].as_str().unwrap().contains("+two"), "{d}");
        let d = call(&c, "gitDiff", vec![json!(pid), json!(repo), fb.clone()]).await.unwrap();
        assert!(d["diff"].as_str().unwrap().contains("+new"), "{d}");

        act(&c, &pid, &repo, "commit", json!({"summary": "Add two", "description": "Body text", "files": [fa]})).await.unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        let log = st["log"].as_array().unwrap();
        assert_eq!(log.len(), 2);
        let hash = log[0]["hash"].as_str().unwrap().to_string();
        let info = call(&c, "gitCommitInfo", vec![json!(pid), json!(repo), json!(hash)]).await.unwrap();
        assert_eq!(info["subject"], "Add two");
        assert_eq!(info["body"], "Body text");
        assert_eq!(info["author"], "Tester");
        assert_eq!(info["parents"].as_array().unwrap().len(), 1);
        assert_eq!(info["files"][0]["path"], "a.txt");
        let cd = call(&c, "gitCommitDiff", vec![json!(pid), json!(repo), json!(hash), json!({"path": "a.txt"})]).await.unwrap();
        assert!(cd["diff"].as_str().unwrap().contains("+two"));

        // b.txt still untracked → discard deletes it
        act(&c, &pid, &repo, "discard", json!({"files": [fb]})).await.unwrap();
        assert!(!repo_dir.join("b.txt").exists());

        act(&c, &pid, &repo, "createBranch", json!({"name": "feature"})).await.unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["branch"]["head"], "feature");
        assert!(st["branches"]["local"].as_array().unwrap().iter().any(|b| b["name"] == "main"));
        // no upstream: unpushed = null, undo allowed
        act(&c, &pid, &repo, "undoCommit", json!({})).await.unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["log"].as_array().unwrap().len(), 1);
        assert_eq!(
            act(&c, &pid, &repo, "undoCommit", json!({})).await.unwrap_err(),
            "The first commit of a repository cannot be undone here"
        );

        act(&c, &pid, &repo, "ignore", json!({"patterns": ["*.log", "/b.txt"]})).await.unwrap();
        act(&c, &pid, &repo, "ignore", json!({"patterns": ["*.log"]})).await.unwrap();
        assert_eq!(std::fs::read_to_string(repo_dir.join(".gitignore")).unwrap(), "*.log\n/b.txt\n");

        let e = act(&c, &pid, &repo, "push", json!({})).await.unwrap_err();
        assert!(e.contains("no remote"), "{e}");
        assert_eq!(act(&c, &pid, &repo, "createBranch", json!({"name": "--force"})).await.unwrap_err(), "Invalid branch name");

        // gh is optional: either not installed or a result object
        let pr = call(&c, "gitPrStatus", vec![json!(pid), json!(repo)]).await.unwrap();
        assert!(pr.get("available").is_some());

        let audit = c.audit.list(usize::MAX);
        let detail = |a: &str| audit.iter().filter(|e| e["action"] == a).map(|e| js_string(&e["detail"])).collect::<Vec<_>>();
        assert!(detail("git.commit").iter().any(|d| d == &format!("proj: {repo} · \"Add two\" (1 files)")), "{audit:?}");
        assert!(detail("git.discard").iter().any(|d| d == &format!("proj: {repo} · b.txt")));
        assert!(detail("git.createBranch").iter().any(|d| d == &format!("proj: {repo} · feature")));
        assert!(detail("git.push").iter().any(|d| d.contains("· failed: This repository has no remote to push to")));
    }

    #[tokio::test]
    async fn real_repo_stash_branches_remote() {
        if !has_git() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        init_repo(&root);
        let repo = root.to_string_lossy().to_string();
        let (_d, c, pid) = setup(&root);
        std::fs::write(root.join("a.txt"), "1\n").unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["log"], json!([]));
        act(&c, &pid, &repo, "commit", json!({"summary": "first", "all": true})).await.unwrap();
        act(&c, &pid, &repo, "commit", json!({"summary": "first (amended)", "amend": true})).await.unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["log"].as_array().unwrap().len(), 1);
        assert_eq!(st["log"][0]["subject"], "first (amended)");

        std::fs::write(root.join("a.txt"), "1\n2\n").unwrap();
        std::fs::write(root.join("u.txt"), "u\n").unwrap();
        act(&c, &pid, &repo, "stashPush", json!({"message": "wip"})).await.unwrap();
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["stashes"], 1);
        assert_eq!(st["files"], json!([]));
        assert!(st["stashList"][0]["message"].as_str().unwrap().contains("wip"));
        let show = call(&c, "gitStashShow", vec![json!(pid), json!(repo)]).await.unwrap();
        assert!(show["diff"].as_str().unwrap().contains("+2"), "{show}");
        act(&c, &pid, &repo, "stashApply", json!({"pop": true})).await.unwrap();
        assert!(root.join("u.txt").exists());
        act(&c, &pid, &repo, "commit", json!({"summary": "second", "all": true})).await.unwrap();

        sh(&root, &["branch", "topic"]);
        act(&c, &pid, &repo, "renameBranch", json!({"oldName": "topic", "newName": "topic2"})).await.unwrap();
        act(&c, &pid, &repo, "checkout", json!({"name": "topic2"})).await.unwrap();
        std::fs::write(root.join("t.txt"), "t\n").unwrap();
        act(&c, &pid, &repo, "commit", json!({"summary": "topic work", "all": true})).await.unwrap();
        act(&c, &pid, &repo, "checkout", json!({"name": "main"})).await.unwrap();
        act(&c, &pid, &repo, "mergeBranch", json!({"name": "topic2"})).await.unwrap();
        assert!(root.join("t.txt").exists());
        act(&c, &pid, &repo, "deleteBranch", json!({"name": "topic2"})).await.unwrap();

        sh(&root, &["remote", "add", "origin", "git@gitlab.com:group/sub/proj.git"]);
        let st = call(&c, "gitState", vec![json!(pid), json!(repo)]).await.unwrap();
        assert_eq!(st["web"]["provider"], "gitlab", "{}", st["web"]);
        assert_eq!(st["remotes"][0]["name"], "origin");
        assert!(st["web"]["branchUrl"].as_str().unwrap().contains("main"));

        // busy lock released after each action; scan cache reset by the hook
        c.fire("git:reset", &json!(pid));
        let scan = call(&c, "gitRepos", vec![json!(pid)]).await.unwrap();
        assert_eq!(scan["repos"][0]["path"], repo.as_str());
        let again = call(&c, "gitRepos", vec![json!(pid)]).await.unwrap();
        assert_eq!(scan, again);
    }
}

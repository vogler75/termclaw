//! GitManager of git.js: running git (local / over ssh), repository scan cache and all actions.
use crate::parse::*;
use futures::future::{BoxFuture, FutureExt, Shared};
use serde_json::{json, Map, Value};
use std::collections::{BTreeSet, HashMap};
use std::process::Stdio;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use termclaw_core::connect::{build_remote_exec, posix_dir, shq, windows_only_terminal, windows_target, Spec, IS_WIN};
use termclaw_core::core::Core;
use termclaw_core::util::{get, js_number, js_string, now_ms, num, s, truthy};

pub const SCAN_TTL_MS: i64 = 30_000;
const GIT_ENV: [(&str, &str); 3] = [("GIT_TERMINAL_PROMPT", "0"), ("GIT_OPTIONAL_LOCKS", "0"), ("LC_ALL", "C")];

type ScanFut = Shared<BoxFuture<'static, Result<Value, String>>>;

#[derive(Default)]
struct Scan {
    at: i64,
    result: Option<Value>,
    pending: Option<(u64, ScanFut)>,
}

/// Module state: scan cache per project and the running action per repository.
#[derive(Default)]
pub struct Git {
    scans: Arc<Mutex<HashMap<String, Scan>>>,
    busy: Mutex<HashMap<String, String>>,
    gen: AtomicU64,
}

/// Result of a spawned process (`code` = None when killed by a signal).
pub struct Out {
    pub code: Option<i32>,
    pub out: String,
    pub err: String,
}

impl Out {
    fn code_str(&self) -> String {
        self.code.map(|c| c.to_string()).unwrap_or_else(|| "null".into())
    }
}

struct BusyGuard<'a> {
    git: &'a Git,
    key: String,
}

impl Drop for BusyGuard<'_> {
    fn drop(&mut self) {
        self.git.busy.lock().unwrap().remove(&self.key);
    }
}

fn spawn_error(file: &str, e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::NotFound {
        format!("spawn {file} ENOENT")
    } else {
        format!("spawn {file} {e}")
    }
}

/// runSpec: env = own env + spec.env, killed after the timeout ("git timed out").
pub async fn run_spec(spec: &Spec, timeout_ms: u64) -> Result<Out, String> {
    let mut cmd = spec.tokio_command();
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = cmd.spawn().map_err(|e| spawn_error(&spec.file, &e))?;
    match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await {
        Err(_) => Err("git timed out".into()),
        Ok(Err(e)) => Err(e.to_string()),
        Ok(Ok(o)) => Ok(Out {
            code: o.status.code(),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        }),
    }
}

/// execFile semantics: never fails; a missing program gives code 127 with `not_found` as stderr.
async fn exec_file(spec: Spec, timeout_ms: u64, not_found: &str) -> R {
    let mut cmd = spec.tokio_command();
    cmd.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            return R { code: 127, out: String::new(), err: not_found.into() }
        }
        Err(_) => return R { code: 1, ..Default::default() },
    };
    match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait_with_output()).await {
        Ok(Ok(o)) => R {
            code: o.status.code().map(i64::from).unwrap_or(1),
            out: String::from_utf8_lossy(&o.stdout).into_owned(),
            err: String::from_utf8_lossy(&o.stderr).into_owned(),
        },
        _ => R { code: 1, ..Default::default() },
    }
}

/// `execFile('git', ['-C', cwd, ...args])` with GIT_ENV (local Windows projects).
async fn exec_git(cwd: &str, args: &[String], timeout_ms: u64) -> R {
    let mut a = vec!["-C".to_string(), cwd.to_string()];
    a.extend(args.iter().cloned());
    let env = GIT_ENV.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    exec_file(Spec::new("git", a).with_env(Some(env)), timeout_ms, "git not found on this computer (install Git for Windows)").await
}

/// Local projects on Windows run git.exe directly; everything else runs a POSIX script.
pub fn local_windows(project: &Value) -> bool {
    let t = s(project, "type");
    IS_WIN && (t == "local" || t.is_empty())
}

fn check_project(project: &Value) -> Result<(), String> {
    if windows_target(project) {
        return Err(windows_only_terminal("The Git tab"));
    }
    Ok(())
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|x| x.to_string()).collect()
}

/// Runs git commands in one repository. Entries are None for commands that did not run.
pub async fn run_git(
    project: &Value,
    host: Option<&Value>,
    repo: &str,
    cmds: &[Vec<String>],
    timeout_ms: u64,
    stop: bool,
) -> Result<Vec<Option<R>>, String> {
    check_project(project)?;
    if local_windows(project) {
        let mut res = vec![];
        for args in cmds {
            let r = exec_git(repo, args, timeout_ms).await;
            let failed = r.code != 0;
            res.push(Some(r));
            if stop && failed {
                break;
            }
        }
        res.resize(cmds.len(), None);
        return Ok(res);
    }
    let spec = build_remote_exec(project, host, &posix_sh(&batch_script(repo, cmds, stop)))?;
    let r = run_spec(&spec, timeout_ms).await?;
    if r.code == Some(97) {
        return Err(format!("Repository folder not found: {repo}"));
    }
    let res = parse_batch(&r.out, cmds.len());
    if res.iter().all(Option::is_none) {
        let t = last_lines(if r.err.is_empty() { &r.out } else { &r.err }, 3);
        return Err(if t.is_empty() { format!("git could not run (exit {})", r.code_str()) } else { t });
    }
    Ok(res)
}

pub async fn scan_repos(project: &Value, host: Option<&Value>) -> Result<Value, String> {
    check_project(project)?;
    let lw = local_windows(project);
    let roots = search_roots(project, host, lw);
    let d = get(get(project, "git"), "depth");
    let depth = if truthy(d) { d.clone() } else { json!(3) };
    if lw {
        let paths: BTreeSet<String> = roots.iter().flat_map(|r| walk_local(r, &depth)).collect();
        let mut out = vec![];
        for p in paths {
            let r = exec_git(&p, &strings(&["status", "--porcelain=v2", "--branch"]), 20_000).await;
            if r.code == 127 {
                return Err(r.err);
            }
            let lines: Vec<&str> = r.out.split('\n').filter(|l| !l.is_empty()).collect();
            let mut sum: Vec<String> = lines.iter().filter(|l| l.starts_with('#')).map(|l| l.to_string()).collect();
            sum.push(format!("changes {}", lines.iter().filter(|l| !l.starts_with('#')).count()));
            let mut m = Map::new();
            m.insert("path".into(), json!(p));
            m.insert("name".into(), json!(base_name(&p)));
            m.extend(parse_summary(&sum));
            if r.code != 0 {
                m.insert("error".into(), json!(err_text(Some(&r), "git status")));
            }
            out.push(Value::Object(m));
        }
        return Ok(json!({"roots": roots, "repos": out}));
    }
    let spec = build_remote_exec(project, host, &posix_sh(&scan_script(&roots, &depth)))?;
    let r = run_spec(&spec, 60_000).await?;
    if r.code != Some(0) && !r.out.contains(MARK) {
        let t = last_lines(&r.err, 3);
        return Err(if t.is_empty() { format!("Repository search failed (exit {})", r.code_str()) } else { t });
    }
    Ok(json!({"roots": roots, "repos": parse_scan(&r.out)}))
}

/// Value of an optional destructured key: None when missing (JS default applies), explicit null stays.
fn opt<'a>(o: &'a Value, key: &str) -> Option<&'a Value> {
    o.as_object().and_then(|m| m.get(key))
}

fn arr(v: &Value) -> &[Value] {
    v.as_array().map(Vec::as_slice).unwrap_or(&[])
}

fn uniq(v: impl IntoIterator<Item = String>) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    for x in v {
        if !out.contains(&x) {
            out.push(x);
        }
    }
    out
}

fn truthy_str(v: &Value) -> Option<String> {
    truthy(v).then(|| js_string(v))
}

fn ok_out(res: &[Option<R>]) -> Value {
    let lines: Vec<String> =
        res.iter().flatten().map(|r| format!("{}{}", r.err, r.out).trim().to_string()).filter(|s| !s.is_empty()).collect();
    json!({"ok": true, "output": lines.join("\n")})
}

impl Git {
    pub fn reset(&self, project_id: &str) {
        self.scans.lock().unwrap().remove(project_id);
    }

    fn ctx(core: &Arc<Core>, project_id: &str) -> Result<(Value, Option<Value>), String> {
        let st = core.store();
        let project = st.get_project(project_id).cloned().ok_or("Unknown project")?;
        if !truthy(get(get(&project, "git"), "enabled")) {
            return Err("Git is not enabled for this project".into());
        }
        let hid = get(&project, "hostId");
        let host = if truthy(hid) { st.get_host(&js_string(hid)).cloned() } else { None };
        Ok((project, host))
    }

    fn repo(repo: &Value) -> Result<String, String> {
        match repo {
            Value::String(r) if !r.is_empty() && !r.starts_with('-') => Ok(r.clone()),
            _ => Err("Invalid repository path".into()),
        }
    }

    fn busy_key(project_id: &str, repo: &Value) -> String {
        format!("{project_id}\n{}", js_string(repo))
    }

    fn lock_busy(&self, key: String, name: String) -> Result<BusyGuard<'_>, String> {
        let mut b = self.busy.lock().unwrap();
        if let Some(cur) = b.get(&key) {
            return Err(format!("Please wait: {cur} is still running"));
        }
        b.insert(key.clone(), name);
        Ok(BusyGuard { git: self, key })
    }

    pub async fn repos(&self, core: &Arc<Core>, project_id: &str, force: bool) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, project_id)?;
        let fut = {
            let mut scans = self.scans.lock().unwrap();
            if let Some(c) = scans.get(project_id) {
                if let Some(r) = &c.result {
                    if !force && now_ms() - c.at < SCAN_TTL_MS {
                        return Ok(r.clone());
                    }
                }
                if let Some((_, p)) = &c.pending {
                    p.clone()
                } else {
                    self.start_scan(&mut scans, project_id, project, host)
                }
            } else {
                self.start_scan(&mut scans, project_id, project, host)
            }
        };
        fut.await
    }

    fn start_scan(&self, scans: &mut HashMap<String, Scan>, pid: &str, project: Value, host: Option<Value>) -> ScanFut {
        let gen = self.gen.fetch_add(1, Ordering::Relaxed) + 1;
        let map = self.scans.clone();
        let id = pid.to_string();
        // runs to the end even when every caller went away (like a promise)
        let task = tokio::spawn(async move {
            let r = scan_repos(&project, host.as_ref()).await;
            let mut m = map.lock().unwrap();
            match &r {
                Ok(v) => {
                    m.insert(id, Scan { at: now_ms(), result: Some(v.clone()), pending: None });
                }
                Err(_) => {
                    if let Some(x) = m.get_mut(&id) {
                        if x.pending.as_ref().map(|p| p.0) == Some(gen) {
                            x.pending = None;
                        }
                    }
                }
            }
            r
        });
        let fut: ScanFut = async move { task.await.map_err(|e| e.to_string())? }.boxed().shared();
        scans.entry(pid.to_string()).or_default().pending = Some((gen, fut.clone()));
        fut
    }

    /// Status, branches, history, remote, stashes and in-progress operation of one repository.
    pub async fn state(&self, core: &Arc<Core>, project_id: &str, repo: &Value) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, project_id)?;
        let rp = Self::repo(repo)?;
        let cmds = vec![
            strings(&["status", "--porcelain=v2", "--branch", "-z", "--untracked-files=all"]),
            vec!["for-each-ref".into(), format!("--format={BRANCH_FMT}"), "--sort=-committerdate".into(), "refs/heads".into(), "refs/remotes".into()],
            vec!["log".into(), format!("-n{LOG_LIMIT}"), format!("--format={LOG_FMT}"), "HEAD".into(), "--".into()],
            strings(&["rev-list", "@{upstream}..HEAD", "--"]),
            strings(&["remote", "-v"]),
            strings(&["stash", "list", "--format=%gd%x1f%h%x1f%at%x1f%s"]),
            strings(&["rev-parse", "-q", "--verify", "MERGE_HEAD"]),
            strings(&["rev-parse", "-q", "--verify", "REBASE_HEAD"]),
            strings(&["rev-parse", "-q", "--verify", "CHERRY_PICK_HEAD"]),
        ];
        let res = run_git(&project, host.as_ref(), &rp, &cmds, 30_000, false).await?;
        let ok = |i: usize| res.get(i).and_then(|r| r.as_ref()).filter(|r| r.code == 0);
        let st = match ok(0) {
            Some(r) => r,
            None => return Err(err_text(res[0].as_ref(), "git status")),
        };
        let status = parse_status(&st.out);
        let branch = &status["branch"];
        static REMOTE: std::sync::LazyLock<regex::Regex> =
            std::sync::LazyLock::new(|| regex::Regex::new(r"^(\S+)\s+(\S+)\s+\(fetch\)").unwrap());
        let mut remotes = vec![];
        for l in ok(4).map(|r| r.out.as_str()).unwrap_or("").split('\n') {
            if let Some(c) = REMOTE.captures(l) {
                remotes.push(json!({"name": &c[1], "url": &c[2]}));
            }
        }
        let primary = remotes.iter().find(|r| r["name"] == "origin").or(remotes.first());
        let web = match primary.and_then(|r| parse_remote_web(s(r, "url"))) {
            None => Value::Null,
            Some(w) => {
                let head = s(branch, "head");
                let on_branch = !head.is_empty() && !truthy(get(branch, "detached"));
                json!({
                    "provider": w.provider,
                    "label": w.label,
                    "prLabel": w.pr_label,
                    "repoUrl": w.repo_url,
                    "branchUrl": if on_branch { w.branch_url(head) } else { w.repo_url.clone() },
                    "newPrUrl": if on_branch { w.new_pr_url(head) } else { String::new() },
                    "commitBase": w.commit_url(""),
                })
            }
        };
        let stash_list: Vec<Value> = ok(5)
            .map(|r| r.out.as_str())
            .unwrap_or("")
            .split('\n')
            .filter(|l| !l.is_empty())
            .map(|line| {
                let f: Vec<&str> = line.split(US).collect();
                let msg = f.get(3..).map(|m| m.join(&US.to_string())).unwrap_or_default();
                let mut m = Map::new();
                m.insert("ref".into(), json!(f[0]));
                if let Some(h) = f.get(1) {
                    m.insert("hash".into(), json!(h));
                }
                let d = jsnum(f.get(2).copied()) * 1000.0;
                m.insert("date".into(), if d.is_nan() || d == 0.0 { json!(0) } else { num(d) });
                m.insert("message".into(), json!(if msg.is_empty() { f[0].to_string() } else { msg }));
                Value::Object(m)
            })
            .collect();
        let in_progress = if ok(7).is_some() {
            "rebase"
        } else if ok(6).is_some() {
            "merge"
        } else if ok(8).is_some() {
            "cherry-pick"
        } else {
            ""
        };
        let unpushed = match ok(3) {
            Some(r) => json!(r.out.split('\n').filter(|l| !l.is_empty()).collect::<Vec<_>>()),
            None => Value::Null,
        };
        Ok(json!({
            "repo": repo,
            "branch": branch,
            "files": status["files"],
            "branches": ok(1).map(|r| parse_branches(&r.out)).unwrap_or_else(|| json!({"local": [], "remote": []})),
            "log": ok(2).map(|r| parse_log(&r.out)).unwrap_or_default(),
            "unpushed": unpushed,
            "remotes": remotes,
            "web": web,
            "stashes": stash_list.len(),
            "stashList": stash_list,
            "inProgress": in_progress,
            "at": now_ms(),
        }))
    }

    /// Diff of a changed file against HEAD (staged and unstaged together, like GitHub Desktop).
    pub async fn diff(&self, core: &Arc<Core>, project_id: &str, repo: &Value, file: &Value) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, project_id)?;
        let path = get(file, "path");
        if !truthy(path) {
            return Err("No file".into());
        }
        let path = js_string(path);
        let untracked = get(file, "status") == "new" && get(file, "x") == "?";
        let mut cmd = strings(&["--no-pager", "diff", "--no-color", "--no-ext-diff"]);
        if untracked {
            let null = if local_windows(&project) { "NUL" } else { "/dev/null" };
            cmd.extend(strings(&["--no-index", "--", null]));
            cmd.push(path);
        } else if truthy(get(file, "initial")) {
            cmd.extend(strings(&["-M", "--cached", "--"]));
            cmd.push(path);
        } else {
            cmd.extend(strings(&["-M", "HEAD", "--"]));
            cmd.extend(truthy_str(get(file, "orig")));
            cmd.push(path);
        }
        let res = run_git(&project, host.as_ref(), &Self::repo(repo)?, &[cmd], 30_000, false).await?;
        // diff --no-index exits 1 when there are differences
        match res[0].as_ref() {
            Some(r) if r.code <= 1 => Ok(cut_diff(&r.out)),
            r => Err(err_text(r, "git diff")),
        }
    }

    pub async fn commit_info(&self, core: &Arc<Core>, project_id: &str, repo: &Value, hash: &Value) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, project_id)?;
        if bad_hash(hash) {
            return Err("Invalid commit".into());
        }
        let h = js_string(hash);
        let cmds = vec![
            strings(&["show", "-s", "--format=%H%x1f%an%x1f%ae%x1f%at%x1f%P%x1f%D%x1f%B", &h, "--"]),
            strings(&["log", "-1", "-m", "--first-parent", "--format=", "--name-status", "-z", "-M", &h, "--"]),
        ];
        let res = run_git(&project, host.as_ref(), &Self::repo(repo)?, &cmds, 30_000, false).await?;
        let info = match res[0].as_ref() {
            Some(r) if r.code == 0 => r,
            r => return Err(err_text(r, "git show")),
        };
        let f: Vec<&str> = info.out.split(US).collect();
        let at = |i: usize| f.get(i).copied();
        let message = f.get(6..).map(|b| b.join(&US.to_string())).unwrap_or_default();
        let message = message.trim_end();
        let (subject, body) = match message.find('\n') {
            None => (message, ""),
            Some(n) => (&message[..n], message[n + 1..].trim()),
        };
        let mut m = Map::new();
        for (k, i) in [("hash", 0), ("author", 1), ("email", 2)] {
            if let Some(v) = at(i) {
                m.insert(k.into(), json!(v));
            }
        }
        let d = jsnum(at(3)) * 1000.0;
        m.insert("date".into(), if d.is_nan() || d == 0.0 { json!(0) } else { num(d) });
        let list = |v: Option<&str>, sep: &str| -> Value {
            match v {
                Some(x) if !x.is_empty() => json!(x.split(sep).filter(|p| sep == " " || !p.is_empty()).collect::<Vec<_>>()),
                _ => json!([]),
            }
        };
        m.insert("parents".into(), list(at(4), " "));
        m.insert("refs".into(), list(at(5), ", "));
        m.insert("subject".into(), json!(subject));
        m.insert("body".into(), json!(body));
        let files = match res.get(1).and_then(|r| r.as_ref()) {
            Some(r) if r.code == 0 => parse_name_status(&r.out),
            _ => vec![],
        };
        m.insert("files".into(), json!(files));
        Ok(Value::Object(m))
    }

    pub async fn commit_diff(
        &self,
        core: &Arc<Core>,
        project_id: &str,
        repo: &Value,
        hash: &Value,
        file: &Value,
    ) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, project_id)?;
        if bad_hash(hash) {
            return Err("Invalid commit".into());
        }
        let mut cmd = strings(&["--no-pager", "log", "-1", "-m", "--first-parent", "--format=", "-p", "-M", "--no-color", "--no-ext-diff"]);
        cmd.push(js_string(hash));
        cmd.push("--".into());
        cmd.extend(truthy_str(get(file, "orig")));
        cmd.push(tpl(file.get("path")));
        let res = run_git(&project, host.as_ref(), &Self::repo(repo)?, &[cmd], 30_000, false).await?;
        match res[0].as_ref() {
            Some(r) if r.code == 0 => Ok(cut_diff(&r.out)),
            r => Err(err_text(r, "git log")),
        }
    }

    // ---------- actions ----------

    async fn action(
        &self,
        core: &Arc<Core>,
        project_id: &str,
        repo: &Value,
        name: &str,
        cmds: Vec<Vec<String>>,
        timeout_ms: u64,
    ) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, project_id)?;
        let _busy = self.lock_busy(Self::busy_key(project_id, repo), name.into())?;
        let res = run_git(&project, host.as_ref(), &Self::repo(repo)?, &cmds, timeout_ms, true).await?;
        if let Some(r) = res.iter().find(|r| r.as_ref().is_none_or(|r| r.code != 0)) {
            return Err(err_text(r.as_ref(), name));
        }
        self.reset(project_id);
        Ok(ok_out(&res))
    }

    /// files: [{path, orig}]; all = every changed file is selected (commit without pathspec).
    pub async fn commit(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let summary = str_or_empty(get(a, "summary")).trim().to_string();
        let desc = str_or_empty(get(a, "description")).trim().to_string();
        let msg = if desc.is_empty() { summary.clone() } else { format!("{summary}\n\n{desc}") };
        if summary.is_empty() {
            return Err("A commit summary is needed".into());
        }
        let files = arr(get(a, "files"));
        let all = truthy(get(a, "all"));
        let amend = truthy(get(a, "amend"));
        let paths = uniq(files.iter().flat_map(|f| [truthy_str(get(f, "orig")), truthy_str(get(f, "path"))]).flatten());
        if !all && paths.is_empty() && !amend {
            return Err("No files selected".into());
        }
        let mut commit = strings(&["commit", "-q"]);
        if amend {
            commit.push("--amend".into());
        }
        commit.extend(["-m".into(), msg]);
        let cmds = if all || paths.is_empty() {
            vec![strings(&["add", "-A"]), commit]
        } else {
            // the old name of a staged rename is gone from the index: only the new names are added, both are committed
            let mut add = strings(&["add", "-A", "--"]);
            add.extend(uniq(files.iter().map(|f| tpl(f.get("path")))));
            commit.push("--".into());
            commit.extend(paths);
            vec![add, commit]
        };
        self.action(core, pid, repo, "Commit", cmds, 120_000).await
    }

    pub async fn push(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let st = self.state(core, pid, repo).await?;
        let b = &st["branch"];
        if truthy(get(b, "detached")) {
            return Err("Not on a branch (detached HEAD)".into());
        }
        let force = truthy(get(a, "force"));
        let mut cmd = if force { strings(&["push", "--force-with-lease"]) } else { strings(&["push"]) };
        if !truthy(get(b, "upstream")) {
            let remotes = arr(&st["remotes"]);
            let remote = remotes.iter().find(|r| r["name"] == "origin").or(remotes.first());
            let Some(r) = remote else { return Err("This repository has no remote to push to".into()) };
            cmd = vec!["push".into(), "-u".into(), s(r, "name").into(), "HEAD".into()];
        }
        self.action(core, pid, repo, if force { "Force push" } else { "Push" }, vec![cmd], 300_000).await
    }

    pub async fn pull(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let (args, label) = match get(a, "mode").as_str() {
            Some("rebase") => (strings(&["pull", "--rebase"]), "Pull (rebase)"),
            Some("merge") => (strings(&["pull", "--no-rebase"]), "Pull (merge)"),
            _ => (strings(&["pull", "--ff-only"]), "Pull"),
        };
        self.action(core, pid, repo, label, vec![args], 300_000).await
    }

    pub async fn fetch(&self, core: &Arc<Core>, pid: &str, repo: &Value) -> Result<Value, String> {
        self.action(core, pid, repo, "Fetch", vec![strings(&["fetch", "--all", "--prune"])], 300_000).await
    }

    /// Throws away local changes of the given files (untracked and newly added files are deleted).
    pub async fn discard(&self, core: &Arc<Core>, pid: &str, repo: &Value, files: &Value, a: &Value) -> Result<Value, String> {
        let initial = truthy(get(a, "initial"));
        let list: Vec<&Value> =
            arr(files).iter().filter(|f| truthy(f) && truthy(get(f, "path")) && get(f, "status") != "conflict").collect();
        if list.is_empty() {
            return Err("Nothing to discard".into());
        }
        let path = |f: &Value| js_string(get(f, "path"));
        let x = |f: &Value| get(f, "x").clone();
        let st = |f: &Value| get(f, "status").clone();
        let untracked: Vec<String> = list.iter().filter(|f| x(f) == "?").map(|f| path(f)).collect();
        let added: Vec<String> = list
            .iter()
            .filter(|f| x(f) == "A" || st(f) == "renamed" || st(f) == "copied" || (initial && x(f) != "?"))
            .map(|f| path(f))
            .collect();
        let restore: Vec<String> = if initial {
            vec![]
        } else {
            uniq(
                list.iter()
                    .filter(|f| x(f) != "?" && x(f) != "A")
                    .filter_map(|f| {
                        if st(f) == "renamed" {
                            truthy_str(get(f, "orig"))
                        } else if st(f) == "copied" {
                            None
                        } else {
                            Some(path(f))
                        }
                    }),
            )
        };
        let mut cmds = vec![];
        let with = |base: &[&str], v: Vec<String>| {
            let mut c = strings(base);
            c.extend(v);
            c
        };
        if !added.is_empty() {
            cmds.push(with(&["rm", "-q", "-f", "-r", "--"], added));
        }
        if !restore.is_empty() {
            cmds.push(with(&["checkout", "-q", "HEAD", "--"], restore));
        }
        if !untracked.is_empty() {
            cmds.push(with(&["clean", "-f", "-q", "--"], untracked));
        }
        self.action(core, pid, repo, "Discard", cmds, 120_000).await
    }

    /// Switches to a local branch, or creates a tracking branch for a remote one.
    pub async fn checkout(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let name = get(a, "name");
        if bad_ref(name) {
            return Err("Invalid branch name".into());
        }
        let name = js_string(name);
        if !truthy(get(a, "remote")) {
            return self.action(core, pid, repo, "Checkout", vec![strings(&["checkout", "-q", &name, "--"])], 120_000).await;
        }
        let local = name.split('/').skip(1).collect::<Vec<_>>().join("/");
        let st = self.state(core, pid, repo).await?;
        if arr(&st["branches"]["local"]).iter().any(|b| b["name"] == local.as_str()) {
            return self.action(core, pid, repo, "Checkout", vec![strings(&["checkout", "-q", &local, "--"])], 120_000).await;
        }
        self.action(core, pid, repo, "Checkout", vec![strings(&["checkout", "-q", "-b", &local, "--track", &name])], 120_000).await
    }

    async fn branch_cmd(&self, core: &Arc<Core>, pid: &str, repo: &Value, name: &Value, label: &str, base: &[&str]) -> Result<Value, String> {
        if bad_ref(name) {
            return Err("Invalid branch name".into());
        }
        let mut c = strings(base);
        c.push(js_string(name));
        self.action(core, pid, repo, label, vec![c], 120_000).await
    }

    pub async fn create_branch(&self, core: &Arc<Core>, pid: &str, repo: &Value, name: &Value) -> Result<Value, String> {
        self.branch_cmd(core, pid, repo, name, "New branch", &["checkout", "-q", "-b"]).await
    }

    pub async fn delete_branch(&self, core: &Arc<Core>, pid: &str, repo: &Value, name: &Value, a: &Value) -> Result<Value, String> {
        let flag = if truthy(get(a, "force")) { "-D" } else { "-d" };
        self.branch_cmd(core, pid, repo, name, "Delete branch", &["branch", flag]).await
    }

    pub async fn merge_branch(&self, core: &Arc<Core>, pid: &str, repo: &Value, name: &Value) -> Result<Value, String> {
        self.branch_cmd(core, pid, repo, name, "Merge", &["merge"]).await
    }

    pub async fn rebase_branch(&self, core: &Arc<Core>, pid: &str, repo: &Value, name: &Value) -> Result<Value, String> {
        self.branch_cmd(core, pid, repo, name, "Rebase", &["rebase"]).await
    }

    pub async fn rename_branch(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let (o, n) = (get(a, "oldName"), get(a, "newName"));
        if bad_ref(o) || bad_ref(n) {
            return Err("Invalid branch name".into());
        }
        let cmd = vec!["branch".into(), "-m".into(), js_string(o), js_string(n)];
        self.action(core, pid, repo, "Rename branch", vec![cmd], 120_000).await
    }

    pub async fn stash_push(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let mut args = strings(&["stash", "push"]);
        if opt(a, "includeUntracked").is_none_or(truthy) {
            args.push("-u".into());
        }
        let msg = str_or_empty(get(a, "message")).trim().to_string();
        if !msg.is_empty() {
            args.extend(["-m".into(), msg]);
        }
        self.action(core, pid, repo, "Stash", vec![args], 120_000).await
    }

    fn stash_ref(v: Option<&Value>) -> Result<String, String> {
        let r = v.cloned().unwrap_or_else(|| json!("stash@{0}"));
        if bad_stash_ref(&r) {
            return Err("Invalid stash reference".into());
        }
        Ok(js_string(&r))
    }

    pub async fn stash_apply(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let r = Self::stash_ref(opt(a, "ref"))?;
        let pop = truthy(get(a, "pop"));
        let cmd = vec!["stash".into(), if pop { "pop" } else { "apply" }.into(), r];
        self.action(core, pid, repo, if pop { "Pop stash" } else { "Apply stash" }, vec![cmd], 120_000).await
    }

    pub async fn stash_drop(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let r = Self::stash_ref(opt(a, "ref"))?;
        self.action(core, pid, repo, "Drop stash", vec![vec!["stash".into(), "drop".into(), r]], 120_000).await
    }

    /// `ref` = None when not given (default `stash@{0}`).
    pub async fn stash_show(&self, core: &Arc<Core>, pid: &str, repo: &Value, r: Option<&Value>) -> Result<Value, String> {
        let r = Self::stash_ref(r)?;
        let (project, host) = Self::ctx(core, pid)?;
        let cmd = vec!["--no-pager".into(), "stash".into(), "show".into(), "-p".into(), "--include-untracked".into(), "--no-color".into(), r];
        let res = run_git(&project, host.as_ref(), &Self::repo(repo)?, &[cmd], 30_000, false).await?;
        match res[0].as_ref() {
            Some(r) if r.code == 0 => Ok(cut_diff(&r.out)),
            r => Err(err_text(r, "git stash show")),
        }
    }

    pub async fn resolve_conflict(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let file = match get(a, "file") {
            Value::String(f) if !f.is_empty() => f.clone(),
            _ => return Err("No file".into()),
        };
        let add = vec!["add".into(), "--".into(), file.clone()];
        let cmds = match get(a, "side").as_str() {
            Some(side @ ("ours" | "theirs")) => vec![vec!["checkout".into(), format!("--{side}"), "--".into(), file], add],
            _ => vec![add],
        };
        self.action(core, pid, repo, "Resolve conflict", cmds, 120_000).await
    }

    fn op(op: &Value) -> Result<String, String> {
        match op.as_str() {
            Some(o @ ("merge" | "rebase" | "cherry-pick")) => Ok(o.into()),
            _ => Err("Unknown operation".into()),
        }
    }

    pub async fn continue_op(&self, core: &Arc<Core>, pid: &str, repo: &Value, op: &Value) -> Result<Value, String> {
        let op = Self::op(op)?;
        // core.editor=true avoids blocking waiting for a commit message editor during --continue.
        let cmd = vec!["-c".into(), "core.editor=true".into(), op.clone(), "--continue".into()];
        self.action(core, pid, repo, &format!("Continue {op}"), vec![cmd], 120_000).await
    }

    pub async fn abort_op(&self, core: &Arc<Core>, pid: &str, repo: &Value, op: &Value) -> Result<Value, String> {
        let op = Self::op(op)?;
        self.action(core, pid, repo, &format!("Abort {op}"), vec![vec![op.clone(), "--abort".into()]], 120_000).await
    }

    /// Optional GitHub CLI (`gh`): code 127 when it is missing.
    async fn run_gh(project: &Value, host: Option<&Value>, repo: &str, args: &[String], timeout_ms: u64) -> Result<R, String> {
        check_project(project)?;
        if local_windows(project) {
            let mut spec = Spec::new("gh", args.to_vec()).with_env(Some(vec![("GH_PROMPT_DISABLED".into(), "1".into())]));
            spec.cwd = Some(repo.into());
            return Ok(exec_file(spec, timeout_ms, "not found").await);
        }
        let a: Vec<String> = args.iter().map(|x| shq(x)).collect();
        let script = format!(
            "cd {} 2>/dev/null || exit 97; command -v gh >/dev/null 2>&1 || exit 127; GH_PROMPT_DISABLED=1 gh {}",
            posix_dir(repo),
            a.join(" ")
        );
        let r = run_spec(&build_remote_exec(project, host, &posix_sh(&script))?, timeout_ms).await?;
        // a signal (code null) never equals 0 / 127, like in JS
        Ok(R { code: r.code.map(i64::from).unwrap_or(-1), out: r.out, err: r.err })
    }

    pub async fn pr_status(&self, core: &Arc<Core>, pid: &str, repo: &Value) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, pid)?;
        let args = strings(&["pr", "view", "--json", "number,title,state,url,isDraft,reviewDecision,statusCheckRollup"]);
        let r = Self::run_gh(&project, host.as_ref(), &Self::repo(repo)?, &args, 15_000).await?;
        if r.code == 127 {
            return Ok(json!({"available": false, "pr": null}));
        }
        if r.code != 0 {
            return Ok(json!({"available": true, "pr": null}));
        }
        let p: Value = match serde_json::from_str(&r.out) {
            Ok(Value::Null) | Err(_) => return Ok(json!({"available": true, "pr": null})),
            Ok(p) => p,
        };
        let mut pr = Map::new();
        if let Some(n) = opt(&p, "number") {
            pr.insert("number".into(), n.clone());
        }
        pr.insert("title".into(), json!(or_str(get(&p, "title"), "")));
        pr.insert("state".into(), json!(or_str(get(&p, "state"), "OPEN")));
        pr.insert("url".into(), json!(or_str(get(&p, "url"), "")));
        pr.insert("isDraft".into(), json!(truthy(get(&p, "isDraft"))));
        pr.insert("reviewDecision".into(), json!(or_str(get(&p, "reviewDecision"), "")));
        pr.insert("checks".into(), summarize_checks(get(&p, "statusCheckRollup")));
        Ok(json!({"available": true, "pr": pr}))
    }

    pub async fn pr_list(&self, core: &Arc<Core>, pid: &str, repo: &Value) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, pid)?;
        let args = strings(&["pr", "list", "--limit", "30", "--json", "number,title,headRefName,author,isDraft,url,updatedAt"]);
        let r = Self::run_gh(&project, host.as_ref(), &Self::repo(repo)?, &args, 15_000).await?;
        if r.code == 127 {
            return Ok(json!({"available": false, "prs": [], "error": "GitHub CLI (gh) is not installed on this machine"}));
        }
        if r.code != 0 {
            let t = if r.err.is_empty() { &r.out } else { &r.err }.trim();
            return Ok(json!({"available": true, "prs": [], "error": utf16_prefix(t, 240)}));
        }
        let list: Value = match serde_json::from_str(&r.out) {
            Ok(v) => v,
            Err(_) => return Ok(json!({"available": true, "prs": []})),
        };
        let mut prs = vec![];
        for p in arr(&list) {
            if p.is_null() {
                return Ok(json!({"available": true, "prs": []}));
            }
            let author = get(p, "author");
            let mut m = Map::new();
            if let Some(n) = opt(p, "number") {
                m.insert("number".into(), n.clone());
            }
            m.insert("title".into(), json!(or_str(get(p, "title"), "")));
            m.insert("branch".into(), json!(or_str(get(p, "headRefName"), "")));
            m.insert("author".into(), json!(or_str(termclaw_core::util::or(get(author, "login"), get(author, "name")), "")));
            m.insert("isDraft".into(), json!(truthy(get(p, "isDraft"))));
            m.insert("url".into(), json!(or_str(get(p, "url"), "")));
            let u = get(p, "updatedAt");
            m.insert("updatedAt".into(), if truthy(u) { date_parse(&js_string(u)) } else { json!(0) });
            prs.push(Value::Object(m));
        }
        Ok(json!({"available": true, "prs": prs}))
    }

    pub async fn pr_checkout(&self, core: &Arc<Core>, pid: &str, repo: &Value, number: &Value) -> Result<Value, String> {
        let n = match number {
            Value::Null => f64::NAN,
            v => js_number(v).unwrap_or(f64::NAN),
        };
        if !(n.is_finite() && n.fract() == 0.0 && n > 0.0) {
            return Err("Invalid pull request number".into());
        }
        let ns = js_string(&num(n));
        let (project, host) = Self::ctx(core, pid)?;
        let _busy = self.lock_busy(Self::busy_key(pid, repo), format!("Checkout PR #{ns}"))?;
        let r = Self::run_gh(&project, host.as_ref(), &Self::repo(repo)?, &strings(&["pr", "checkout", &ns]), 120_000).await?;
        if r.code != 0 {
            let t = if r.err.is_empty() { &r.out } else { &r.err }.trim();
            return Err(if t.is_empty() { format!("gh pr checkout failed ({})", r.code) } else { t.to_string() });
        }
        self.reset(pid);
        Ok(json!({"ok": true, "output": format!("{}{}", r.err, r.out).trim()}))
    }

    /// Last commit back into the changes (only offered for commits that are not pushed).
    pub async fn undo_commit(&self, core: &Arc<Core>, pid: &str, repo: &Value) -> Result<Value, String> {
        let st = self.state(core, pid, repo).await?;
        let Some(head) = arr(&st["log"]).first() else { return Err("There is no commit to undo".into()) };
        if let Some(u) = st["unpushed"].as_array() {
            if !u.contains(&head["hash"]) {
                return Err("The last commit is already pushed; use Revert instead".into());
            }
        }
        let parents = arr(&head["parents"]).len();
        if parents != 1 {
            return Err(if parents > 0 {
                "A merge commit cannot be undone here".into()
            } else {
                "The first commit of a repository cannot be undone here".into()
            });
        }
        self.action(core, pid, repo, "Undo commit", vec![strings(&["reset", "--soft", "-q", "HEAD~1"])], 120_000).await
    }

    pub async fn revert_commit(&self, core: &Arc<Core>, pid: &str, repo: &Value, hash: &Value) -> Result<Value, String> {
        if bad_hash(hash) {
            return Err("Invalid commit".into());
        }
        self.action(core, pid, repo, "Revert", vec![vec!["revert".into(), "--no-edit".into(), js_string(hash)]], 120_000).await
    }

    /// Adds patterns to the repository's .gitignore (skips ones already there); untrack = tracked paths to remove
    /// from the index (the files stay on disk).
    pub async fn ignore(&self, core: &Arc<Core>, pid: &str, repo: &Value, a: &Value) -> Result<Value, String> {
        let (project, host) = Self::ctx(core, pid)?;
        let list: Vec<String> = arr(get(a, "patterns"))
            .iter()
            .map(js_string)
            .filter(|p| !p.is_empty() && !p.contains(['\r', '\n']))
            .collect();
        if list.is_empty() {
            return Err("Nothing to ignore".into());
        }
        let rp = Self::repo(repo)?;
        if local_windows(&project) {
            let file = std::path::Path::new(&rp).join(".gitignore");
            let text = std::fs::read_to_string(&file).unwrap_or_default();
            let have: Vec<&str> = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l)).collect();
            let add: Vec<&String> = list.iter().filter(|p| !have.contains(&p.as_str())).collect();
            if !add.is_empty() {
                use std::io::Write;
                let sep = if !text.is_empty() && !text.ends_with('\n') { "\n" } else { "" };
                let body = format!("{sep}{}\n", add.iter().map(|s| s.as_str()).collect::<Vec<_>>().join("\n"));
                std::fs::OpenOptions::new()
                    .create(true)
                    .append(true)
                    .open(&file)
                    .and_then(|mut f| f.write_all(body.as_bytes()))
                    .map_err(|e| e.to_string())?;
            }
        } else {
            let mut lines = vec![
                format!("cd {} || exit 97", posix_dir(&rp)),
                "f=.gitignore".to_string(),
                "if [ -s \"$f\" ] && [ -n \"$(tail -c1 \"$f\")\" ]; then echo >> \"$f\"; fi".to_string(),
            ];
            for p in &list {
                lines.push(format!("grep -qxF -- {} \"$f\" 2>/dev/null || printf '%s\\n' {} >> \"$f\"", shq(p), shq(p)));
            }
            let r = run_spec(&build_remote_exec(&project, host.as_ref(), &posix_sh(&lines.join("\n")))?, 30_000).await?;
            if r.code == Some(97) {
                return Err(format!("Repository folder not found: {rp}"));
            }
            if r.code != Some(0) {
                let t = r.err.trim();
                return Err(if t.is_empty() { format!("Could not write .gitignore (exit {})", r.code_str()) } else { t.into() });
            }
        }
        let untrack = arr(get(a, "untrack"));
        if !untrack.is_empty() {
            let mut cmd = strings(&["rm", "--cached", "-q", "-r", "--"]);
            cmd.extend(untrack.iter().map(js_string));
            return self.action(core, pid, repo, "Untrack", vec![cmd], 120_000).await;
        }
        self.reset(pid);
        Ok(json!({"ok": true, "output": ""}))
    }
}

/// `v || dflt` for a string field.
fn or_str(v: &Value, dflt: &str) -> String {
    if truthy(v) {
        js_string(v)
    } else {
        dflt.into()
    }
}

/// `s.slice(0, n)` in UTF-16 code units.
fn utf16_prefix(s: &str, n: usize) -> String {
    let mut units = 0;
    let mut out = String::new();
    for c in s.chars() {
        units += c.len_utf16();
        if units > n {
            break;
        }
        out.push(c);
    }
    out
}

/// `Date.parse` for the ISO dates gh prints (NaN → null).
fn date_parse(s: &str) -> Value {
    match chrono::DateTime::parse_from_rfc3339(s) {
        Ok(d) => json!(d.timestamp_millis()),
        Err(_) => Value::Null,
    }
}

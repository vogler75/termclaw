//! Port of coding-agents/skills.js. Skills repository: a local folder with one sub-folder per skill
//! (`<name>/SKILL.md` + optional files). It can be a plain folder or a git clone; the app scans it and
//! deploys selected skills to agents. Git sources are downloaded into `<dir>/.sources/<slug>`.
use crate::base::js_regex;
use crate::target::capture;
use base64::Engine;
use regex::Regex;
use serde_json::{json, Value};
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use termclaw_core::util::s;

pub const MAX_FILES: usize = 200;
pub const MAX_BYTES: usize = 2 * 1024 * 1024;

fn name_re() -> &'static Regex {
    static R: OnceLock<Regex> = OnceLock::new();
    R.get_or_init(|| Regex::new(r"(?i)^[a-z0-9][a-z0-9._-]{0,63}$").unwrap())
}

/// A valid skill folder name (letters, digits, dot, dash, underscore; up to 64 characters).
pub fn valid_skill_name(name: &str) -> bool {
    name_re().is_match(name)
}

/// Description fallback for a SKILL.md without frontmatter: its first plain paragraph.
pub fn first_paragraph(text: &str) -> String {
    static FM: OnceLock<Regex> = OnceLock::new();
    static SPLIT: OnceLock<Regex> = OnceLock::new();
    static WS: OnceLock<Regex> = OnceLock::new();
    let body = FM.get_or_init(|| Regex::new(r"^---\r?\n[\s\S]*?\r?\n---\r?\n?").unwrap()).replace(text, "");
    let ws = WS.get_or_init(|| Regex::new(r"\s+").unwrap());
    for block in SPLIT.get_or_init(|| Regex::new(r"\r?\n\s*\r?\n").unwrap()).split(&body) {
        let t = block.trim();
        if !(t.is_empty() || t.starts_with('#') || t.starts_with("```") || t.starts_with(['-', '*', '>', '|'])) {
            return ws.replace_all(t, " ").chars().take(200).collect();
        }
    }
    String::new()
}

/// `key: value` pairs of the YAML frontmatter (flat, quotes stripped).
pub fn frontmatter(text: &str) -> serde_json::Map<String, Value> {
    static FM: OnceLock<Regex> = OnceLock::new();
    static KV: OnceLock<Regex> = OnceLock::new();
    let mut out = serde_json::Map::new();
    let Some(m) = FM.get_or_init(|| Regex::new(r"^---\r?\n([\s\S]*?)\r?\n---").unwrap()).captures(text) else {
        return out;
    };
    let kv = KV.get_or_init(|| Regex::new(r"^([A-Za-z0-9_-]+):\s*(.*)$").unwrap());
    for line in m[1].split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if let Some(c) = kv.captures(line) {
            let mut v = &c[2];
            v = v.strip_prefix(['"', '\'']).unwrap_or(v);
            v = v.strip_suffix(['"', '\'']).unwrap_or(v);
            out.insert(c[1].to_string(), json!(v.trim()));
        }
    }
    out
}

fn sorted_entries(dir: &Path) -> std::io::Result<Vec<fs::DirEntry>> {
    let mut v: Vec<fs::DirEntry> = fs::read_dir(dir)?.filter_map(Result::ok).collect();
    v.sort_by_key(|e| e.file_name());
    Ok(v)
}

fn list_files(dir: &Path) -> Result<Vec<String>, String> {
    fn walk(root: &Path, d: &Path, rel: &str, out: &mut Vec<String>) -> Result<(), String> {
        for e in sorted_entries(d).map_err(|e| e.to_string())? {
            let name = e.file_name().to_string_lossy().into_owned();
            if name == ".git" || name == "node_modules" {
                continue;
            }
            let r = if rel.is_empty() { name.clone() } else { format!("{rel}/{name}") };
            let ft = e.file_type().map_err(|e| e.to_string())?;
            if ft.is_dir() {
                walk(root, &e.path(), &r, out)?;
            } else if ft.is_file() {
                out.push(r);
            }
            if out.len() > MAX_FILES {
                return Err(format!("too many files in skill folder {}", root.display()));
            }
        }
        Ok(())
    }
    let mut out = vec![];
    walk(dir, dir, "", &mut out)?;
    Ok(out)
}

/// A skill found in the repository or in a downloaded Git source.
#[derive(Clone, Debug)]
pub struct Skill {
    pub name: String,
    pub title: String,
    pub description: String,
    pub path: PathBuf,
    /// Name of the Git source, None for the user's own skills.
    pub source: Option<String>,
    pub files: Vec<String>,
    pub error: Option<String>,
}

impl Skill {
    pub fn to_json(&self) -> Value {
        let mut v = json!({
            "name": self.name, "title": self.title, "description": self.description,
            "path": self.path.to_string_lossy(), "source": self.source, "files": self.files,
        });
        if let Some(e) = &self.error {
            v["error"] = json!(e);
        }
        v
    }
}

/// One file of a skill for deployment (content as base64).
#[derive(Clone, Debug)]
pub struct SkillFile {
    pub rel: String,
    pub content: String,
}

fn locale_cmp(a: &str, b: &str) -> Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| a.cmp(b))
}

pub struct SkillsRepo {
    pub dir: PathBuf,
    /// Git sources `[{id, name, url, ref, path}]`.
    pub sources: Vec<Value>,
}

impl SkillsRepo {
    pub fn new(dir: impl Into<PathBuf>, sources: Vec<Value>) -> SkillsRepo {
        SkillsRepo { dir: dir.into(), sources }
    }

    pub fn ensure(&self) {
        let _ = fs::create_dir_all(&self.dir);
    }

    /// Local folder of a Git source (inside the repository, hidden from the plain skill scan).
    pub fn source_dir(&self, source: &Value) -> PathBuf {
        self.dir.join(".sources").join(source_slug(source))
    }

    fn item(&self, dir: &Path, name: &str, source: Option<&Value>) -> Skill {
        let text = fs::read(dir.join("SKILL.md")).map(|b| String::from_utf8_lossy(&b).into_owned()).unwrap_or_default();
        let fm = frontmatter(&text);
        let fm_s = |k: &str| fm.get(k).and_then(Value::as_str).filter(|x| !x.is_empty()).map(str::to_string);
        let mut item = Skill {
            name: name.into(),
            title: fm_s("name").unwrap_or_else(|| name.into()),
            description: fm_s("description").unwrap_or_else(|| first_paragraph(&text)),
            path: dir.to_path_buf(),
            source: source.map(|s| s["name"].as_str().unwrap_or("").to_string()),
            files: vec![],
            error: None,
        };
        match list_files(dir) {
            Ok(f) => {
                item.files = f;
                if !valid_skill_name(name) {
                    item.error = Some("folder name must be letters, digits, dot, dash or underscore".into());
                }
            }
            Err(e) => item.error = Some(e),
        }
        item
    }

    /// Skills found in the repository and in the downloaded Git sources. A name already taken is
    /// marked as a conflict.
    pub fn list(&self) -> Vec<Skill> {
        self.ensure();
        let mut out = vec![];
        for e in sorted_entries(&self.dir).unwrap_or_default() {
            let name = e.file_name().to_string_lossy().into_owned();
            if !e.file_type().is_ok_and(|t| t.is_dir()) || name.starts_with('.') {
                continue;
            }
            let dir = e.path();
            if dir.join("SKILL.md").exists() {
                out.push(self.item(&dir, &name, None));
            }
        }
        let mut taken: Vec<(String, String)> = out.iter().map(|s| (s.name.clone(), "your skills".to_string())).collect();
        for src in &self.sources {
            let root = self.source_dir(src).join(s(src, "path"));
            if !root.exists() {
                continue;
            }
            for dir in find_skill_dirs(&root) {
                let base = dir.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                let mut item = self.item(&dir, &base, Some(src));
                if let Some((_, by)) = taken.iter().find(|(n, _)| *n == item.name) {
                    item.error = Some(format!("name already used by {by}; not deployed"));
                } else {
                    taken.push((item.name.clone(), format!("source {}", s(src, "name"))));
                }
                out.push(item);
            }
        }
        out.sort_by(|a, b| {
            locale_cmp(a.source.as_deref().unwrap_or(""), b.source.as_deref().unwrap_or("")).then_with(|| locale_cmp(&a.name, &b.name))
        });
        out
    }

    /// Files of a skill for deployment.
    pub fn load(&self, name: &str) -> Result<Vec<SkillFile>, String> {
        if !valid_skill_name(name) {
            return Err(format!("invalid skill name {name}"));
        }
        let found = self.list().into_iter().find(|s| s.name == name && s.error.is_none());
        let dir = found.map(|f| f.path).unwrap_or_else(|| self.dir.join(name));
        if !dir.join("SKILL.md").exists() {
            return Err(format!("skill {name} not found in {}", self.dir.display()));
        }
        let mut total = 0;
        let mut out = vec![];
        for rel in list_files(&dir)? {
            let buf = fs::read(dir.join(&rel)).map_err(|e| e.to_string())?;
            total += buf.len();
            if total > MAX_BYTES {
                return Err(format!("skill {name} is larger than 2 MB"));
            }
            out.push(SkillFile { rel, content: base64::engine::general_purpose::STANDARD.encode(buf) });
        }
        Ok(out)
    }

    /// Creates a new skill folder with a SKILL.md template and returns the path of SKILL.md.
    pub fn create(&self, name: &str, description: &str) -> Result<PathBuf, String> {
        if !valid_skill_name(name) {
            return Err("Skill name: letters, digits, dot, dash or underscore".into());
        }
        let dir = self.dir.join(name);
        if dir.exists() {
            return Err("A skill with this name already exists".into());
        }
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let d = if description.is_empty() { "Describe when the agent should use this skill." } else { description };
        let md = format!("---\nname: {name}\ndescription: {d}\n---\n\n# {name}\n\nInstructions for the agent.\n");
        let f = dir.join("SKILL.md");
        fs::write(&f, md).map_err(|e| e.to_string())?;
        Ok(f)
    }

    /// Copy skill folders from another folder (a single skill or a folder of skills) into the repository.
    pub fn import_from(&self, src: &Path) -> Result<Vec<String>, String> {
        let mut imported = vec![];
        if src.join("SKILL.md").exists() {
            let name = src.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            copy_dir(src, &self.dir.join(&name)).map_err(|e| e.to_string())?;
            imported.push(name);
        } else {
            for e in sorted_entries(src).map_err(|e| e.to_string())? {
                let name = e.file_name().to_string_lossy().into_owned();
                if e.file_type().is_ok_and(|t| t.is_dir()) && e.path().join("SKILL.md").exists() {
                    copy_dir(&e.path(), &self.dir.join(&name)).map_err(|e| e.to_string())?;
                    imported.push(name);
                }
            }
        }
        if imported.is_empty() {
            return Err("No SKILL.md found in the selected folder".into());
        }
        Ok(imported)
    }

    /// Downloads a Git source (clone) or brings it to the latest state of its branch/tag (fetch + reset).
    /// git runs without a shell and without terminal prompts; credentials come from the user's git setup.
    /// Returns `{commit, skills, conflicts, log}`.
    pub async fn sync_source(&self, source: &Value) -> Result<Value, String> {
        let dir = self.source_dir(source);
        let url = s(source, "url");
        let r#ref = s(source, "ref");
        let mut log: Vec<String> = vec![];
        if let Some(parent) = dir.parent() {
            fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        if !dir.join(".git").exists() {
            let _ = fs::remove_dir_all(&dir);
            let mut args: Vec<String> = vec!["clone".into(), "--depth".into(), "1".into()];
            if !r#ref.is_empty() {
                args.extend(["--branch".into(), r#ref.into()]);
            }
            args.extend(["--".into(), url.into(), dir.to_string_lossy().into_owned()]);
            let (code, out) = run_git(&args, &self.dir).await;
            log.extend([format!("$ git {}", args.join(" ")), out.trim().to_string()]);
            if code != 0 {
                return Err(git_error(&out, url));
            }
        } else {
            let args: Vec<String> =
                vec!["fetch".into(), "--depth".into(), "1".into(), "origin".into(), if r#ref.is_empty() { "HEAD" } else { r#ref }.into()];
            let (code, out) = run_git(&args, &dir).await;
            log.extend([format!("$ git {}", args.join(" ")), out.trim().to_string()]);
            if code != 0 {
                return Err(git_error(&out, url));
            }
            let args: Vec<String> = vec!["reset".into(), "--hard".into(), "FETCH_HEAD".into()];
            let (code, out) = run_git(&args, &dir).await;
            log.extend([format!("$ git {}", args.join(" ")), out.trim().to_string()]);
            if code != 0 {
                return Err(out.trim().to_string());
            }
        }
        let (_, head) = run_git(&["log".into(), "-1".into(), "--format=%h %cs %s".into()], &dir).await;
        let name = s(source, "name");
        let skills: Vec<Skill> = self.list().into_iter().filter(|s| s.source.as_deref() == Some(name)).collect();
        Ok(json!({
            "commit": head.trim(),
            "skills": skills.iter().map(|s| s.name.clone()).collect::<Vec<_>>(),
            "conflicts": skills.iter().filter(|s| s.error.is_some()).map(|s| s.name.clone()).collect::<Vec<_>>(),
            "log": log.join("\n").trim(),
        }))
    }

    pub fn remove_source(&self, source: &Value) {
        let _ = fs::remove_dir_all(self.source_dir(source));
    }
}

fn copy_dir(from: &Path, to: &Path) -> std::io::Result<()> {
    fs::create_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let name = e.file_name();
        if name == ".git" || name == "node_modules" {
            continue;
        }
        let (src, dst) = (e.path(), to.join(&name));
        if fs::metadata(&src)?.is_dir() {
            copy_dir(&src, &dst)?;
        } else {
            fs::copy(&src, &dst)?;
        }
    }
    Ok(())
}

// ---------- Git sources ----------

/// Folder name of a source: its name (or id) in lower case with unsafe characters replaced.
pub fn source_slug(source: &Value) -> String {
    static R: OnceLock<Regex> = OnceLock::new();
    let base = [s(source, "name"), s(source, "id")].into_iter().find(|x| !x.is_empty()).unwrap_or("source").to_lowercase();
    let slug = R.get_or_init(|| Regex::new(r"[^a-z0-9._-]+").unwrap()).replace_all(&base, "-");
    let slug = slug.trim_matches('-');
    if slug.is_empty() { "source".into() } else { slug.to_string() }
}

/// Checks a source `{url, ref, path}`: None when valid, else the error text.
pub fn valid_source(src: &Value) -> Option<&'static str> {
    static URL: OnceLock<Regex> = OnceLock::new();
    static REF: OnceLock<Regex> = OnceLock::new();
    static DOTS: OnceLock<Regex> = OnceLock::new();
    let url_re = URL.get_or_init(|| {
        js_regex(r"^(?:https://[\w.@:/~%-]+|ssh://[\w.@:/~%-]+|git@[\w.-]+:[\w./~-]+|file://\S+|[A-Za-z]:[\\/][^\x00]*|/[^\x00]*)$")
    });
    let url = match &src["url"] {
        Value::String(u) => u.trim().to_string(),
        Value::Null => String::new(),
        other => termclaw_core::util::js_string(other),
    };
    if !src.is_object() || !url_re.is_match(&url) {
        return Some("Use an https or ssh Git URL (or a local repository folder)");
    }
    let r = s(src, "ref");
    if !r.is_empty() && !REF.get_or_init(|| js_regex(r"^[\w./-]{1,200}$")).is_match(r) {
        return Some("Branch / tag: letters, digits, dot, dash, underscore and slash only");
    }
    let p = s(src, "path");
    if !p.is_empty() && (DOTS.get_or_init(|| Regex::new(r"(^|[\\/])\.\.([\\/]|$)").unwrap()).is_match(p) || p.starts_with(['/', '\\'])) {
        return Some("Sub-folder must be relative and must not contain ..");
    }
    None
}

/// All folders below root that contain a SKILL.md (a skill folder is not searched further).
pub fn find_skill_dirs(root: &Path) -> Vec<PathBuf> {
    fn walk(root: &Path, depth: usize, out: &mut Vec<PathBuf>) {
        if depth > 6 {
            return;
        }
        let Ok(entries) = sorted_entries(root) else { return };
        let has_skill = entries.iter().any(|e| e.file_name() == "SKILL.md" && e.file_type().is_ok_and(|t| t.is_file()));
        if depth > 0 && has_skill {
            out.push(root.to_path_buf());
            return;
        }
        for e in &entries {
            let name = e.file_name();
            if !e.file_type().is_ok_and(|t| t.is_dir()) || name == ".git" || name == "node_modules" {
                continue;
            }
            walk(&e.path(), depth + 1, out);
        }
        // A repository that is itself one skill (SKILL.md at its root)
        if depth == 0 && has_skill {
            out.push(root.to_path_buf());
        }
    }
    let mut out = vec![];
    walk(root, 0, &mut out);
    out
}

/// Runs git (5 minute timeout) and returns (exit code, stdout + stderr).
async fn run_git(args: &[String], cwd: &Path) -> (i32, String) {
    let mut cmd = tokio::process::Command::new("git");
    cmd.args(args).current_dir(cwd).env("GIT_TERMINAL_PROMPT", "0").kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x0800_0000);
    let c = capture(cmd, None, 300_000, true).await;
    if let Some(e) = c.spawn_error {
        let not_found = e.contains("No such file") || e.contains("not found") || e.contains("cannot find");
        return (-1, if not_found { "git is not installed or not on the PATH".into() } else { e });
    }
    let mut out = c.out;
    if c.timed_out {
        out.push_str("\n[timeout after 5 minutes]");
    }
    (c.code.unwrap_or(-1), out)
}

fn tail(text: &str, n: usize) -> String {
    let chars: Vec<char> = text.chars().collect();
    chars[chars.len().saturating_sub(n)..].iter().collect()
}

fn git_error(out: &str, url: &str) -> String {
    static AUTH: OnceLock<Regex> = OnceLock::new();
    let text = out.trim();
    let auth = AUTH.get_or_init(|| {
        Regex::new(r"(?i)Authentication failed|could not read Username|terminal prompts disabled|Permission denied|403|401").unwrap()
    });
    if auth.is_match(text) {
        return format!(
            "git has no access to {url}. Log in once in a terminal (e.g. git clone {url}) or use an SSH URL with a registered key.\n{}",
            tail(text, 400)
        );
    }
    if text.is_empty() { "git failed".into() } else { tail(text, 600) }
}

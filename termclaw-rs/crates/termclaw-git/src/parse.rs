//! Pure parts of git.js: script builders and output parsers.
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;
use termclaw_core::connect::{posix_dir, project_dir, shq};
use termclaw_core::util::{self, get, js_number, js_string, num, truthy};

pub const MARK: &str = "@@TCG";
pub const MAX_DIFF: usize = 1024 * 1024;
pub const LOG_LIMIT: usize = 300;
pub const PRUNE: [&str; 8] = ["node_modules", "__pycache__", "venv", ".venv", "target", "dist", "build", "vendor"];
pub const US: char = '\x1f';
pub const RS: char = '\x1e';

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}
re!(BAD_REF, r"[\s\u{FEFF}~^:?*\[\\\x00-\x1f]");
re!(STASH_REF, r"^stash@\{[0-9]+\}$");
re!(HASH, r"(?i)^[0-9a-f]{4,64}$");
re!(SCP, r"^(?:[^@\s]+@)?([^:/\s]+):(.+)$");
re!(AB, r"\+([0-9]+) -([0-9]+)");
re!(AHEAD, r"ahead ([0-9]+)");
re!(BEHIND, r"behind ([0-9]+)");
re!(BATCH, &format!(r"\n{MARK} ([0-9]+) ([0-9]+)\n"));
re!(ROOT_SPLIT, r"\r?\n|;");

/// One git command's result: exit code, stdout, stderr.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct R {
    pub code: i64,
    pub out: String,
    pub err: String,
}

/// `s.slice(n)` for ASCII-prefixed strings (char based).
pub fn skip_chars(s: &str, n: usize) -> &str {
    match s.char_indices().nth(n) {
        Some((i, _)) => &s[i..],
        None => "",
    }
}

/// `Number(s)` of an optional string (undefined → NaN).
pub fn jsnum(s: Option<&str>) -> f64 {
    match s {
        None => f64::NAN,
        Some(t) => js_number(&Value::String(t.into())).unwrap_or(f64::NAN),
    }
}

/// `Number(s) * 1000 || 0`.
fn ms(s: Option<&str>) -> Value {
    let f = jsnum(s) * 1000.0;
    if f.is_nan() || f == 0.0 {
        json!(0)
    } else {
        num(f)
    }
}

/// `Number(x)` as JSON (NaN → null, like JSON.stringify).
fn num_json(f: f64) -> Value {
    if f.is_nan() || f.is_infinite() {
        Value::Null
    } else {
        num(f)
    }
}

fn put_opt(m: &mut Map<String, Value>, key: &str, v: Option<&str>) {
    if let Some(v) = v {
        m.insert(key.into(), json!(v));
    }
}

/// `String(v || '')`.
pub fn str_or_empty(v: &Value) -> String {
    if truthy(v) {
        js_string(v)
    } else {
        String::new()
    }
}

/// `${v}` in a template literal (missing key = undefined).
pub fn tpl(v: Option<&Value>) -> String {
    match v {
        None => "undefined".into(),
        Some(x) => js_string(x),
    }
}

pub fn bad_ref(name: &Value) -> bool {
    match name {
        Value::String(n) => n.is_empty() || n.starts_with('-') || BAD_REF.is_match(n) || n.contains(".."),
        _ => true,
    }
}

pub fn bad_stash_ref(r: &Value) -> bool {
    !STASH_REF.is_match(&str_or_empty(r))
}

/// `/^[0-9a-f]{4,64}$/i.test(hash || '')`.
pub fn bad_hash(h: &Value) -> bool {
    !HASH.is_match(&str_or_empty(h))
}

/// encodeURIComponent.
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Web links of a GitHub, GitLab (also self-hosted) or Bitbucket remote.
#[derive(Clone, Debug, PartialEq)]
pub struct RemoteWeb {
    pub provider: &'static str,
    pub label: &'static str,
    pub pr_label: &'static str,
    pub host: String,
    pub path: String,
    pub repo_url: String,
}

fn enc_branch(b: &str) -> String {
    encode_uri_component(b).replace("%2F", "/")
}

impl RemoteWeb {
    pub fn branch_url(&self, branch: &str) -> String {
        match self.provider {
            "bitbucket" => format!("{}/src/{}", self.repo_url, enc_branch(branch)),
            "gitlab" => format!("{}/-/tree/{}", self.repo_url, enc_branch(branch)),
            _ => format!("{}/tree/{}", self.repo_url, enc_branch(branch)),
        }
    }
    pub fn commit_url(&self, sha: &str) -> String {
        match self.provider {
            "bitbucket" => format!("{}/commits/{sha}", self.repo_url),
            "gitlab" => format!("{}/-/commit/{sha}", self.repo_url),
            _ => format!("{}/commit/{sha}", self.repo_url),
        }
    }
    pub fn new_pr_url(&self, branch: &str) -> String {
        match self.provider {
            "bitbucket" => format!("{}/pull-requests/new?source={}", self.repo_url, encode_uri_component(branch)),
            "gitlab" => format!(
                "{}/-/merge_requests/new?merge_request%5Bsource_branch%5D={}",
                self.repo_url,
                encode_uri_component(branch)
            ),
            _ => format!("{}/compare/{}?expand=1", self.repo_url, enc_branch(branch)),
        }
    }
}

pub fn parse_remote_web(raw: &str) -> Option<RemoteWeb> {
    let url = raw.trim();
    if url.is_empty() {
        return None;
    }
    let (host, mut repo_path);
    match SCP.captures(url) {
        Some(c) if !url.contains("://") => {
            host = c[1].to_string();
            repo_path = c[2].to_string();
        }
        _ => {
            let u = url::Url::parse(url).ok()?;
            if !["http", "https", "ssh", "git"].contains(&u.scheme()) {
                return None;
            }
            host = u.host_str().unwrap_or("").to_string();
            repo_path = u.path().trim_start_matches('/').to_string();
        }
    }
    if repo_path.len() >= 4 && repo_path[repo_path.len() - 4..].eq_ignore_ascii_case(".git") {
        repo_path.truncate(repo_path.len() - 4);
    }
    let repo_path = repo_path.trim_end_matches('/').to_string();
    if host.is_empty() || repo_path.is_empty() || !repo_path.contains('/') {
        return None;
    }
    let low = host.to_lowercase();
    let provider = if low == "github.com" || low.ends_with(".github.com") || low.contains("github") {
        "github"
    } else if low == "bitbucket.org" || low.contains("bitbucket") {
        "bitbucket"
    } else {
        "gitlab"
    };
    let proto = if url.starts_with("http://") { "http" } else { "https" };
    Some(RemoteWeb {
        provider,
        label: match provider {
            "github" => "GitHub",
            "bitbucket" => "Bitbucket",
            _ => "GitLab",
        },
        pr_label: if provider == "gitlab" { "MR" } else { "PR" },
        repo_url: format!("{proto}://{host}/{repo_path}"),
        host,
        path: repo_path,
    })
}

pub fn summarize_checks(rollup: &Value) -> Value {
    let list = match rollup {
        Value::Array(a) if !a.is_empty() => a,
        _ => return Value::Null,
    };
    let (mut passed, mut failed, mut pending) = (0, 0, 0);
    for c in list {
        let concl = str_or_empty(util::or(get(c, "conclusion"), get(c, "state"))).to_uppercase();
        let st = str_or_empty(get(c, "status")).to_uppercase();
        if ["SUCCESS", "NEUTRAL", "SKIPPED"].contains(&concl.as_str()) {
            passed += 1;
        } else if ["FAILURE", "TIMED_OUT", "CANCELLED", "ERROR", "ACTION_REQUIRED", "STARTUP_FAILURE"].contains(&concl.as_str()) {
            failed += 1;
        } else if st == "IN_PROGRESS" || st == "QUEUED" || st == "PENDING" || concl == "PENDING" || concl.is_empty() {
            pending += 1;
        } else {
            passed += 1;
        }
    }
    json!({"total": list.len(), "passed": passed, "failed": failed, "pending": pending})
}

// ---------- batch scripts ----------

/// `exec sh -c '<script>'`: the scripts are POSIX sh, the login shell may be another one.
pub fn posix_sh(script: &str) -> String {
    format!("exec sh -c {}", shq(script))
}

/// Shell script running several git commands in one repository; each one's stdout, exit code and stderr
/// are separated by marker lines. stop = do not run the next command after a failing one.
pub fn batch_script(repo: &str, cmds: &[Vec<String>], stop: bool) -> String {
    let clean: String = repo.chars().filter(|c| !matches!(c, '"' | '$' | '`' | '\\')).collect();
    let mut lines = vec![
        "export LC_ALL=C GIT_TERMINAL_PROMPT=0 GIT_OPTIONAL_LOCKS=0".to_string(),
        "[ -n \"$GIT_SSH_COMMAND\" ] || export GIT_SSH_COMMAND=\"ssh -o BatchMode=yes\"".to_string(),
        "e=$(mktemp 2>/dev/null || echo /tmp/tc-git-$$)".to_string(),
        format!("cd {} 2>/dev/null || {{ echo \"not a folder: {clean}\" >&2; exit 97; }}", posix_dir(repo)),
    ];
    for (i, args) in cmds.iter().enumerate() {
        let a: Vec<String> = args.iter().map(|x| shq(x)).collect();
        lines.push(format!(
            "git {} 2>\"$e\"; c=$?; printf '\\n{MARK} %d %d\\n' {i} $c; sed 's/^/{MARK}E /' \"$e\"",
            a.join(" ")
        ));
        if stop {
            lines.push("[ $c -eq 0 ] || { rm -f \"$e\"; exit 0; }".into());
        }
    }
    lines.push("rm -f \"$e\"".into());
    lines.join("\n")
}

fn take_err(seg: &str) -> (String, &str) {
    let prefix = format!("{MARK}E ");
    let mut errs = vec![];
    let mut seg = seg;
    while seg.starts_with(&prefix) {
        let nl = seg.find('\n');
        errs.push(seg[prefix.len()..nl.unwrap_or(seg.len())].to_string());
        seg = match nl {
            Some(n) => &seg[n + 1..],
            None => "",
        };
    }
    (errs.join("\n"), seg)
}

/// Splits the output of [`batch_script`] into results (None = not run).
pub fn parse_batch(text: &str, n: usize) -> Vec<Option<R>> {
    let mut res: Vec<Option<R>> = vec![];
    let mut last = 0;
    let mut prev: Option<usize> = None;
    for c in BATCH.captures_iter(text) {
        let m = c.get(0).unwrap();
        let mut seg = &text[last..m.start()];
        if let Some(p) = prev {
            let (errs, rest) = take_err(seg);
            if let Some(Some(r)) = res.get_mut(p) {
                r.err = errs;
            }
            seg = rest;
        }
        let i: usize = c[1].parse().unwrap_or(usize::MAX);
        if i == usize::MAX || i > 1_000_000 {
            continue;
        }
        if res.len() <= i {
            res.resize(i + 1, None);
        }
        res[i] = Some(R { code: c[2].parse().unwrap_or(i64::MAX), out: seg.to_string(), err: String::new() });
        prev = Some(i);
        last = m.end();
    }
    if let Some(p) = prev {
        let (errs, _) = take_err(&text[last..]);
        if let Some(Some(r)) = res.get_mut(p) {
            r.err = errs;
        }
    }
    if res.len() < n {
        res.resize(n, None);
    }
    res
}

// ---------- parsing ----------

pub fn parse_branch_header<S: AsRef<str>>(lines: &[S]) -> Map<String, Value> {
    let (mut oid, mut head, mut upstream) = ("", "", "");
    let (mut ahead, mut behind) = (json!(0), json!(0));
    for l in lines {
        let l = l.as_ref();
        if let Some(r) = l.strip_prefix("# branch.oid ") {
            oid = r;
        } else if let Some(r) = l.strip_prefix("# branch.head ") {
            head = r;
        } else if let Some(r) = l.strip_prefix("# branch.upstream ") {
            upstream = r;
        } else if l.starts_with("# branch.ab ") {
            if let Some(c) = AB.captures(l) {
                ahead = num_json(jsnum(Some(&c[1])));
                behind = num_json(jsnum(Some(&c[2])));
            }
        }
    }
    let mut b = Map::new();
    b.insert("oid".into(), json!(oid));
    b.insert("head".into(), json!(head));
    b.insert("upstream".into(), json!(upstream));
    b.insert("ahead".into(), ahead);
    b.insert("behind".into(), behind);
    if head == "(detached)" {
        b.insert("detached".into(), json!(true));
    }
    if oid == "(initial)" {
        b.insert("initial".into(), json!(true));
    }
    b
}

fn status_name(letter: Option<&str>) -> &'static str {
    match letter {
        Some("M") | Some("T") => "modified",
        Some("A") => "new",
        Some("D") => "deleted",
        Some("R") => "renamed",
        Some("C") => "copied",
        _ => "modified",
    }
}

/// `git status --porcelain=v2 --branch -z`.
pub fn parse_status(text: &str) -> Value {
    let parts: Vec<&str> = text.split('\0').collect();
    let mut headers = vec![];
    let mut files = vec![];
    let mut i = 0;
    while i < parts.len() {
        let e = parts[i];
        i += 1;
        if e.is_empty() {
            continue;
        }
        if e.starts_with("# ") {
            headers.push(e);
            continue;
        }
        let t = e.chars().next().unwrap();
        if t == '?' {
            files.push(json!({"path": skip_chars(e, 2), "x": "?", "y": "?", "status": "new", "staged": false}));
            continue;
        }
        if t == '!' {
            continue;
        }
        let xy: Vec<String> = e.chars().skip(2).take(2).map(String::from).collect();
        let x = xy.first().map(String::as_str);
        let y = xy.get(1).map(String::as_str);
        let words: Vec<&str> = e.split(' ').collect();
        let tail = |n: usize| words.get(n..).map(|w| w.join(" ")).unwrap_or_default();
        let mut orig = None;
        let p = match t {
            '1' => tail(8),
            '2' => {
                orig = parts.get(i).copied();
                i += 1;
                tail(9)
            }
            'u' => tail(10),
            _ => continue,
        };
        let letter = if t == 'u' {
            Some("U")
        } else if t == '2' {
            x
        } else if y != Some(".") {
            y
        } else {
            x
        };
        let status = if t == 'u' { "conflict" } else { status_name(letter) };
        let mut f = Map::new();
        f.insert("path".into(), json!(p));
        put_opt(&mut f, "orig", orig);
        put_opt(&mut f, "x", x);
        put_opt(&mut f, "y", y);
        f.insert("status".into(), json!(status));
        f.insert("staged".into(), json!(x != Some(".") && t != 'u'));
        files.push(Value::Object(f));
    }
    json!({"branch": parse_branch_header(&headers), "files": files})
}

/// Summary lines of the repository scan: "# branch.*" headers and "changes N".
pub fn parse_summary<S: AsRef<str>>(lines: &[S]) -> Map<String, Value> {
    let mut b = parse_branch_header(lines);
    let c = lines.iter().map(|l| l.as_ref()).find(|l| l.starts_with("changes "));
    b.insert("changes".into(), c.map(|c| num_json(jsnum(Some(&c[8..])))).unwrap_or(json!(0)));
    b
}

pub const BRANCH_FMT: &str =
    "%(refname)%1f%(objectname:short)%1f%(upstream:short)%1f%(upstream:track)%1f%(committerdate:unix)%1f%(HEAD)%1f%(contents:subject)";

pub fn parse_branches(text: &str) -> Value {
    let mut local = vec![];
    let mut remote = vec![];
    for line in text.split('\n') {
        if line.is_empty() {
            continue;
        }
        let f: Vec<&str> = line.split(US).collect();
        let at = |i: usize| f.get(i).copied();
        let r = f[0];
        let t = at(3).unwrap_or("");
        let cap = |re: &Regex| re.captures(t).map(|c| num_json(jsnum(Some(&c[1])))).unwrap_or(json!(0));
        let mut item = Map::new();
        put_opt(&mut item, "sha", at(1));
        item.insert("upstream".into(), json!(at(2).unwrap_or("")));
        item.insert("ahead".into(), cap(&AHEAD));
        item.insert("behind".into(), cap(&BEHIND));
        item.insert("gone".into(), json!(t.contains("gone")));
        item.insert("date".into(), ms(at(4)));
        item.insert("current".into(), json!(at(5) == Some("*")));
        item.insert("subject".into(), json!(at(6).unwrap_or("")));
        if let Some(n) = r.strip_prefix("refs/heads/") {
            item.insert("name".into(), json!(n));
            local.push(Value::Object(item));
        } else if let Some(n) = r.strip_prefix("refs/remotes/") {
            if !r.ends_with("/HEAD") {
                item.insert("name".into(), json!(n));
                remote.push(Value::Object(item));
            }
        }
    }
    json!({"local": local, "remote": remote})
}

pub const LOG_FMT: &str = "%H%x1f%h%x1f%an%x1f%ae%x1f%at%x1f%P%x1f%D%x1f%s%x1e";

fn split_list(s: Option<&str>, sep: &str, drop_empty: bool) -> Value {
    match s {
        Some(s) if !s.is_empty() => {
            Value::Array(s.split(sep).filter(|x| !drop_empty || !x.is_empty()).map(|x| json!(x)).collect())
        }
        _ => json!([]),
    }
}

pub fn parse_log(text: &str) -> Vec<Value> {
    text.split(RS)
        .map(|r| r.strip_prefix('\n').unwrap_or(r))
        .filter(|r| !r.is_empty())
        .map(|r| {
            let f: Vec<&str> = r.split(US).collect();
            let at = |i: usize| f.get(i).copied();
            let mut c = Map::new();
            put_opt(&mut c, "hash", at(0));
            put_opt(&mut c, "short", at(1));
            put_opt(&mut c, "author", at(2));
            put_opt(&mut c, "email", at(3));
            c.insert("date".into(), ms(at(4)));
            c.insert("parents".into(), split_list(at(5), " ", false));
            c.insert("refs".into(), split_list(at(6), ", ", true));
            c.insert("subject".into(), json!(at(7).unwrap_or("")));
            Value::Object(c)
        })
        .collect()
}

/// `git log --name-status -z`: "M\0path\0", "R100\0old\0new\0".
pub fn parse_name_status(text: &str) -> Vec<Value> {
    let parts: Vec<&str> = text.split('\0').map(|s| s.trim_start_matches('\n')).collect();
    let mut files = vec![];
    let mut i = 0;
    while i < parts.len() {
        let code = parts[i];
        if code.is_empty() {
            i += 1;
            continue;
        }
        let c = code.chars().next().unwrap();
        let mut f = Map::new();
        if c == 'R' || c == 'C' {
            f.insert("status".into(), json!(if c == 'R' { "renamed" } else { "copied" }));
            put_opt(&mut f, "orig", parts.get(i + 1).copied());
            put_opt(&mut f, "path", parts.get(i + 2).copied());
            files.push(Value::Object(f));
            i += 3;
            continue;
        }
        let st = match c {
            'A' => "new",
            'D' => "deleted",
            _ => "modified",
        };
        f.insert("status".into(), json!(st));
        put_opt(&mut f, "path", parts.get(i + 1).copied());
        files.push(Value::Object(f));
        i += 2;
    }
    files
}

pub fn cut_diff(text: &str) -> Value {
    let mut units = 0;
    let mut cut = None;
    for (i, ch) in text.char_indices() {
        if units + ch.len_utf16() > MAX_DIFF {
            cut = Some(i);
            break;
        }
        units += ch.len_utf16();
    }
    match cut {
        None => json!({"diff": text, "truncated": false}),
        Some(i) => {
            let head = &text[..i];
            let head = match head.rfind('\n') {
                Some(n) => &head[..=n],
                None => head,
            };
            json!({"diff": head, "truncated": true})
        }
    }
}

pub fn err_text(r: Option<&R>, what: &str) -> String {
    let t = match r {
        Some(r) => if r.err.is_empty() { r.out.as_str() } else { r.err.as_str() }.trim(),
        None => "",
    };
    if !t.is_empty() {
        let lines: Vec<&str> = t.split('\n').filter(|l| !l.starts_with("hint:")).collect();
        return lines[lines.len().saturating_sub(6)..].join("\n");
    }
    match r {
        Some(r) => format!("{what} failed (exit {})", r.code),
        None => format!("{what} failed"),
    }
}

/// Last `n` lines of a trimmed text.
pub fn last_lines(t: &str, n: usize) -> String {
    let lines: Vec<&str> = t.trim().split('\n').collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

// ---------- repository search ----------

pub fn search_roots(project: &Value, host: Option<&Value>, local_windows: bool) -> Vec<String> {
    let paths = str_or_empty(get(get(project, "git"), "paths"));
    let list: Vec<String> =
        ROOT_SPLIT.split(&paths).map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    if !list.is_empty() {
        return list;
    }
    let d = project_dir(project, host);
    if !d.is_empty() {
        return vec![d];
    }
    vec![if local_windows { termclaw_core::connect::home().to_string_lossy().into_owned() } else { "~".into() }]
}

/// `Math.max(1, Math.min(8, Number(depth) || 3))`.
pub fn clamp_depth(depth: &Value) -> f64 {
    let d = match js_number(depth) {
        Some(f) if f != 0.0 && !f.is_nan() => f,
        _ => 3.0,
    };
    d.clamp(1.0, 8.0)
}

pub fn scan_script(roots: &[String], depth: &Value) -> String {
    let max = js_string(&num(clamp_depth(depth) + 1.0));
    let prune: Vec<String> = PRUNE.iter().map(|n| format!("-name {}", shq(n))).collect();
    let dirs: Vec<String> = roots.iter().map(|r| posix_dir(r)).collect();
    [
        "export LC_ALL=C GIT_OPTIONAL_LOCKS=0".to_string(),
        format!("for d in {}; do", dirs.join(" ")),
        "  [ -d \"$d\" ] || continue".to_string(),
        format!(
            "  find \"$d\" -maxdepth {max} \\( -name .git -print -prune \\) -o \\( \\( -name '.*' ! -path \"$d\" \\) -o {} \\) -prune 2>/dev/null",
            prune.join(" -o ")
        ),
        "done | sed 's#/\\.git$##' | sort -u | while IFS= read -r r; do".to_string(),
        format!("  printf '{MARK}R %s\\n' \"$r\""),
        "  git -C \"$r\" status --porcelain=v2 --branch 2>/dev/null | awk '/^#/ {print; next} {n++} END {print \"changes \" n+0}'".to_string(),
        "done".to_string(),
    ]
    .join("\n")
}

/// Last path segment (`p.replace(/[\\/]+$/, '').split(/[\\/]/).pop()`).
pub fn base_name(p: &str) -> String {
    p.trim_end_matches(['\\', '/']).rsplit(['\\', '/']).next().unwrap_or("").to_string()
}

pub fn parse_scan(text: &str) -> Vec<Value> {
    let prefix = format!("{MARK}R ");
    let mut repos: Vec<(String, Vec<&str>)> = vec![];
    for line in text.split('\n') {
        if let Some(p) = line.strip_prefix(&prefix) {
            repos.push((p.to_string(), vec![]));
            continue;
        }
        if let Some(cur) = repos.last_mut() {
            if !line.is_empty() {
                cur.1.push(line);
            }
        }
    }
    repos
        .into_iter()
        .map(|(path, lines)| {
            let mut m = Map::new();
            m.insert("name".into(), json!(base_name(&path)));
            m.insert("path".into(), json!(path));
            let mut out = Map::new();
            out.insert("path".into(), m["path"].clone());
            out.insert("name".into(), m["name"].clone());
            out.extend(parse_summary(&lines));
            Value::Object(out)
        })
        .collect()
}

/// Local search (Windows): same rules as the find command.
pub fn walk_local(root: &str, depth: &Value) -> Vec<String> {
    let max = clamp_depth(depth);
    let mut found = vec![];
    fn visit(dir: &std::path::Path, level: f64, max: f64, found: &mut Vec<String>) {
        let entries: Vec<std::fs::DirEntry> = match std::fs::read_dir(dir) {
            Ok(r) => r.filter_map(Result::ok).collect(),
            Err(_) => return,
        };
        if entries.iter().any(|e| e.file_name() == ".git") {
            found.push(dir.to_string_lossy().into_owned());
            return;
        }
        if level >= max {
            return;
        }
        for e in &entries {
            let name = e.file_name().to_string_lossy().into_owned();
            if !e.file_type().map(|t| t.is_dir()).unwrap_or(false) || name.starts_with('.') || PRUNE.contains(&name.as_str()) {
                continue;
            }
            visit(&dir.join(&name), level + 1.0, max, found);
        }
    }
    let home = termclaw_core::connect::home().to_string_lossy().into_owned();
    let start = if root == "~" {
        home
    } else if root.starts_with("~/") || root.starts_with("~\\") {
        format!("{home}{}", &root[1..])
    } else {
        root.to_string()
    };
    visit(std::path::Path::new(&start), 0.0, max, &mut found);
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn porcelain_v2_status() {
        let z = [
            "# branch.oid 1234567890abcdef",
            "# branch.head main",
            "# branch.upstream origin/main",
            "# branch.ab +2 -1",
            "1 .M N... 100644 100644 100644 aaa bbb src/a file.txt",
            "2 R. N... 100644 100644 100644 aaa bbb R100 new name.txt",
            "old name.txt",
            "1 A. N... 000000 100644 100644 000 bbb added.txt",
            "u UU N... 100644 100644 100644 100644 a b c conflict.txt",
            "? untracked dir/x.js",
            "",
        ]
        .join("\0");
        let s = parse_status(&z);
        assert_eq!(s["branch"], json!({"oid": "1234567890abcdef", "head": "main", "upstream": "origin/main", "ahead": 2, "behind": 1}));
        let files: Vec<(String, String, String)> = s["files"]
            .as_array()
            .unwrap()
            .iter()
            .map(|f| (util::s(f, "path").into(), util::s(f, "status").into(), util::s(f, "orig").into()))
            .collect();
        let exp = [
            ("src/a file.txt", "modified", ""),
            ("new name.txt", "renamed", "old name.txt"),
            ("added.txt", "new", ""),
            ("conflict.txt", "conflict", ""),
            ("untracked dir/x.js", "new", ""),
        ];
        assert_eq!(files, exp.iter().map(|(a, b, c)| (a.to_string(), b.to_string(), c.to_string())).collect::<Vec<_>>());
        assert_eq!(s["files"][2]["staged"], json!(true));
        assert_eq!(s["files"][0]["staged"], json!(false));
        assert_eq!(parse_status("# branch.oid (initial)\0# branch.head master\0")["branch"]["initial"], json!(true));
        assert_eq!(parse_status("# branch.oid abc\0# branch.head (detached)\0")["branch"]["detached"], json!(true));
    }

    #[test]
    fn batch_output_and_script() {
        let out = "line1\nline2\n@@TCG 0 0\n@@TCGE warning: x\nsecond\0out\n@@TCG 1 128\n@@TCGE fatal: bad\n@@TCGE more\n";
        let r = parse_batch(out, 3);
        assert_eq!(r[0], Some(R { code: 0, out: "line1\nline2".into(), err: "warning: x".into() }));
        assert_eq!(r[1], Some(R { code: 128, out: "second\0out".into(), err: "fatal: bad\nmore".into() }));
        assert_eq!(r[2], None);
        let script = batch_script("~/src/my repo", &[vec!["commit".into(), "-m".into(), "it's done".into()]], true);
        assert!(script.contains("cd ~/'src/my repo'"));
        assert!(script.contains("git 'commit' '-m' 'it'\\''s done'"));
        assert!(script.contains("exit 0"));
        assert!(script.contains("printf '\\n@@TCG %d %d\\n' 0 $c; sed 's/^/@@TCGE /' \"$e\""));
    }

    #[test]
    fn branches_log_name_status_refs_scan() {
        let us = |v: &[&str]| v.join("\x1f");
        let b = parse_branches(
            &[
                us(&["refs/heads/main", "abc1234", "origin/main", "[ahead 2, behind 3]", "1700000000", "*", "Fix it"]),
                us(&["refs/heads/old", "def", "origin/old", "[gone]", "1600000000", " ", "x"]),
                us(&["refs/remotes/origin/HEAD", "abc", "", "", "0", " ", ""]),
                us(&["refs/remotes/origin/feature/x", "fff", "", "", "1700000001", " ", "y"]),
            ]
            .join("\n"),
        );
        let local: Vec<Value> = b["local"]
            .as_array()
            .unwrap()
            .iter()
            .map(|x| json!([x["name"], x["current"], x["ahead"], x["behind"], x["gone"]]))
            .collect();
        assert_eq!(local, vec![json!(["main", true, 2, 3, false]), json!(["old", false, 0, 0, true])]);
        assert_eq!(b["local"][0]["date"], json!(1700000000000i64));
        let remote: Vec<&Value> = b["remote"].as_array().unwrap().iter().map(|x| &x["name"]).collect();
        assert_eq!(remote, vec![&json!("origin/feature/x")]);

        let log = parse_log(&format!(
            "{}\x1e\n{}\x1e\n",
            us(&["h1", "h1s", "Anna", "a@x", "1700000000", "p1 p2", "HEAD -> main, tag: v1", "Merge"]),
            us(&["h2", "h2s", "Bob", "b@x", "1600000000", "", "", "First"])
        ));
        let l: Vec<Value> = log.iter().map(|c| json!([c["hash"], c["parents"].as_array().unwrap().len(), c["refs"], c["subject"]])).collect();
        assert_eq!(l, vec![json!(["h1", 2, ["HEAD -> main", "tag: v1"], "Merge"]), json!(["h2", 0, [], "First"])]);

        assert_eq!(
            parse_name_status("M\0a.txt\0R087\0old.txt\0new.txt\0A\0b c.txt\0"),
            vec![
                json!({"status": "modified", "path": "a.txt"}),
                json!({"status": "renamed", "orig": "old.txt", "path": "new.txt"}),
                json!({"status": "new", "path": "b c.txt"}),
            ]
        );
        for bad in ["-x", "a b", "a..b", "a:b", "", "x~1"] {
            assert!(bad_ref(&json!(bad)), "{bad}");
        }
        assert!(bad_ref(&json!(5)));
        for ok in ["main", "feature/x-1", "release_2.0"] {
            assert!(!bad_ref(&json!(ok)), "{ok}");
        }
        assert!(!bad_stash_ref(&json!("stash@{12}")));
        assert!(bad_stash_ref(&json!("stash@{x}")));
        let repos = parse_scan("@@TCGR /home/u/src/app\n# branch.oid abc\n# branch.head main\n# branch.ab +1 -0\nchanges 4\n@@TCGR /home/u/tools\n# branch.head dev\nchanges 0\n");
        let r: Vec<Value> = repos.iter().map(|r| json!([r["name"], r["head"], r["ahead"], r["changes"]])).collect();
        assert_eq!(r, vec![json!(["app", "main", 1, 4]), json!(["tools", "dev", 0, 0])]);
        assert_eq!(repos[0]["path"], json!("/home/u/src/app"));
    }

    #[test]
    fn remote_web_and_checks() {
        let gh = parse_remote_web("git@github.com:vogler75/termclaw.git").unwrap();
        assert_eq!(gh.provider, "github");
        assert_eq!(gh.pr_label, "PR");
        assert_eq!(gh.repo_url, "https://github.com/vogler75/termclaw");
        assert_eq!(gh.branch_url("feat/files"), "https://github.com/vogler75/termclaw/tree/feat/files");
        assert_eq!(gh.commit_url("abc123"), "https://github.com/vogler75/termclaw/commit/abc123");
        assert_eq!(gh.new_pr_url("feat/files"), "https://github.com/vogler75/termclaw/compare/feat/files?expand=1");

        let gl = parse_remote_web("git@code.siemens.com:tf_scada_hmi/sub/winccoa-try-out.git").unwrap();
        assert_eq!((gl.provider, gl.label, gl.pr_label), ("gitlab", "GitLab", "MR"));
        assert_eq!(gl.repo_url, "https://code.siemens.com/tf_scada_hmi/sub/winccoa-try-out");
        assert_eq!(gl.commit_url("deadbeef"), "https://code.siemens.com/tf_scada_hmi/sub/winccoa-try-out/-/commit/deadbeef");
        assert!(gl.new_pr_url("fix/1").ends_with("-/merge_requests/new?merge_request%5Bsource_branch%5D=fix%2F1"));

        let bb = parse_remote_web("https://bitbucket.org/team/app.git").unwrap();
        assert_eq!(bb.provider, "bitbucket");
        assert_eq!(bb.branch_url("dev"), "https://bitbucket.org/team/app/src/dev");
        let ssh = parse_remote_web("ssh://git@GitHub.com:2222/a/b.git/").unwrap();
        assert_eq!((ssh.host.as_str(), ssh.path.as_str()), ("GitHub.com", "a/b.git")); // JS strips .git before the trailing slash

        assert_eq!(parse_remote_web("/local/bare/repo.git"), None);
        assert_eq!(parse_remote_web("file:///x/y.git"), None);

        assert_eq!(
            summarize_checks(&json!([{"conclusion": "SUCCESS"}, {"conclusion": "FAILURE"}, {"status": "IN_PROGRESS"}])),
            json!({"total": 3, "passed": 1, "failed": 1, "pending": 1})
        );
        assert_eq!(summarize_checks(&json!([])), Value::Null);
    }

    #[test]
    fn scan_script_and_cut_diff() {
        let s = scan_script(&["~/src".into(), "/opt/x y".into()], &json!(2));
        assert!(s.contains("for d in ~/'src' '/opt/x y'; do"));
        assert!(s.contains("-maxdepth 3 \\( -name .git -print -prune \\) -o \\( \\( -name '.*' ! -path \"$d\" \\) -o -name 'node_modules' -o -name '__pycache__'"));
        assert!(s.contains("done | sed 's#/\\.git$##' | sort -u"));
        assert!(scan_script(&["/".into()], &json!(99)).contains("-maxdepth 9 "));
        let big = "a\n".repeat(MAX_DIFF);
        let c = cut_diff(&big);
        assert_eq!(c["truncated"], json!(true));
        assert!(c["diff"].as_str().unwrap().len() <= MAX_DIFF && c["diff"].as_str().unwrap().ends_with('\n'));
        assert_eq!(cut_diff("x"), json!({"diff": "x", "truncated": false}));
        assert_eq!(err_text(Some(&R { code: 1, out: String::new(), err: "hint: a\nfatal: b\n".into() }), "X"), "fatal: b");
        assert_eq!(err_text(None, "git status"), "git status failed");
    }

    #[test]
    fn walk_local_skips_pruned_and_hidden() {
        let d = tempfile::tempdir().unwrap();
        let root = d.path();
        for p in ["a/.git", "node_modules/dep/.git", ".hidden/r/.git", "b/c/.git", "b/c/sub/.git"] {
            std::fs::create_dir_all(root.join(p)).unwrap();
        }
        let mut found = walk_local(&root.to_string_lossy(), &json!(3));
        found.sort();
        let rel: Vec<String> =
            found.iter().map(|f| f.strip_prefix(&*root.to_string_lossy()).unwrap().replace('\\', "/")).collect();
        assert_eq!(rel, vec!["/a", "/b/c"]);
    }
}

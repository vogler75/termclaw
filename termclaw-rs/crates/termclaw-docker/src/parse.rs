//! Pure parts of docker.js: CLI/dial commands, log frames, stats math, list entries.
use regex::Regex;
use serde_json::{json, Map, Value};
use std::sync::LazyLock;
use termclaw_core::{
    connect::{auth_env, batch_opts, resolve_target, shq, ssh_base_args, ssh_dest, windows_only_terminal, windows_target, Spec, SSH_BIN},
    util,
};

/// The Docker CLI words (`project.docker.command`, default `docker`).
pub fn docker_cli(project: &Value) -> Vec<String> {
    let c = util::s(util::get(project, "docker"), "command");
    let c = if c.is_empty() { "docker" } else { c };
    let t = c.trim();
    // JS `"".split(/\s+/)` gives [""].
    if t.is_empty() {
        return vec![String::new()];
    }
    t.split_whitespace().map(str::to_string).collect()
}

/// Process that connects its stdin/stdout to the Docker Engine API of the project machine.
pub fn dial_spec(project: &Value, host: Option<&Value>) -> Result<Spec, String> {
    dial_spec_on(project, host, std::env::consts::OS)
}

pub fn dial_spec_on(project: &Value, host: Option<&Value>, os: &str) -> Result<Spec, String> {
    if windows_target(project) {
        return Err(windows_only_terminal("The Docker tab"));
    }
    let cli = docker_cli(project);
    let ty = util::s(project, "type");
    if ty == "ssh" {
        let t = resolve_target(project, host);
        let mut args = batch_opts(project, host);
        args.extend(["-o".into(), "ConnectTimeout=10".into()]);
        args.extend(ssh_base_args(project, &t));
        args.push(ssh_dest(&t)?);
        let words: Vec<String> = cli.iter().map(String::as_str).chain(["system", "dial-stdio"]).map(shq).collect();
        args.push(words.join(" "));
        return Ok(Spec::new(SSH_BIN, args).with_env(auth_env(project, host)));
    }
    if ty == "wsl" {
        let mut args = vec![];
        let distro = util::s(project, "wslDistro");
        if !distro.is_empty() {
            args.extend(["-d".to_string(), distro.to_string()]);
        }
        args.push("--exec".into());
        args.extend(cli);
        args.extend(["system".into(), "dial-stdio".into()]);
        return Ok(Spec::new("wsl.exe", args));
    }
    // GUI apps on macOS start without the shell's PATH.
    let env = (os == "macos").then(|| vec![("PATH".to_string(), format!("{}:/usr/local/bin:/opt/homebrew/bin", std::env::var("PATH").unwrap_or_default()))]);
    let mut args: Vec<String> = cli[1..].to_vec();
    args.extend(["system".into(), "dial-stdio".into()]);
    Ok(Spec::new(cli[0].clone(), args).with_env(env))
}

/// Shell into a container, typed into a terminal session on the project machine.
pub fn exec_command(project: &Value, container: &str) -> String {
    let cli = docker_cli(project).join(" ");
    format!("{cli} exec -it {container} sh -c \"if command -v bash >/dev/null; then exec bash; else exec sh; fi\"")
}

/// Docker multiplexes stdout/stderr of containers without a TTY into frames: 8-byte header + payload.
#[derive(Default)]
pub struct FrameDecoder {
    buf: Vec<u8>,
}

impl FrameDecoder {
    pub fn push(&mut self, chunk: &[u8]) -> String {
        self.buf.extend_from_slice(chunk);
        let mut out = String::new();
        let mut pos = 0;
        while self.buf.len() - pos >= 8 {
            let len = u32::from_be_bytes([self.buf[pos + 4], self.buf[pos + 5], self.buf[pos + 6], self.buf[pos + 7]]) as usize;
            if self.buf.len() - pos < 8 + len {
                break;
            }
            out.push_str(&String::from_utf8_lossy(&self.buf[pos + 8..pos + 8 + len]));
            pos += 8 + len;
        }
        self.buf.drain(..pos);
        out
    }
}

/// `Number(v)` with `undefined` → NaN.
fn jn(v: &Value) -> f64 {
    util::js_number(v).unwrap_or(f64::NAN)
}
/// `v || 0`.
fn or0(v: &Value) -> f64 {
    let n = jn(v);
    if n.is_nan() {
        0.0
    } else {
        n
    }
}

/// A JSON number like `JSON.stringify` writes it (NaN/Infinity → null, integral → integer).
pub fn n(f: f64) -> Value {
    if f.is_finite() {
        util::num(f)
    } else {
        Value::Null
    }
}

pub fn cpu_percent(prev: Option<&Value>, cur: Option<&Value>) -> Option<f64> {
    let (prev, cur) = (prev?, cur?);
    let cs = util::get(cur, "cpu_stats");
    let ps = util::get(prev, "cpu_stats");
    let dc = jn(util::get(util::get(cs, "cpu_usage"), "total_usage")) - jn(util::get(util::get(ps, "cpu_usage"), "total_usage"));
    let ds = or0(util::get(cs, "system_cpu_usage")) - or0(util::get(ps, "system_cpu_usage"));
    let online = or0(util::get(cs, "online_cpus"));
    let percpu = util::get(util::get(cs, "cpu_usage"), "percpu_usage").as_array().map(Vec::len).unwrap_or(0) as f64;
    let cpus = if online != 0.0 {
        online
    } else if percpu != 0.0 {
        percpu
    } else {
        1.0
    };
    if dc < 0.0 || ds <= 0.0 {
        return None;
    }
    Some((dc / ds) * cpus * 100.0)
}

/// Same as `docker stats`: page cache does not count (cgroup v2: inactive_file, v1: total_inactive_file / cache).
pub fn mem_usage(st: &Value) -> Option<f64> {
    let m = util::get(st, "memory_stats");
    let usage = util::get(m, "usage");
    if usage.is_null() {
        return None;
    }
    let s = util::get(m, "stats");
    let cache = ["inactive_file", "total_inactive_file", "cache"].iter().map(|k| util::get(s, k)).find(|v| !v.is_null()).map(jn).unwrap_or(0.0);
    let d = jn(usage) - cache;
    Some(if d.is_nan() { d } else { d.max(0.0) })
}

pub fn sum_net(st: &Value) -> Value {
    let (mut rx, mut tx) = (0.0, 0.0);
    if let Some(m) = util::get(st, "networks").as_object() {
        for v in m.values() {
            rx += or0(util::get(v, "rx_bytes"));
            tx += or0(util::get(v, "tx_bytes"));
        }
    }
    json!({"rx": n(rx), "tx": n(tx)})
}

pub fn sum_blk(st: &Value) -> Value {
    let (mut read, mut write) = (0.0, 0.0);
    if let Some(a) = util::get(util::get(st, "blkio_stats"), "io_service_bytes_recursive").as_array() {
        for e in a {
            let op = util::js_string(util::get(e, "op")).to_lowercase();
            if op == "read" {
                read += jn(util::get(e, "value"));
            }
            if op == "write" {
                write += jn(util::get(e, "value"));
            }
        }
    }
    json!({"read": n(read), "write": n(write)})
}

static DF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^\S+\s+(\d+)\s+(\d+)\s+(\d+)\s+\d+%\s+(/.*)$").unwrap());
static MEM: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(MemTotal|MemAvailable):\s+(\d+)\s+kB").unwrap());
static LOAD: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(\d+\.\d+)\s+(\d+\.\d+)\s+(\d+\.\d+)\s+\d+/\d+").unwrap());

fn kb(s: &str) -> Value {
    n(s.parse::<f64>().unwrap_or(f64::NAN) * 1024.0)
}

/// `df -Pk <dir>` line plus /proc/meminfo and /proc/loadavg from the project machine.
pub fn parse_host_stats(text: &str) -> Value {
    let mut out = Map::new();
    for line in text.split('\n') {
        if let Some(df) = DF.captures(line) {
            if !out.contains_key("disk") {
                out.insert("disk".into(), json!({"total": kb(&df[1]), "used": kb(&df[2]), "free": kb(&df[3]), "mount": &df[4]}));
            }
        }
        if let Some(m) = MEM.captures(line) {
            out.insert(if &m[1] == "MemTotal" { "memTotal" } else { "memAvailable" }.into(), kb(&m[2]));
        }
        if let Some(l) = LOAD.captures(line) {
            let f = |i: usize| n(l[i].parse::<f64>().unwrap_or(f64::NAN));
            out.insert("load".into(), json!([f(1), f(2), f(3)]));
        }
    }
    Value::Object(out)
}

pub fn host_stats_script(dir: &str) -> String {
    format!(
        "{{ df -Pk {} 2>/dev/null || df -Pk /; }} | tail -1; grep -E '^(MemTotal|MemAvailable):' /proc/meminfo 2>/dev/null; cat /proc/loadavg 2>/dev/null; true",
        shq(if dir.is_empty() { "/" } else { dir })
    )
}

/// First `n` UTF-16 units (JS `slice(0, n)`), enough for ids.
fn head(s: &str, k: usize) -> String {
    s.chars().take(k).collect()
}

pub fn container_info(c: &Value) -> Value {
    let id = util::js_string(util::get(c, "Id"));
    let first = util::get(c, "Names").get(0).filter(|v| util::truthy(v)).map(util::js_string);
    let name = first.unwrap_or_else(|| head(&id, 12));
    let name = name.strip_prefix('/').map(str::to_string).unwrap_or(name);
    let mut ports: Vec<String> = vec![];
    for p in util::get(c, "Ports").as_array().into_iter().flatten() {
        if !util::truthy(util::get(p, "PublicPort")) {
            continue;
        }
        let ip = util::s(p, "IP");
        let prefix = if !ip.is_empty() && ip != "0.0.0.0" && ip != "::" { format!("{ip}:") } else { String::new() };
        let s = format!(
            "{prefix}{}→{}/{}",
            util::js_string(util::get(p, "PublicPort")),
            util::js_string(util::get(p, "PrivatePort")),
            util::js_string(util::get(p, "Type"))
        );
        if !ports.contains(&s) {
            ports.push(s);
        }
    }
    let mounts: Vec<Value> = util::get(c, "Mounts")
        .as_array()
        .into_iter()
        .flatten()
        .map(|m| {
            json!({
                "type": util::get(m, "Type"),
                "name": util::s(m, "Name"),
                "source": util::get(m, "Source"),
                "destination": util::get(m, "Destination"),
            })
        })
        .collect();
    json!({
        "id": id,
        "name": name,
        "image": util::get(c, "Image"),
        "imageId": util::s(c, "ImageID"),
        "state": util::get(c, "State"), // created | running | paused | restarting | removing | exited | dead
        "status": util::get(c, "Status"),
        "created": n(jn(util::get(c, "Created")) * 1000.0),
        "ports": ports,
        "compose": util::s(util::get(c, "Labels"), "com.docker.compose.project"),
        "mounts": mounts,
    })
}

/// JS `encodeURIComponent`.
pub fn enc(s: &str) -> String {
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

/// `URLSearchParams` value encoding (application/x-www-form-urlencoded).
pub fn form_enc(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"*-._".contains(&b) {
            out.push(b as char);
        } else if b == b' ' {
            out.push('+');
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Copy of `src[key]` into `dst[as]` when present (JSON.stringify drops undefined).
fn pick(dst: &mut Map<String, Value>, src: &Value, key: &str, as_: &str) {
    if let Some(v) = src.get(key) {
        dst.insert(as_.into(), v.clone());
    }
}

/// Engine facts for the snapshot (`/info`).
pub fn engine_info(info: &Value) -> Value {
    let mut m = Map::new();
    for (k, a) in [
        ("Name", "name"),
        ("ServerVersion", "serverVersion"),
        ("OperatingSystem", "os"),
        ("KernelVersion", "kernel"),
        ("Architecture", "arch"),
        ("NCPU", "ncpu"),
        ("MemTotal", "memTotal"),
        ("DockerRootDir", "rootDir"),
        ("Driver", "driver"),
        ("Containers", "containers"),
        ("ContainersRunning", "running"),
        ("ContainersPaused", "paused"),
        ("ContainersStopped", "stopped"),
        ("Images", "images"),
    ] {
        pick(&mut m, info, k, a);
    }
    Value::Object(m)
}

/// `Date.parse` for Docker's RFC 3339 times, 0 when unreadable.
fn date_ms(v: &Value) -> i64 {
    v.as_str().and_then(|s| chrono::DateTime::parse_from_rfc3339(s).ok()).map(|d| d.timestamp_millis()).unwrap_or(0)
}

/// Disk usage for the snapshot (`/system/df`).
pub fn disk_usage(df: &Value) -> Value {
    if util::truthy(util::get(df, "error")) {
        return json!({"error": util::get(df, "error")});
    }
    let arr = |k: &str| util::get(df, k).as_array().cloned().unwrap_or_default();
    let images: Vec<Value> = arr("Images")
        .iter()
        .map(|im| {
            let tags: Vec<Value> = util::get(im, "RepoTags").as_array().into_iter().flatten().filter(|t| t.as_str() != Some("<none>:<none>")).cloned().collect();
            let mut m = Map::new();
            pick(&mut m, im, "Id", "id");
            m.insert("tags".into(), json!(tags));
            pick(&mut m, im, "Size", "size");
            pick(&mut m, im, "SharedSize", "shared");
            pick(&mut m, im, "Containers", "containers");
            m.insert("created".into(), n(jn(util::get(im, "Created")) * 1000.0));
            Value::Object(m)
        })
        .collect();
    let volumes: Vec<Value> = arr("Volumes")
        .iter()
        .map(|v| {
            let u = util::get(v, "UsageData");
            let has = util::truthy(u);
            let mut m = Map::new();
            pick(&mut m, v, "Name", "name");
            pick(&mut m, v, "Driver", "driver");
            pick(&mut m, v, "Mountpoint", "mountpoint");
            if has {
                pick(&mut m, u, "Size", "size");
                pick(&mut m, u, "RefCount", "refs");
            } else {
                m.insert("size".into(), json!(-1));
                m.insert("refs".into(), json!(-1));
            }
            m.insert("created".into(), json!(date_ms(util::get(v, "CreatedAt"))));
            let labels = util::get(v, "Labels");
            m.insert("labels".into(), if util::truthy(labels) { labels.clone() } else { json!({}) });
            Value::Object(m)
        })
        .collect();
    let sum = |k: &str, f: &str| arr(k).iter().map(|x| or0(util::get(x, f))).sum::<f64>();
    json!({
        "layersSize": n(or0(util::get(df, "LayersSize"))),
        "images": images,
        "volumes": volumes,
        "containersSize": n(sum("Containers", "SizeRw")),
        "buildCache": n(sum("BuildCache", "Size")),
    })
}

/// `{count, space}` from a prune response.
pub fn prune_result(r: &Value) -> Value {
    let truthy_arr = |k: &str| util::get(r, k).as_array().filter(|_| util::truthy(util::get(r, k))).cloned();
    let count = if let Some(a) = truthy_arr("ContainersDeleted") {
        a.len()
    } else if let Some(a) = truthy_arr("VolumesDeleted") {
        a.len()
    } else {
        util::get(r, "ImagesDeleted").as_array().map(|a| a.iter().filter(|x| util::truthy(util::get(x, "Deleted"))).count()).unwrap_or(0)
    };
    json!({"count": count, "space": n(or0(util::get(r, "SpaceReclaimed")))})
}

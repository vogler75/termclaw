//! Parsing of the monitor samples and the rates computed from two consecutive samples (port of the
//! parsing half of monitor.js).
use regex::Regex;
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap};
use std::sync::LazyLock;
use termclaw_core::util;

pub const MARK: &str = "@@TC ";
pub const SAMPLE_SEC: u32 = 2;
const MAX_PROCS: usize = 150;

/// Runs on the machine under sh. Static facts every 30th round, mounts every 5th (df can be slow on network mounts).
pub static SCRIPT: LazyLock<String> = LazyLock::new(|| {
    format!(
        r#"export LC_ALL=C
i=0
while :; do
echo '{m}BEGIN'
if [ $((i % 30)) -eq 0 ]; then
echo '{m}static'
echo "hostname=$(hostname 2>/dev/null)"
echo "kernel=$(uname -sr 2>/dev/null)"
echo "arch=$(uname -m 2>/dev/null)"
echo "clk=$(getconf CLK_TCK 2>/dev/null)"
echo "page=$(getconf PAGESIZE 2>/dev/null)"
echo "os=$(. /etc/os-release 2>/dev/null; echo "$PRETTY_NAME")"
echo "cpumodel=$(grep -m1 'model name' /proc/cpuinfo 2>/dev/null | cut -d: -f2)"
echo "user=$(id -un 2>/dev/null)"
echo '{m}blocks'
ls /sys/block 2>/dev/null
fi
echo '{m}uptime'
cat /proc/uptime 2>/dev/null
echo '{m}loadavg'
cat /proc/loadavg 2>/dev/null
echo '{m}stat'
grep '^cpu' /proc/stat 2>/dev/null
echo '{m}meminfo'
grep -E '^(MemTotal|MemFree|MemAvailable|Buffers|Cached|SwapTotal|SwapFree):' /proc/meminfo 2>/dev/null
echo '{m}diskstats'
cat /proc/diskstats 2>/dev/null
echo '{m}netdev'
cat /proc/net/dev 2>/dev/null
echo '{m}procstat'
cat /proc/[0-9]*/stat 2>/dev/null
echo '{m}ps'
ps -eo pid,user:24,args 2>/dev/null || ps -eo pid,user,args 2>/dev/null
if [ $((i % 5)) -eq 0 ]; then
echo '{m}df'
df -PkT 2>/dev/null || df -Pk 2>/dev/null
fi
echo '{m}END'
i=$((i + 1))
sleep {s}
done"#,
        m = MARK,
        s = SAMPLE_SEC
    )
});

/// Pseudo file systems that are not worth a row.
const PSEUDO_FS: &[&str] = &[
    "tmpfs", "devtmpfs", "squashfs", "overlay", "efivarfs", "ramfs", "proc", "sysfs", "cgroup", "cgroup2", "devpts", "securityfs", "debugfs",
    "tracefs", "configfs", "fusectl", "pstore", "bpf", "autofs", "mqueue", "hugetlbfs", "binfmt_misc", "nsfs", "rootfs", "fuse.lxcfs",
    "fuse.gvfsd-fuse",
];

macro_rules! re {
    ($name:ident, $pat:expr) => {
        static $name: LazyLock<Regex> = LazyLock::new(|| Regex::new($pat).unwrap());
    };
}
re!(WS, r"\s+");
re!(CPU_KEY, r"^cpu\d*$");
re!(MEMINFO, r"^(\w+):\s+(\d+)\s+kB");
re!(NETDEV, r"^\s*([^:\s]+):\s*(.*)$");
re!(PROCSTAT, r"^(\d+) \((.*)\) (\S) (.*)$");
re!(PS, r"^\s*(\d+)\s+(\S+)\s+(.*)$");
re!(DF_HEAD, r"(?i)^Filesystem\b");
re!(DIGITS, r"^\d+$");
re!(PLAIN_PSEUDO, r"^(tmpfs|devtmpfs|overlay|none|udev)$");
re!(SYS_MOUNT, r"^/(proc|sys|run/user|run/lock|dev)(/|$)");
re!(VIRT_DISK, r"^(loop|ram|zram|sr|fd)\d*$");

/// `Number(v)`, non-finite → 0 (JS `num`).
pub fn num(v: Option<&str>) -> f64 {
    let Some(v) = v else { return 0.0 };
    let t = v.trim();
    if t.is_empty() {
        return 0.0;
    }
    match t.parse::<f64>() {
        Ok(n) if n.is_finite() => n,
        _ => 0.0,
    }
}

/// JS `Math.max` / `Math.min` (NaN propagates).
fn jmax(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.max(b)
    }
}
fn jmin(a: f64, b: f64) -> f64 {
    if a.is_nan() || b.is_nan() {
        f64::NAN
    } else {
        a.min(b)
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
fn on(f: Option<f64>) -> Value {
    f.map(n).unwrap_or(Value::Null)
}

/// `str.split(/\s+/)`.
fn split_ws(s: &str) -> Vec<&str> {
    WS.split(s).collect()
}

/// Locale compare without options (case-insensitive first).
fn locale_cmp(a: &str, b: &str) -> std::cmp::Ordering {
    a.to_lowercase().cmp(&b.to_lowercase()).then_with(|| b.cmp(a))
}

pub fn split_sections(text: &str) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    let mut cur: Option<String> = None;
    for line in text.split('\n') {
        if let Some(rest) = line.strip_prefix(MARK) {
            let k = rest.trim().to_string();
            out.insert(k.clone(), vec![]);
            cur = Some(k);
            continue;
        }
        if let Some(c) = &cur {
            if !line.is_empty() {
                out.get_mut(c).unwrap().push(line.to_string());
            }
        }
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Disk {
    pub reads: f64,
    pub r_sectors: f64,
    pub writes: f64,
    pub w_sectors: f64,
    pub io_ms: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Net {
    pub rx: f64,
    pub rx_packets: f64,
    pub tx: f64,
    pub tx_packets: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Proc {
    pub pid: i64,
    pub comm: String,
    pub state: String,
    pub ticks: f64,
    pub threads: f64,
    pub start: f64,
    pub rss_pages: f64,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct PsInfo {
    pub user: String,
    pub args: String,
}

/// One parsed sample: raw counters.
#[derive(Clone, Debug, Default)]
pub struct Raw {
    pub at: i64,
    /// `{hostname, kernel, …, clk, page, blocks}`.
    pub static_: Option<Value>,
    pub uptime: f64,
    pub load: Option<Vec<f64>>,
    pub running: Option<Vec<f64>>,
    pub cpu: BTreeMap<String, Vec<f64>>,
    pub mem: HashMap<String, f64>,
    /// In the order of /proc/diskstats.
    pub disks: Vec<(String, Disk)>,
    pub net: Vec<(String, Net)>,
    /// In the order of the procstat section (a later duplicate replaces the earlier entry in place).
    pub procs: Vec<Proc>,
    pub ps: HashMap<i64, PsInfo>,
    pub mounts: Option<Vec<Value>>,
}

impl Raw {
    pub fn proc(&self, pid: i64) -> Option<&Proc> {
        self.procs.iter().find(|p| p.pid == pid)
    }
    fn disk(&self, name: &str) -> Option<&Disk> {
        self.disks.iter().find(|(n, _)| n == name).map(|(_, d)| d)
    }
    fn net_of(&self, name: &str) -> Option<&Net> {
        self.net.iter().find(|(n, _)| n == name).map(|(_, d)| d)
    }
}

fn upsert<T>(v: &mut Vec<(String, T)>, k: &str, val: T) {
    match v.iter_mut().find(|(n, _)| n == k) {
        Some(e) => e.1 = val,
        None => v.push((k.to_string(), val)),
    }
}

/// One sample (text between BEGIN and END) into raw counters.
pub fn parse_sample(text: &str) -> Raw {
    let s = split_sections(text);
    let mut raw = Raw { at: util::now_ms(), ..Default::default() };
    if let Some(st) = s.get("static") {
        let mut m = Map::new();
        for l in st {
            if let Some(i) = l.find('=').filter(|&i| i > 0) {
                m.insert(l[..i].to_string(), json!(l[i + 1..].trim()));
            }
        }
        let clk = num(m.get("clk").and_then(Value::as_str));
        let page = num(m.get("page").and_then(Value::as_str));
        m.insert("clk".into(), n(if clk != 0.0 { clk } else { 100.0 }));
        m.insert("page".into(), n(if page != 0.0 { page } else { 4096.0 }));
        m.insert("blocks".into(), json!(s.get("blocks").cloned().unwrap_or_default()));
        raw.static_ = Some(Value::Object(m));
    }
    raw.uptime = s.get("uptime").and_then(|u| u.first()).map(|l| num(split_ws(l).first().copied())).unwrap_or(0.0);
    if let Some(l) = s.get("loadavg").and_then(|u| u.first()) {
        let f = split_ws(l);
        raw.load = Some(f.iter().take(3).map(|x| num(Some(x))).collect());
        raw.running = Some(f.get(3).copied().unwrap_or("").split('/').map(|x| num(Some(x))).collect());
    }
    for l in s.get("stat").into_iter().flatten() {
        let f = split_ws(l.trim());
        if CPU_KEY.is_match(f[0]) {
            raw.cpu.insert(f[0].to_string(), f[1..].iter().map(|x| num(Some(x))).collect());
        }
    }
    for l in s.get("meminfo").into_iter().flatten() {
        if let Some(m) = MEMINFO.captures(l) {
            raw.mem.insert(m[1].to_string(), num(Some(&m[2])) * 1024.0);
        }
    }
    for l in s.get("diskstats").into_iter().flatten() {
        let f = split_ws(l.trim());
        if f.len() < 14 {
            continue;
        }
        let g = |i: usize| num(f.get(i).copied());
        upsert(&mut raw.disks, f[2], Disk { reads: g(3), r_sectors: g(5), writes: g(7), w_sectors: g(9), io_ms: g(12) });
    }
    for l in s.get("netdev").into_iter().flatten() {
        let Some(m) = NETDEV.captures(l) else { continue };
        let f: Vec<f64> = split_ws(m[2].trim()).iter().map(|x| num(Some(x))).collect();
        let g = |i: usize| f.get(i).copied().unwrap_or(f64::NAN);
        upsert(&mut raw.net, &m[1], Net { rx: g(0), rx_packets: g(1), tx: g(8), tx_packets: g(9) });
    }
    for l in s.get("procstat").into_iter().flatten() {
        let Some(m) = PROCSTAT.captures(l) else { continue };
        let r: Vec<&str> = m[4].split(' ').collect();
        let g = |i: usize| num(r.get(i).copied());
        let pid = num(Some(&m[1])) as i64;
        let p = Proc { pid, comm: m[2].to_string(), state: m[3].to_string(), ticks: g(10) + g(11), threads: g(16), start: g(18), rss_pages: g(20) };
        match raw.procs.iter_mut().find(|x| x.pid == pid) {
            Some(e) => *e = p,
            None => raw.procs.push(p),
        }
    }
    for l in s.get("ps").into_iter().flatten() {
        if let Some(m) = PS.captures(l) {
            raw.ps.insert(num(Some(&m[1])) as i64, PsInfo { user: m[2].to_string(), args: m[3].to_string() });
        }
    }
    if let Some(df) = s.get("df") {
        raw.mounts = Some(parse_df(df));
    }
    raw
}

/// `df -PkT` (or `df -Pk` without type) into mount rows; pseudo file systems are left out.
pub fn parse_df<S: AsRef<str>>(lines: &[S]) -> Vec<Value> {
    let mut rows: Vec<(String, Value)> = vec![];
    for l in lines {
        let l = l.as_ref();
        if DF_HEAD.is_match(l) {
            continue;
        }
        let f = split_ws(l.trim());
        let (fs, ty, total, used, avail, mount) = if f.len() >= 7 && DIGITS.is_match(f[2]) {
            (f[0], f[1], f[2], f[3], f[4], f[6..].join(" "))
        } else if f.len() >= 6 && DIGITS.is_match(f[1]) {
            (f[0], "", f[1], f[2], f[3], f[5..].join(" "))
        } else {
            continue;
        };
        if PSEUDO_FS.contains(&ty) || (ty.is_empty() && PLAIN_PSEUDO.is_match(fs)) {
            continue;
        }
        if SYS_MOUNT.is_match(&mount) && mount != "/dev/shm" && ty != "zfs" {
            continue;
        }
        let (total, used, avail) = (num(Some(total)) * 1024.0, num(Some(used)) * 1024.0, num(Some(avail)) * 1024.0);
        if total == 0.0 {
            continue;
        }
        let denom = if used + avail != 0.0 { used + avail } else { total };
        let pct = (used / denom * 100.0 + 0.5).floor();
        rows.push((
            mount.clone(),
            json!({"fs": fs, "type": ty, "mount": mount, "total": n(total), "used": n(used), "free": n(avail), "pct": n(pct)}),
        ));
    }
    rows.sort_by(|a, b| locale_cmp(&a.0, &b.0));
    rows.into_iter().map(|(_, v)| v).collect()
}

fn at(t: &[f64], i: usize) -> f64 {
    t.get(i).copied().unwrap_or(f64::NAN)
}
fn or0(v: f64) -> f64 {
    if v.is_nan() {
        0.0
    } else {
        v
    }
}
fn cpu_total(t: &[f64]) -> f64 {
    t.iter().take(8).sum()
}
/// All but idle and iowait.
fn cpu_busy(t: &[f64]) -> f64 {
    cpu_total(t) - or0(at(t, 3)) - or0(at(t, 4))
}

/// CPU usage from two `/proc/stat` lines: `{total, user, system, iowait, steal}` in percent.
pub fn cpu_usage(prev: Option<&[f64]>, cur: Option<&[f64]>) -> Option<Value> {
    let (prev, cur) = (prev?, cur?);
    let d: Vec<f64> = cur.iter().enumerate().map(|(i, v)| v - or0(at(prev, i))).collect();
    let total = cpu_total(&d);
    if total <= 0.0 {
        return None;
    }
    let pct = |v: f64| jmax(0.0, jmin(100.0, (v / total) * 100.0));
    Some(json!({
        "total": n(pct(cpu_busy(&d))),
        "user": n(pct(at(&d, 0) + at(&d, 1))),
        "system": n(pct(at(&d, 2) + at(&d, 5) + at(&d, 6))),
        "iowait": n(pct(at(&d, 4))),
        "steal": n(pct(or0(at(&d, 7)))),
    }))
}

/// Whole disks only: the names under /sys/block (partitions are not listed there).
pub fn disk_rates(prev: Option<&Raw>, cur: &Raw, dt: f64, blocks: &[String]) -> Vec<Value> {
    let mut out: Vec<(String, Value)> = vec![];
    for (name, c) in &cur.disks {
        if !blocks.is_empty() && !blocks.contains(name) {
            continue;
        }
        if VIRT_DISK.is_match(name) {
            continue;
        }
        let p = prev.and_then(|p| p.disk(name));
        let v = match p {
            Some(p) if dt > 0.0 => json!({
                "name": name,
                "readBps": n(jmax(0.0, (c.r_sectors - p.r_sectors) * 512.0 / dt)),
                "writeBps": n(jmax(0.0, (c.w_sectors - p.w_sectors) * 512.0 / dt)),
                "readIops": n(jmax(0.0, (c.reads - p.reads) / dt)),
                "writeIops": n(jmax(0.0, (c.writes - p.writes) / dt)),
                "util": n(jmax(0.0, jmin(100.0, (c.io_ms - p.io_ms) / (dt * 10.0)))),
            }),
            _ => json!({"name": name, "readBps": null, "writeBps": null, "readIops": null, "writeIops": null, "util": null}),
        };
        out.push((name.clone(), v));
    }
    out.sort_by(|a, b| util::natural_cmp(&a.0, &b.0));
    out.into_iter().map(|(_, v)| v).collect()
}

pub fn net_rates(prev: Option<&Raw>, cur: &Raw, dt: f64) -> Vec<Value> {
    let mut out: Vec<(String, Value)> = vec![];
    for (name, c) in &cur.net {
        if name == "lo" {
            continue;
        }
        let p = prev.and_then(|p| p.net_of(name));
        let v = match p {
            Some(p) if dt > 0.0 => json!({
                "name": name,
                "rxBps": n(jmax(0.0, (c.rx - p.rx) / dt)),
                "txBps": n(jmax(0.0, (c.tx - p.tx) / dt)),
                "rxTotal": n(c.rx),
                "txTotal": n(c.tx),
            }),
            _ => json!({"name": name, "rxBps": null, "txBps": null, "rxTotal": n(c.rx), "txTotal": n(c.tx)}),
        };
        out.push((name.clone(), v));
    }
    out.sort_by(|a, b| locale_cmp(&a.0, &b.0));
    out.into_iter().map(|(_, v)| v).collect()
}

/// Programs with CPU % (of one core, like top) from the tick delta, memory from RSS. The busiest by CPU and by memory.
pub fn process_list(prev: Option<&Raw>, cur: &Raw, dt: f64, clk: f64, page: f64, mem_total: f64) -> Value {
    struct Row {
        pid: i64,
        cpu: Option<f64>,
        mem: f64,
        v: Value,
    }
    let mut rows: Vec<Row> = vec![];
    for c in &cur.procs {
        let p = prev.and_then(|p| p.proc(c.pid));
        let cpu = match p {
            Some(p) if p.start == c.start && dt > 0.0 => Some(jmax(0.0, ((c.ticks - p.ticks) / clk / dt) * 100.0)),
            _ => None,
        };
        let info = cur.ps.get(&c.pid);
        let mem = c.rss_pages * page;
        let args = info.map(|i| i.args.clone()).filter(|a| !a.is_empty()).unwrap_or_else(|| format!("[{}]", c.comm));
        let cmd: String = args.encode_utf16().take(300).collect::<Vec<u16>>().pipe(|u| String::from_utf16_lossy(&u));
        let v = json!({
            "pid": c.pid,
            "user": info.map(|i| i.user.as_str()).unwrap_or(""),
            "cmd": cmd,
            "name": c.comm,
            "state": c.state,
            "threads": n(c.threads),
            "cpu": on(cpu),
            "mem": n(mem),
            "memPct": if mem_total != 0.0 { n(mem / mem_total * 100.0) } else { Value::Null },
        });
        rows.push(Row { pid: c.pid, cpu, mem, v });
    }
    let total = rows.len();
    let key = |r: &Row| r.cpu.filter(|c| !c.is_nan()).unwrap_or(0.0);
    let mut by_cpu: Vec<&Row> = rows.iter().collect();
    by_cpu.sort_by(|a, b| key(b).partial_cmp(&key(a)).unwrap_or(std::cmp::Ordering::Equal));
    by_cpu.truncate(MAX_PROCS);
    let mut by_mem: Vec<&Row> = rows.iter().collect();
    by_mem.sort_by(|a, b| b.mem.partial_cmp(&a.mem).unwrap_or(std::cmp::Ordering::Equal));
    by_mem.truncate(MAX_PROCS);
    let mut keep: Vec<&Row> = vec![];
    for r in by_cpu.into_iter().chain(by_mem) {
        if !keep.iter().any(|k| k.pid == r.pid) {
            keep.push(r);
        }
    }
    json!({"total": total, "list": keep.into_iter().map(|r| r.v.clone()).collect::<Vec<_>>()})
}

trait Pipe: Sized {
    fn pipe<R>(self, f: impl FnOnce(Self) -> R) -> R {
        f(self)
    }
}
impl<T> Pipe for T {}

/// What persists between samples: the static facts and the mounts (both arrive only every few rounds).
#[derive(Clone, Debug, Default)]
pub struct MonState {
    pub static_: Option<Value>,
    pub mounts: Vec<Value>,
}

/// Next snapshot from the previous raw sample and the new one.
pub fn build_snapshot(prev: Option<&Raw>, cur: &Raw, state: &MonState) -> Value {
    let dt = prev.map(|p| cur.uptime - p.uptime).unwrap_or(0.0);
    let empty = json!({});
    let st = state.static_.as_ref().unwrap_or(&empty);
    let mem = |k: &str| cur.mem.get(k).copied();
    let mem0 = |k: &str| mem(k).unwrap_or(0.0);
    let mut cores: Vec<&String> = cur.cpu.keys().filter(|k| *k != "cpu").collect();
    cores.sort_by(|a, b| num(Some(&a[3..])).partial_cmp(&num(Some(&b[3..]))).unwrap_or(std::cmp::Ordering::Equal));
    let usage = |k: &str| cpu_usage(prev.and_then(|p| p.cpu.get(k)).map(Vec::as_slice), cur.cpu.get(k).map(Vec::as_slice));
    let swap_total = mem0("SwapTotal");
    let sv = |k: &str| util::s(st, k).to_string();
    let stn = |k: &str, d: f64| util::js_number(util::get(st, k)).filter(|x| *x != 0.0 && !x.is_nan()).unwrap_or(d);
    let blocks: Vec<String> = util::get(st, "blocks")
        .as_array()
        .map(|a| a.iter().filter_map(|x| x.as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let mut cpu = usage("cpu").unwrap_or_else(|| json!({"total": null, "user": null, "system": null, "iowait": null, "steal": null}));
    cpu["cores"] = json!(cores.iter().map(|k| usage(k).map(|u| u["total"].clone()).unwrap_or(Value::Null)).collect::<Vec<_>>());
    let available = match mem("MemAvailable") {
        Some(a) => a,
        None => mem0("MemFree") + mem0("Buffers") + mem0("Cached"),
    };
    let arr = |v: &Option<Vec<f64>>| v.as_ref().map(|v| json!(v.iter().map(|x| n(*x)).collect::<Vec<_>>())).unwrap_or(Value::Null);
    json!({
        "ok": true,
        "error": null,
        "loading": false,
        "updatedAt": cur.at,
        "info": {
            "hostname": sv("hostname"), "os": sv("os"), "kernel": sv("kernel"), "arch": sv("arch"), "user": sv("user"),
            "cpuModel": sv("cpumodel"), "cores": cores.len(), "uptime": n(cur.uptime), "load": arr(&cur.load), "running": arr(&cur.running),
        },
        "cpu": cpu,
        "mem": {
            "total": n(mem0("MemTotal")),
            "available": n(available),
            "free": n(mem0("MemFree")), "buffers": n(mem0("Buffers")), "cached": n(mem0("Cached")),
            "swapTotal": n(swap_total), "swapUsed": n(swap_total - mem0("SwapFree")),
        },
        "disks": disk_rates(prev, cur, dt, &blocks),
        "net": net_rates(prev, cur, dt),
        "mounts": state.mounts,
        "procs": process_list(prev, cur, dt, stn("clk", 100.0), stn("page", 4096.0), mem0("MemTotal")),
    })
}

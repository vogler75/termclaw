use super::parse::*;
use super::*;
use termclaw_core::{core::CliOptions, platform::HeadlessPlatform};

struct O {
    up: u32,
    cpu: &'static str,
    cpu1idle: u32,
    rs: u32,
    ws: u32,
    io: u32,
    rx: u32,
    tx: u32,
    ticks: u32,
    rss: u32,
}

fn sample(o: &O) -> String {
    format!(
        "@@TC static
hostname=nuc3
kernel=Linux 6.1.0
arch=x86_64
clk=100
page=4096
os=Debian GNU/Linux 12
cpumodel= Intel(R) Core(TM) i5
user=bob
@@TC blocks
sda
nvme0n1
@@TC uptime
{up} 100.00
@@TC loadavg
0.50 0.40 0.30 2/300 1234
@@TC stat
cpu  {cpu}
cpu0 {cpu}
cpu1 100 0 100 {cpu1idle} 0 0 0 0 0 0
@@TC meminfo
MemTotal:       8000000 kB
MemFree:        1000000 kB
MemAvailable:   4000000 kB
Buffers:         100000 kB
Cached:         2000000 kB
SwapTotal:      1000000 kB
SwapFree:        750000 kB
@@TC diskstats
   8       0 sda 100 0 {rs} 5 50 0 {ws} 7 0 {io} 12
   8       1 sda1 100 0 100 5 50 0 100 7 0 10 12
   7       0 loop0 1 0 1 0 0 0 0 0 0 0 0
@@TC netdev
Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo: 1000 10 0 0 0 0 0 0 1000 10 0 0 0 0 0 0
  eth0: {rx} 20 0 0 0 0 0 0 {tx} 30 0 0 0 0 0 0
@@TC procstat
10 (my app) S 1 10 10 0 -1 4194560 100 0 0 0 {ticks} 0 0 0 20 0 3 0 5000 1000000 {rss} 18446744073709551615
11 (idle) S 1 11 11 0 -1 4194560 100 0 0 0 5 0 0 0 20 0 1 0 6000 1000000 10 18446744073709551615
@@TC ps
    PID USER                     COMMAND
     10 bob                      /usr/bin/my app --flag
     11 root                     /sbin/idle
@@TC df
Filesystem     Type     1024-blocks     Used Available Capacity Mounted on
/dev/sda1      ext4         1000000   400000    600000      40% /
tmpfs          tmpfs           1000        0      1000       0% /run
/dev/sdb1      xfs          2000000  1900000    100000      95% /data disk
",
        up = o.up,
        cpu = o.cpu,
        cpu1idle = o.cpu1idle,
        rs = o.rs,
        ws = o.ws,
        io = o.io,
        rx = o.rx,
        tx = o.tx,
        ticks = o.ticks,
        rss = o.rss
    )
}

fn ab() -> (Raw, Raw) {
    let a = parse_sample(&sample(&O { up: 1000, cpu: "1000 0 500 8000 100 0 0 0 0 0", cpu1idle: 800, rs: 1000, ws: 2000, io: 100, rx: 5000, tx: 7000, ticks: 100, rss: 500 }));
    let b = parse_sample(&sample(&O { up: 1002, cpu: "1100 0 600 8100 100 0 0 0 0 0", cpu1idle: 900, rs: 3000, ws: 6000, io: 300, rx: 9000, tx: 8000, ticks: 160, rss: 600 }));
    (a, b)
}

fn f(v: &Value) -> f64 {
    v.as_f64().unwrap()
}

#[test]
fn sample_parsing() {
    let (a, _) = ab();
    let st = a.static_.as_ref().unwrap();
    assert_eq!(st["hostname"], "nuc3");
    assert_eq!(st["cpumodel"], "Intel(R) Core(TM) i5");
    assert_eq!(st["blocks"], json!(["sda", "nvme0n1"]));
    assert_eq!(a.uptime, 1000.0);
    assert_eq!(a.load, Some(vec![0.5, 0.4, 0.3]));
    assert_eq!(a.running, Some(vec![2.0, 300.0]));
    assert_eq!(a.mem["MemTotal"], 8000000.0 * 1024.0);
    let p = a.proc(10).unwrap();
    assert_eq!(p.comm, "my app");
    assert_eq!(p.ticks, 100.0);
    assert_eq!(p.threads, 3.0);
    assert_eq!(a.ps[&10].args, "/usr/bin/my app --flag");
    assert_eq!(a.net.iter().find(|(n, _)| n == "eth0").unwrap().1.rx, 5000.0);
}

#[test]
fn df_rows_skip_pseudo_fs_and_keep_mount_names_with_spaces() {
    let (a, _) = ab();
    let m = a.mounts.as_ref().unwrap();
    assert_eq!(m.iter().map(|m| m["mount"].as_str().unwrap()).collect::<Vec<_>>(), vec!["/", "/data disk"]);
    assert_eq!(m[1]["pct"], 95);
    assert_eq!(m[0]["total"], 1000000i64 * 1024);
    let plain = parse_df(&["Filesystem 1024-blocks Used Available Capacity Mounted on", "/dev/root 1000 400 600 40% /", "tmpfs 10 0 10 0% /tmp"]);
    assert_eq!(plain.iter().map(|m| m["mount"].as_str().unwrap()).collect::<Vec<_>>(), vec!["/"]);
}

#[test]
fn rates_from_two_samples() {
    let (a, b) = ab();
    let state = MonState { static_: a.static_.clone(), mounts: a.mounts.clone().unwrap() };
    let s = build_snapshot(Some(&a), &b, &state);
    assert_eq!(s["info"]["hostname"], "nuc3");
    assert_eq!(s["info"]["cores"], 2);
    assert!((f(&s["cpu"]["total"]) - 200.0 / 3.0).abs() < 0.01, "{}", s["cpu"]["total"]);
    assert_eq!(s["cpu"]["cores"].as_array().unwrap().len(), 2);
    assert_eq!(s["mem"]["available"], 4000000i64 * 1024);
    assert_eq!(s["mem"]["swapUsed"], 250000i64 * 1024);
    let disks = s["disks"].as_array().unwrap();
    assert_eq!(disks.iter().map(|d| d["name"].as_str().unwrap()).collect::<Vec<_>>(), vec!["sda"]);
    assert_eq!(f(&disks[0]["readBps"]), (2000.0 * 512.0) / 2.0);
    assert_eq!(f(&disks[0]["writeBps"]), (4000.0 * 512.0) / 2.0);
    assert_eq!(f(&disks[0]["util"]), 10.0);
    let net = s["net"].as_array().unwrap();
    assert_eq!(net.iter().map(|d| d["name"].as_str().unwrap()).collect::<Vec<_>>(), vec!["eth0"]);
    assert_eq!(f(&net[0]["rxBps"]), 2000.0);
    assert_eq!(f(&net[0]["txBps"]), 500.0);
    let app = s["procs"]["list"].as_array().unwrap().iter().find(|r| r["pid"] == 10).unwrap().clone();
    assert!((f(&app["cpu"]) - 30.0).abs() < 0.01);
    assert_eq!(app["user"], "bob");
    assert_eq!(app["mem"], 600 * 4096);
    assert_eq!(s["procs"]["total"], 2);
    assert_eq!(s["mounts"].as_array().unwrap().len(), 2);
}

#[test]
fn first_sample_has_no_rates_yet() {
    let (a, _) = ab();
    let state = MonState { static_: a.static_.clone(), mounts: a.mounts.clone().unwrap() };
    let s = build_snapshot(None, &a, &state);
    assert_eq!(s["cpu"]["total"], Value::Null);
    assert_eq!(s["disks"][0]["readBps"], Value::Null);
    assert_eq!(s["procs"]["list"].as_array().unwrap().iter().find(|r| r["pid"] == 10).unwrap()["cpu"], Value::Null);
    assert_eq!(cpu_usage(None, Some(&[1.0, 2.0])), None);
}

#[test]
fn runs_the_script_through_sh_on_the_project_machine() {
    let ssh = monitor_spec(&json!({"type": "ssh", "host": "dev1", "user": "bob", "port": 2200}), None).unwrap();
    assert_eq!(ssh.file, "ssh");
    assert!(ssh.args.last().unwrap().starts_with("exec sh -c '"));
    assert!(ssh.args.iter().any(|a| a == "bob@dev1"));
    let wsl = monitor_spec(&json!({"type": "wsl", "wslDistro": "Ubuntu"}), None).unwrap();
    assert_eq!(wsl.args[..4], ["-d", "Ubuntu", "--exec", "bash"]);
    assert!(SCRIPT.contains("/proc/diskstats"));
    assert!(SCRIPT.contains("echo '@@TC BEGIN'") && SCRIPT.contains("sleep 2\ndone"));
}

#[test]
fn only_for_linux_machines() {
    assert_eq!(unsupported(&json!({"type": "ssh"})), None);
    assert_eq!(unsupported(&json!({"type": "wsl"})), None);
    assert_eq!(unsupported(&json!({"type": "local"})).is_some(), std::env::consts::OS != "linux");
    assert!(unsupported_on(&json!({"type": "local"}), "macos").is_some());
    assert_eq!(unsupported_on(&json!({"type": "local"}), "linux"), None);
}

fn core() -> (tempfile::TempDir, Arc<Core>) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    let d = tempfile::tempdir().unwrap();
    let c = Core::new(d.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[register]);
    (d, c)
}

#[tokio::test]
async fn api_errors_and_failure_event() {
    let (_d, c) = core();
    assert_eq!(api::dispatch(&c, "monitorWatch", vec![json!("nope")]).await, Err("Unknown project".into()));
    let off = c.store().save_project(&json!({"name": "off", "type": "ssh", "host": "dev1"}));
    let id = off["id"].as_str().unwrap().to_string();
    assert_eq!(api::dispatch(&c, "monitorWatch", vec![json!(id)]).await, Err("The monitor is not enabled for this project".into()));
    assert_eq!(api::dispatch(&c, "monitorUnwatch", vec![json!(id)]).await, Ok(Value::Null));

    // A Windows target can never be monitored: watching reports the error right away.
    let mut rx = c.events.subscribe();
    let win = c.store().save_project(&json!({"name": "win", "type": "ssh", "host": "w1", "remoteOs": "windows", "monitor": {"enabled": true}}));
    let wid = win["id"].as_str().unwrap().to_string();
    let snap = api::dispatch(&c, "monitorWatch", vec![json!(wid)]).await.unwrap();
    if termclaw_core::connect::windows_target(&win) {
        assert_eq!(snap["error"], "The monitor needs a Linux machine; this project connects to Windows.");
        assert_eq!(snap["ok"], false);
        let e = loop {
            let e = rx.recv().await.unwrap();
            if e.channel == "monitor:update" {
                break e;
            }
        };
        assert_eq!(e.payload["projectId"], json!(wid));
    }
    let r = api::dispatch(&c, "monitorRefresh", vec![json!(wid)]).await.unwrap();
    assert_eq!(r["ok"], false);
    c.fire("monitor:reset", &json!(wid));
    c.fire("project:deleting", &json!(wid));
    c.shutdown();
}

#[tokio::test]
async fn loop_parses_stdout_samples_and_reports_the_exit() {
    let (_d, c) = core();
    let text = sample(&O { up: 1000, cpu: "1000 0 500 8000 100 0 0 0 0 0", cpu1idle: 800, rs: 1000, ws: 2000, io: 100, rx: 5000, tx: 7000, ticks: 100, rss: 500 });
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("out.txt");
    std::fs::write(&file, format!("noise\n@@TC BEGIN\n{text}@@TC END\n")).unwrap();
    #[cfg(windows)]
    let spec = Spec::new(
        "cmd",
        vec![
            "/C".into(),
            "type".into(),
            file.to_string_lossy().into_owned(),
            "&".into(),
            "echo".into(),
            "ssh:".into(),
            "connect".into(),
            "failed>&2".into(),
            "&".into(),
            "exit".into(),
            "3".into(),
        ],
    );
    #[cfg(not(windows))]
    let spec = {
        let script = format!("cat {}; echo 'ssh: connect failed' >&2; exit 3", shq(&file.to_string_lossy()));
        Spec::new("sh", vec!["-c".into(), script])
    };
    let m = ProjectMonitor::new("p1");
    {
        let mut s = m.lock();
        s.watchers = 1;
        s.proc_gen = 7;
    }
    let mut rx = c.events.subscribe();
    run_loop(Arc::downgrade(&m), Arc::downgrade(&c), 7, spec).await;
    let mut snaps = vec![];
    while let Ok(e) = rx.try_recv() {
        if e.channel == "monitor:update" {
            snaps.push(e.payload["snap"].clone());
        }
    }
    assert_eq!(snaps.len(), 2);
    assert_eq!(snaps[0]["ok"], true);
    assert_eq!(snaps[0]["info"]["hostname"], "nuc3");
    assert_eq!(snaps[1]["ok"], false);
    assert_eq!(snaps[1]["error"], "ssh: connect failed");
    assert_eq!(snaps[1]["info"]["hostname"], "nuc3");

    // A missing program reports "<file> not found".
    m.lock().proc_gen = 8;
    run_loop(Arc::downgrade(&m), Arc::downgrade(&c), 8, Spec::new("/nonexistent/termclaw-x", vec![])).await;
    assert_eq!(m.snap()["error"], "/nonexistent/termclaw-x not found");
}

use super::*;
use crate::parse::*;
use std::path::Path;
use termclaw_core::{connect::Spec, core::CliOptions, platform::HeadlessPlatform};

fn frame(stream: u8, text: &str) -> Vec<u8> {
    let mut v = vec![stream, 0, 0, 0];
    v.extend_from_slice(&(text.len() as u32).to_be_bytes());
    v.extend_from_slice(text.as_bytes());
    v
}

#[test]
fn dial_stdio_command_per_connection_type() {
    let ssh = dial_spec(&json!({"type": "ssh", "host": "dev1", "user": "bob", "port": 2200, "docker": {"command": ""}}), None).unwrap();
    assert!(ssh.file == "ssh" || ssh.file == "ssh.exe");
    assert_eq!(ssh.args[..4], ["-o", "BatchMode=yes", "-o", "ConnectTimeout=10"]);
    assert!(ssh.args.iter().any(|a| a == "bob@dev1") && ssh.args.iter().any(|a| a == "2200"));
    assert_eq!(ssh.args.last().unwrap(), "'docker' 'system' 'dial-stdio'");

    let wsl = dial_spec(&json!({"type": "wsl", "wslDistro": "Ubuntu", "docker": {"command": "/usr/local/bin/docker"}}), None).unwrap();
    assert_eq!(wsl.file, "wsl.exe");
    assert_eq!(wsl.args, ["-d", "Ubuntu", "--exec", "/usr/local/bin/docker", "system", "dial-stdio"]);

    let local = dial_spec_on(&json!({"type": "local", "docker": {"enabled": true}}), None, "linux").unwrap();
    assert_eq!(local.file, "docker");
    assert_eq!(local.args, ["system", "dial-stdio"]);
    assert!(local.env.is_none());
    let mac = dial_spec_on(&json!({"type": "local", "docker": {"command": "  podman  --remote "}}), None, "macos").unwrap();
    assert_eq!((mac.file.as_str(), mac.args.clone()), ("podman", vec!["--remote".to_string(), "system".into(), "dial-stdio".into()]));
    assert!(mac.env.unwrap()[0].1.ends_with(":/usr/local/bin:/opt/homebrew/bin"));

    let win = dial_spec(&json!({"type": "ssh", "host": "w", "remoteOs": "windows", "docker": {"enabled": true}}), None);
    assert!(win.is_err());
}

#[test]
fn log_frames_split_chunks_reassembled() {
    let all: Vec<u8> = [frame(1, "out 1\n"), frame(2, "err 1\n"), frame(1, "out 2\n")].concat();
    let mut d = FrameDecoder::default();
    let s = d.push(&all[..5]) + &d.push(&all[5..17]) + &d.push(&all[17..]);
    assert_eq!(s, "out 1\nerr 1\nout 2\n");
}

#[test]
fn cpu_and_memory_like_docker_stats() {
    let s = |total: i64, system: i64| json!({"cpu_stats": {"cpu_usage": {"total_usage": total}, "system_cpu_usage": system, "online_cpus": 4}});
    assert_eq!(cpu_percent(None, Some(&s(1, 1))), None);
    assert_eq!(cpu_percent(Some(&s(100, 1000)), Some(&s(150, 2000))), Some(20.0)); // 50/1000 * 4 CPUs
    assert_eq!(cpu_percent(Some(&s(150, 1000)), Some(&s(100, 2000))), None);
    assert_eq!(mem_usage(&json!({"memory_stats": {"usage": 1000, "stats": {"inactive_file": 300}}})), Some(700.0));
    assert_eq!(mem_usage(&json!({"memory_stats": {"usage": 1000, "stats": {"cache": 100}}})), Some(900.0));
    assert_eq!(mem_usage(&json!({"memory_stats": {}})), None);
    let st = json!({"networks": {"eth0": {"rx_bytes": 10, "tx_bytes": 5}, "eth1": {"rx_bytes": 1}},
        "blkio_stats": {"io_service_bytes_recursive": [{"op": "Read", "value": 7}, {"op": "write", "value": 3}, {"op": "Total", "value": 10}]}});
    assert_eq!(sum_net(&st), json!({"rx": 11, "tx": 5}));
    assert_eq!(sum_blk(&st), json!({"read": 7, "write": 3}));
}

#[test]
fn host_stats_df_meminfo_loadavg() {
    let h = parse_host_stats("/dev/sdd 1055762868 16551016 985508380 2% /var/lib/docker\nMemTotal:       32648844 kB\nMemAvailable:   31798496 kB\n0.03 0.05 0.01 1/341 808\n");
    assert_eq!(h["disk"], json!({"total": 1055762868i64 * 1024, "used": 16551016i64 * 1024, "free": 985508380i64 * 1024, "mount": "/var/lib/docker"}));
    assert_eq!(h["memTotal"], json!(32648844i64 * 1024));
    assert_eq!(h["memAvailable"], json!(31798496i64 * 1024));
    assert_eq!(h["load"], json!([0.03, 0.05, 0.01]));
    assert_eq!(parse_host_stats(""), json!({}));
    assert!(host_stats_script("").starts_with("{ df -Pk '/' 2>/dev/null"));
}

#[test]
fn container_list_entry() {
    let c = container_info(&json!({
        "Id": "abc", "Names": ["/web-1"], "Image": "nginx", "State": "running", "Status": "Up 2 hours", "Created": 1700000000,
        "Ports": [{"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}, {"IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}, {"PrivatePort": 443, "Type": "tcp"}, {"IP": "127.0.0.1", "PrivatePort": 22, "PublicPort": 2222, "Type": "tcp"}],
        "Labels": {"com.docker.compose.project": "shop"}, "Mounts": [{"Type": "volume", "Name": "data", "Source": "/var/lib/docker/volumes/data/_data", "Destination": "/data"}],
    }));
    assert_eq!(c["name"], "web-1");
    assert_eq!(c["ports"], json!(["8080→80/tcp", "127.0.0.1:2222→22/tcp"]));
    assert_eq!(c["compose"], "shop");
    assert_eq!(c["imageId"], "");
    assert_eq!(c["created"], json!(1700000000000i64));
    assert_eq!(c["mounts"][0], json!({"type": "volume", "name": "data", "source": "/var/lib/docker/volumes/data/_data", "destination": "/data"}));
    let bare = container_info(&json!({"Id": "0123456789abcdef", "Created": 1}));
    assert_eq!(bare["name"], "0123456789ab");
    assert_eq!(bare["ports"], json!([]));
}

#[test]
fn shell_command_prefers_bash_without_dollar() {
    let cmd = exec_command(&json!({"docker": {"command": ""}}), "web-1");
    assert_eq!(cmd, "docker exec -it web-1 sh -c \"if command -v bash >/dev/null; then exec bash; else exec sh; fi\"");
    assert!(!cmd.contains('$'));
}

#[test]
fn snapshot_parts_info_df_prune() {
    let df = disk_usage(&json!({
        "LayersSize": 100,
        "Images": [{"Id": "sha256:1", "RepoTags": ["<none>:<none>", "app:1"], "Size": 5, "SharedSize": 1, "Containers": 2, "Created": 10}],
        "Volumes": [{"Name": "v", "Driver": "local", "Mountpoint": "/m", "UsageData": {"Size": 3, "RefCount": 1}, "CreatedAt": "2024-01-02T03:04:05Z", "Labels": null},
                    {"Name": "w", "Driver": "local", "Mountpoint": "/w", "CreatedAt": "bad"}],
        "Containers": [{"SizeRw": 4}, {}],
        "BuildCache": [{"Size": 6}],
    }));
    assert_eq!(df["layersSize"], 100);
    assert_eq!(df["images"][0], json!({"id": "sha256:1", "tags": ["app:1"], "size": 5, "shared": 1, "containers": 2, "created": 10000}));
    assert_eq!(df["volumes"][0], json!({"name": "v", "driver": "local", "mountpoint": "/m", "size": 3, "refs": 1, "created": 1704164645000i64, "labels": {}}));
    assert_eq!(df["volumes"][1]["size"], -1);
    assert_eq!(df["volumes"][1]["created"], 0);
    assert_eq!(df["containersSize"], 4);
    assert_eq!(df["buildCache"], 6);
    assert_eq!(disk_usage(&json!({"error": "Docker API timeout"})), json!({"error": "Docker API timeout"}));
    let info = engine_info(&json!({"Name": "h", "NCPU": 8, "DockerRootDir": "/var/lib/docker"}));
    assert_eq!(info, json!({"name": "h", "ncpu": 8, "rootDir": "/var/lib/docker"}));
    assert_eq!(prune_result(&json!({"ContainersDeleted": ["a", "b"], "SpaceReclaimed": 2048})), json!({"count": 2, "space": 2048}));
    assert_eq!(prune_result(&json!({"ImagesDeleted": [{"Untagged": "x:1"}, {"Deleted": "sha256:1"}], "SpaceReclaimed": 4096})), json!({"count": 1, "space": 4096}));
    assert_eq!(prune_result(&json!({"VolumesDeleted": null, "SpaceReclaimed": 0})), json!({"count": 0, "space": 0}));
    assert_eq!(enc("sha256:abc def/é"), "sha256%3Aabc%20def%2F%C3%A9");
    assert_eq!(form_enc("a b"), "a+b");
}

#[test]
fn audit_details() {
    let r = vec![json!({"id": "0123456789abcdef", "ok": true}), json!({"id": "b", "name": "db", "ok": false}), json!({"id": "c", "name": "cache", "ok": true})];
    assert_eq!(bulk_audit_detail("Shop", &r, &json!({"force": true, "volumes": false})).unwrap(), "Shop: 0123456789ab, cache (force)");
    assert_eq!(bulk_audit_detail("Shop", &r[1..2], &json!({})), None);
    assert_eq!(prune_audit_detail("Shop", &json!({"count": 2, "space": 3 * 1048576 + 600000}), true), "Shop: 2 removed, 4 MB (all unused)");
    assert_eq!(prune_audit_detail("Shop", &json!({"count": 0, "space": 0}), false), "Shop: 0 removed, 0 MB");
}

// --- stdio HTTP server stand-ins (python3; skipped when it is missing) ---

fn python() -> Option<&'static str> {
    std::process::Command::new("python3").arg("-c").arg("pass").output().ok().filter(|o| o.status.success()).map(|_| "python3")
}

/// A stand-in for `docker system dial-stdio`: HTTP/1.1 on stdin/stdout. Records "METHOD PATH" lines in argv[1].
const FAKE: &str = r#"
import os, sys, json, re
log = sys.argv[1] if len(sys.argv) > 1 else None
out = sys.stdout.buffer
buf = b''
def frame(t):
    b = t.encode()
    return bytes([1, 0, 0, 0]) + len(b).to_bytes(4, 'big') + b
def reply(status, body):
    text = json.dumps(body, separators=(',', ':')).encode()
    out.write(b'HTTP/1.1 ' + status.encode() + b'\r\nContent-Type: application/json\r\nContent-Length: ' + str(len(text)).encode() + b'\r\n\r\n' + text)
    out.flush()
while True:
    d = os.read(0, 65536)
    if not d:
        break
    buf += d
    while b'\r\n\r\n' in buf:
        i = buf.index(b'\r\n\r\n')
        head = buf[:i].decode('latin1'); buf = buf[i + 4:]
        m = re.search(r'content-length: *(\d+)', head, re.I)
        buf = buf[int(m.group(1)) if m else 0:]
        method, path = head.split(' ')[0], head.split(' ')[1]
        if log:
            with open(f'{log}.{os.getpid()}', 'a') as f:
                f.write(method + ' ' + path + '\n')
        if path.startswith('/logs'):
            out.write(b'HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nTransfer-Encoding: chunked\r\n\r\n')
            for t in ['a\n', 'b\n']:
                f = frame(t)
                out.write(('%x\r\n' % len(f)).encode() + f + b'\r\n')
            out.write(b'0\r\n\r\n'); out.flush()
        elif path == '/missing' or 'in-use' in path:
            reply('409 Conflict' if 'in-use' in path else '404 Not Found', {'message': 'conflict: unable to remove (in use)' if 'in-use' in path else 'No such container: x'})
        elif path.startswith('/containers/prune'):
            reply('200 OK', {'ContainersDeleted': ['a', 'b'], 'SpaceReclaimed': 2048})
        elif path.startswith('/images/prune'):
            reply('200 OK', {'ImagesDeleted': [{'Untagged': 'x:1'}, {'Deleted': 'sha256:1'}], 'SpaceReclaimed': 4096})
        elif path.startswith('/volumes/prune'):
            reply('200 OK', {'VolumesDeleted': None, 'SpaceReclaimed': 0})
        else:
            reply('200 OK', {'method': method, 'path': path, 'pid': os.getpid()})
"#;

fn fake_client(dir: &Path, py: &str) -> (Arc<DockerClient>, std::path::PathBuf) {
    let script = dir.join("fake-dial.py");
    let log = dir.join("requests.log");
    std::fs::write(&script, FAKE).unwrap();
    std::fs::write(&log, "").unwrap();
    let spec = Spec::new(py, vec![script.to_string_lossy().into_owned(), log.to_string_lossy().into_owned()]);
    (Arc::new(DockerClient::new(spec)), log)
}

fn requests(log: &Path) -> Vec<String> {
    let prefix = format!("{}.", log.file_name().unwrap().to_string_lossy());
    let mut v = Vec::new();
    for entry in std::fs::read_dir(log.parent().unwrap()).unwrap().flatten() {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            for l in std::fs::read_to_string(entry.path()).unwrap().lines() {
                if !l.is_empty() {
                    v.push(l.to_string());
                }
            }
        }
    }
    v.sort();
    v
}

#[tokio::test]
async fn engine_api_over_a_stdio_process() {
    let Some(py) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let (c, _) = fake_client(dir.path(), py);
    let a = c.request("GET", "/info", 30000).await.unwrap();
    let b = c.request("GET", "/containers/json?all=1", 30000).await.unwrap();
    assert_eq!(a["path"], "/info");
    assert_eq!(b["path"], "/containers/json?all=1");
    assert_eq!(a["pid"], b["pid"], "the second request reuses the first connection");
    let e = c.request("GET", "/missing", 30000).await.unwrap_err();
    assert!(e.contains("No such container: x"), "{e}");
    let (tx, rx) = tokio::sync::oneshot::channel();
    let out = Arc::new(Mutex::new(String::new()));
    let o = out.clone();
    let mut dec = FrameDecoder::default();
    c.stream("/logs", move |chunk| o.lock().unwrap().push_str(&dec.push(&chunk)), move |err| {
        let _ = tx.send(err);
    });
    assert_eq!(rx.await.unwrap(), None);
    assert_eq!(*out.lock().unwrap(), "a\nb\n");
    c.close();
}

#[tokio::test]
async fn dial_process_that_fails_reports_its_stderr() {
    #[cfg(windows)]
    let spec = Spec::new("cmd", vec!["/C".into(), "echo permission denied while trying to connect to the docker API 1>&2 & exit 1".into()]);
    #[cfg(not(windows))]
    let spec = Spec::new("sh", vec!["-c".into(), "echo 'permission denied while trying to connect to the docker API' >&2; exit 1".into()]);
    let c = DockerClient::new(spec);
    let e = c.request("GET", "/info", 30000).await.unwrap_err();
    assert!(e.contains("permission denied"), "{e}");
    let c = DockerClient::new(Spec::new("termclaw-no-such-docker-binary", vec![]));
    assert_eq!(c.request("GET", "/info", 30000).await.unwrap_err(), "termclaw-no-such-docker-binary not found");
}

fn test_core(dir: &Path) -> Arc<Core> {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    Core::new(dir.to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[register])
}

fn recorder_docker(core: &Arc<Core>, dir: &Path, py: &str) -> (Arc<ProjectDocker>, std::path::PathBuf) {
    let p = core.store().save_project(&json!({"name": "Shop", "type": "local", "docker": {"enabled": true}}));
    let d = mgr(core).get(core, util::s(&p, "id")).unwrap();
    let (c, log) = fake_client(dir, py);
    d.lock().client = Some(c);
    (d, log)
}

#[tokio::test]
async fn operations_map_to_the_engine_api() {
    let Some(py) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(&dir.path().join("data"));
    let (d, log) = recorder_docker(&core, dir.path(), py);
    let none = json!({});
    for a in ["start", "stop", "restart", "pause", "unpause", "kill"] {
        d.operate(&core, "container", a, &json!({"id": "c1"}), &none).await.unwrap();
    }
    d.operate(&core, "container", "remove", &json!({"id": "c1"}), &json!({"force": true, "volumes": true})).await.unwrap();
    d.operate(&core, "image", "remove", &json!({"id": "sha256:abc", "tags": ["app:1"]}), &none).await.unwrap();
    d.operate(&core, "image", "remove", &json!({"id": "sha256:def", "tags": ["web:1", "web:latest"]}), &none).await.unwrap(); // several tags: each tag
    d.operate(&core, "image", "remove", &json!({"id": "sha256:def", "tags": ["web:1", "web:latest"]}), &json!({"force": true})).await.unwrap(); // force: by ID
    d.operate(&core, "volume", "remove", &json!({"id": "data vol"}), &none).await.unwrap();
    let e = d.operate(&core, "network", "remove", &json!({"id": "n"}), &none).await.unwrap_err();
    assert_eq!(e, "Unknown action: remove network");
    assert_eq!(
        requests(&log),
        [
            "DELETE /containers/c1?force=1&v=1",
            "DELETE /images/sha256%3Aabc?force=0",
            "DELETE /images/sha256%3Adef?force=1",
            "DELETE /images/web%3A1",
            "DELETE /images/web%3Alatest",
            "DELETE /volumes/data%20vol?force=0",
            "POST /containers/c1/kill",
            "POST /containers/c1/pause",
            "POST /containers/c1/restart?t=10",
            "POST /containers/c1/start",
            "POST /containers/c1/stop?t=10",
            "POST /containers/c1/unpause",
        ]
    );
    d.stop();
}

#[tokio::test]
async fn bulk_tries_every_item_and_audits() {
    let Some(py) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(&dir.path().join("data"));
    let (d, log) = recorder_docker(&core, dir.path(), py);
    let items = vec![json!({"id": "a", "name": "web"}), json!({"id": "in-use", "name": "db"}), json!({"id": "c", "name": "cache"}), json!({"id": "d", "name": "worker"})];
    let r = d.bulk(&core, "container", "remove", items, json!({})).await;
    let pairs: Vec<(String, bool)> = r.iter().map(|x| (util::s(x, "name").to_string(), x["ok"] == true)).collect();
    assert_eq!(pairs, [("web".to_string(), true), ("db".into(), false), ("cache".into(), true), ("worker".into(), true)]);
    assert!(util::s(&r[1], "error").contains("in use"));
    assert!(r[0].get("error").is_none());
    assert_eq!(requests(&log).len(), 4);
    d.stop();
}

#[tokio::test]
async fn prune_containers_images_volumes() {
    let Some(py) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(&dir.path().join("data"));
    let (d, log) = recorder_docker(&core, dir.path(), py);
    assert_eq!(d.prune(&core, "container", false).await.unwrap(), json!({"count": 2, "space": 2048}));
    assert_eq!(d.prune(&core, "image", true).await.unwrap(), json!({"count": 1, "space": 4096}));
    d.prune(&core, "image", false).await.unwrap();
    assert_eq!(d.prune(&core, "volume", true).await.unwrap(), json!({"count": 0, "space": 0}));
    d.prune(&core, "volume", false).await.unwrap();
    assert_eq!(d.prune(&core, "network", false).await.unwrap_err(), "Unknown kind network");
    let dec: Vec<String> = requests(&log).iter().map(|l| l.replace("%7B", "{").replace("%7D", "}").replace("%22", "\"").replace("%5B", "[").replace("%5D", "]").replace("%3A", ":")).collect();
    assert_eq!(
        dec,
        [
            "POST /containers/prune",
            "POST /images/prune?filters={\"dangling\":[\"false\"]}",
            "POST /images/prune?filters={\"dangling\":[\"true\"]}",
            "POST /volumes/prune",
            "POST /volumes/prune?filters={\"all\":[\"true\"]}",
        ]
    );
    d.stop();
}

async fn next_event(rx: &mut tokio::sync::broadcast::Receiver<termclaw_core::events::Event>, channel: &str) -> Value {
    loop {
        let e = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await.expect("event").expect("recv");
        if e.channel == channel {
            return e.payload;
        }
    }
}

#[tokio::test]
async fn api_errors_watch_and_logs() {
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(&dir.path().join("data"));
    let (off, win) = {
        let mut s = core.store();
        let off = s.save_project(&json!({"name": "Off", "type": "local"}));
        let win = s.save_project(&json!({"name": "Win", "type": "ssh", "host": "w", "remoteOs": "windows", "docker": {"enabled": true}}));
        (util::s(&off, "id").to_string(), util::s(&win, "id").to_string())
    };
    assert_eq!(api::dispatch(&core, "dockerWatch", vec![json!("nope")]).await.unwrap_err(), "Unknown project");
    assert_eq!(api::dispatch(&core, "dockerWatch", vec![json!(off)]).await.unwrap_err(), "Docker is not enabled for this project");
    assert_eq!(api::dispatch(&core, "dockerShell", vec![json!("nope"), json!("web")]).await.unwrap_err(), "Unknown project");
    assert_eq!(api::dispatch(&core, "dockerShell", vec![json!(off), json!("-rm; x")]).await.unwrap_err(), "Invalid container name");
    assert_eq!(api::dispatch(&core, "dockerUnwatch", vec![json!("nope")]).await.unwrap(), Value::Null);
    assert_eq!(api::dispatch(&core, "dockerLogsStop", vec![json!("log99")]).await.unwrap(), Value::Null);

    // Windows target: the dial command cannot be built; the snapshot carries the error.
    let mut rx = core.events.subscribe();
    let snap = api::dispatch(&core, "dockerWatch", vec![json!(win)]).await.unwrap();
    assert_eq!(snap["loading"], true);
    let ev = next_event(&mut rx, "docker:update").await;
    assert_eq!(ev["projectId"], json!(win));
    assert_eq!(ev["snap"]["ok"], false);
    assert_eq!(ev["snap"]["loading"], false);
    assert!(ev["snap"]["error"].as_str().unwrap().contains("The Docker tab"));
    assert!(api::dispatch(&core, "dockerLogs", vec![json!(win), json!("c1"), json!({})]).await.is_err());
    api::dispatch(&core, "dockerUnwatch", vec![json!(win)]).await.unwrap();
    core.fire("project:deleting", &json!(win));
    assert!(mgr(&core).map().is_empty());
}

#[tokio::test]
async fn logs_stream_events() {
    let Some(py) = python() else { return };
    let dir = tempfile::tempdir().unwrap();
    let core = test_core(&dir.path().join("data"));
    let (d, _log) = recorder_docker(&core, dir.path(), py);
    // The fake answers the inspect with {method, path, pid} (no TTY); its framed output is served on /logs.
    let (c, path, tty) = d.logs_prepare(&core, "web", &json!({"tail": 20, "timestamps": true})).await.unwrap();
    assert!(!tty);
    assert_eq!(path, "/containers/web/logs?stdout=1&stderr=1&follow=1&tail=20&timestamps=1");
    let mut rx = core.events.subscribe();
    let (tx, done) = tokio::sync::oneshot::channel();
    let mut dec = FrameDecoder::default();
    let core2 = core.clone();
    c.stream("/logs", move |chunk| core2.send("docker:logs", json!({"id": "t", "text": dec.push(&chunk)})), move |e| {
        let _ = tx.send(e);
    });
    assert_eq!(done.await.unwrap(), None);
    let mut text = String::new();
    while text != "a\nb\n" {
        text.push_str(util::s(&next_event(&mut rx, "docker:logs").await, "text"));
    }
    // Through the manager: the fake answers the logs path with JSON (no frames), then the end event.
    let pid = d.project_id.clone();
    let id = api::dispatch(&core, "dockerLogs", vec![json!(pid), json!("web"), json!({})]).await.unwrap();
    assert_eq!(id, "log1");
    loop {
        let ev = next_event(&mut rx, "docker:logs").await;
        if ev["end"] == true {
            assert_eq!(ev["id"], "log1");
            assert_eq!(ev["error"], Value::Null);
            break;
        }
    }
    assert!(mgr(&core).streams().is_empty());
    core.fire("shutdown", &Value::Null);
}

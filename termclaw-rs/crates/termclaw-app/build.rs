//! Generates `frontend/` from the unmodified Electron renderer build (`dist/` + `src/renderer`),
//! adding `tauri-bridge.js` in front of `renderer.js`. The CSP moves to tauri.conf.json.
use std::path::Path;

fn main() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../..");
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("frontend");
    std::fs::create_dir_all(&out).unwrap();
    let copies = [
        (root.join("dist/renderer.js"), "renderer.js"),
        (root.join("dist/renderer.css"), "renderer.css"),
        (root.join("src/renderer/styles.css"), "styles.css"),
        (Path::new(env!("CARGO_MANIFEST_DIR")).join("bridge/tauri-bridge.js"), "tauri-bridge.js"),
    ];
    for (src, name) in &copies {
        println!("cargo:rerun-if-changed={}", src.display());
        std::fs::copy(src, out.join(name))
            .unwrap_or_else(|e| panic!("{}: {e} (run `npm run build:renderer` in the repo root first)", src.display()));
    }
    let index = root.join("src/renderer/index.html");
    println!("cargo:rerun-if-changed={}", index.display());
    let html = std::fs::read_to_string(&index).unwrap();
    let html: String = html
        .lines()
        .filter(|l| !l.contains("Content-Security-Policy"))
        .map(|l| {
            l.replace("../../dist/renderer.css", "renderer.css").replace(
                r#"<script src="../../dist/renderer.js"></script>"#,
                r#"<script src="tauri-bridge.js"></script>
  <script src="renderer.js"></script>"#,
            )
        })
        .collect::<Vec<_>>()
        .join("\n");
    assert!(html.contains("tauri-bridge.js"), "index.html layout changed");
    std::fs::write(out.join("index.html"), html).unwrap();
    ensure_stdio_bridge();
    tauri_build::build()
}

/// tauri-build insists that `externalBin` exists. build-mac.sh / build-win.bat put the real
/// release binary there; plain `cargo build` gets a placeholder (the app then reports the bridge
/// as missing) so development builds do not need a release build first.
fn ensure_stdio_bridge() {
    let target = std::env::var("TARGET").unwrap();
    let ext = if target.contains("windows") { ".exe" } else { "" };
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("binaries");
    let bin = dir.join(format!("termclaw-mcp-stdio-{target}{ext}"));
    // tauri-build copies externalBin into target/<profile>/, the same place cargo puts the bridge:
    // reuse an already built bridge so the copy does not clobber it with an empty file.
    let out_dir = Path::new(&std::env::var("OUT_DIR").unwrap()).to_path_buf();
    let profile_dir = out_dir
        .ancestors()
        .find(|p| p.file_name().is_some_and(|n| n == "build"))
        .and_then(|p| p.parent())
        .map(Path::to_path_buf);
    let built = profile_dir
        .map(|d| d.join(format!("termclaw-mcp-stdio{ext}")))
        .filter(|p| p.metadata().is_ok_and(|m| m.is_file() && m.len() > 0));
    let empty = bin.metadata().map(|m| m.len() == 0).unwrap_or(true);
    if empty {
        std::fs::create_dir_all(&dir).unwrap();
        match built {
            Some(b) => {
                std::fs::copy(&b, &bin).unwrap();
            }
            None => {
                std::fs::write(&bin, b"").unwrap();
                println!("cargo:warning=placeholder {} created; package with build-mac.sh / build-win.bat", bin.display());
            }
        }
    }
}

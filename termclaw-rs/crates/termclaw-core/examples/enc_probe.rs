//! Phase 0 probe: decrypts the real Electron `enc:` blobs in config.json and prints COUNTS ONLY
//! (never values, never key names). macOS shows a Keychain prompt for "<App> Safe Storage".
//!
//!   cargo run -p termclaw-core --example enc_probe [-- <userData dir> [<App name>]]
use std::path::PathBuf;

use serde_json::Value;
use termclaw_core::legacy_secrets::{decode_value, Key};

fn default_dir() -> PathBuf {
    #[cfg(target_os = "macos")]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join("Library/Application Support"));
    #[cfg(windows)]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(all(unix, not(target_os = "macos")))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
    base.expect("no home dir").join("TermClaw")
}

fn main() {
    let mut args = std::env::args().skip(1);
    let dir = args.next().map(PathBuf::from).unwrap_or_else(default_dir);
    let app = args.next().unwrap_or_else(|| "TermClaw".into());
    let cfg: Value = serde_json::from_str(&std::fs::read_to_string(dir.join("config.json")).expect("read config.json"))
        .expect("parse config.json");

    let mut blobs: Vec<(&str, String)> = Vec::new();
    if let Some(m) = cfg["credentials"].as_object() {
        blobs.extend(m.values().filter_map(Value::as_str).map(|s| ("credentials", s.to_string())));
    }
    for e in cfg["mcpLibrary"].as_array().into_iter().flatten() {
        if let Some(s) = e["secrets"].as_str() {
            blobs.push(("mcpLibrary.secrets", s.to_string()));
        }
    }
    let count = |p: &str| blobs.iter().filter(|(_, b)| b.starts_with(p)).count();
    println!("blobs: {} total, {} enc:, {} plain:, {} empty", blobs.len(), count("enc:"), count("plain:"), blobs.iter().filter(|(_, b)| b.is_empty()).count());
    if count("enc:") == 0 {
        println!("no enc: blobs to test");
        return;
    }

    #[cfg(target_os = "macos")]
    let key_bytes = termclaw_core::legacy_secrets::mac_keychain_password(&app);
    #[cfg(windows)]
    let key_bytes = std::fs::read_to_string(dir.join("Local State"))
        .map_err(|e| termclaw_core::legacy_secrets::SecretError::Key(e.to_string()))
        .and_then(|s| termclaw_core::legacy_secrets::win_master_key(&s));
    #[cfg(all(unix, not(target_os = "macos")))]
    let key_bytes: Result<Vec<u8>, termclaw_core::legacy_secrets::SecretError> = Err(termclaw_core::legacy_secrets::SecretError::Key("Linux not covered".into()));
    let _ = &app;
    let key_bytes = match key_bytes {
        Ok(k) => k,
        Err(e) => {
            println!("key: unavailable ({e})");
            std::process::exit(2);
        }
    };
    println!("key: ok ({} bytes)", key_bytes.len());

    let (mut ok, mut failed) = (0, 0);
    for (field, blob) in blobs.iter().filter(|(_, b)| b.starts_with("enc:")) {
        let key = if cfg!(windows) { Key::WinAesKey(&key_bytes) } else { Key::MacPassword(&key_bytes) };
        match decode_value(blob, Some(key)) {
            Ok(v) => {
                ok += 1;
                println!("  {field}: decrypted, JSON object with {} entries", v.as_object().map_or(0, |o| o.len()));
            }
            Err(e) => {
                failed += 1;
                println!("  {field}: FAILED ({e})");
            }
        }
    }
    println!("result: {ok} decrypted, {failed} failed");
    std::process::exit(if failed == 0 { 0 } else { 1 });
}

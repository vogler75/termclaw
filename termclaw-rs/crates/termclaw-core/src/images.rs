//! Port of main.js `saveImage`: writes pasted images to temp/termclaw-paste with a
//! content-addressed name so agents (e.g. Claude Code) can read the file path.

use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

pub const MAX_BYTES: usize = 64 * 1024 * 1024;
const MAX_AGE: Duration = Duration::from_secs(7 * 24 * 3600);

pub fn ext_for_mime(mime: &str) -> Option<&'static str> {
    match mime.to_ascii_lowercase().as_str() {
        "image/png" => Some("png"),
        "image/jpeg" | "image/jpg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        "image/bmp" => Some("bmp"),
        _ => None,
    }
}

pub fn default_dir() -> PathBuf {
    std::env::temp_dir().join("termclaw-paste")
}

/// Saves `bytes` into `dir` and returns the absolute path.
pub fn save_image(dir: &Path, bytes: &[u8], mime: &str) -> Result<PathBuf, String> {
    let ext = ext_for_mime(mime).ok_or_else(|| format!("Unsupported image type: {mime}"))?;
    if bytes.is_empty() {
        return Err("Empty image".into());
    }
    if bytes.len() > MAX_BYTES {
        return Err("Image too large".into());
    }
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    prune(dir);
    let hash = Sha256::digest(bytes);
    let hex: String = hash.iter().take(8).map(|b| format!("{b:02x}")).collect();
    let file = dir.join(format!("paste-{hex}.{ext}"));
    if file.exists() {
        // touch so pruning keeps recently re-pasted images
        let f = std::fs::File::options().append(true).open(&file).map_err(|e| e.to_string())?;
        let _ = f.set_modified(SystemTime::now());
    } else {
        std::fs::write(&file, bytes).map_err(|e| e.to_string())?;
    }
    Ok(file)
}

fn prune(dir: &Path) {
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for e in rd.flatten() {
        let name = e.file_name();
        if !name.to_string_lossy().starts_with("paste-") {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > MAX_AGE);
        if old {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("termclaw-test-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d
    }

    #[test]
    fn writes_content_addressed_file() {
        let d = tmp("img");
        let p = save_image(&d, b"\x89PNG fake", "image/png").unwrap();
        let name = p.file_name().unwrap().to_string_lossy().to_string();
        assert!(name.starts_with("paste-") && name.ends_with(".png"));
        assert_eq!(name.len(), "paste-".len() + 16 + ".png".len());
        assert_eq!(std::fs::read(&p).unwrap(), b"\x89PNG fake");
        assert_eq!(save_image(&d, b"\x89PNG fake", "image/png").unwrap(), p);
        assert!(save_image(&d, b"x", "image/jpeg").unwrap().to_string_lossy().ends_with(".jpg"));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn rejects_bad_input() {
        let d = tmp("bad");
        assert!(save_image(&d, b"", "image/png").is_err());
        assert!(save_image(&d, b"x", "text/plain").is_err());
        assert!(save_image(&d, &vec![0u8; MAX_BYTES + 1], "image/png").is_err());
    }

    #[test]
    fn prunes_old_files() {
        let d = tmp("prune");
        std::fs::create_dir_all(&d).unwrap();
        let old = d.join("paste-old.png");
        std::fs::write(&old, b"x").unwrap();
        let f = std::fs::File::options().append(true).open(&old).unwrap();
        f.set_modified(SystemTime::now() - Duration::from_secs(8 * 24 * 3600)).unwrap();
        save_image(&d, b"new", "image/png").unwrap();
        assert!(!old.exists());
        let _ = std::fs::remove_dir_all(&d);
    }
}

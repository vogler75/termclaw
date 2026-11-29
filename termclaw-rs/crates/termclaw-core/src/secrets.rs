//! Secret blobs in config.json (port of `src/main/secrets.js`).
//!
//! Reads `plain:`, legacy Electron `enc:` (safeStorage / Chromium os_crypt v10) and `enc2:`; writes
//! `enc2:`: AES-256-GCM, `enc2:` + base64(12-byte nonce || ciphertext || tag). The 256-bit key comes
//! from the same OS key material as `enc:` (macOS: SHA-256 over the "TermClaw Safe Storage" keychain
//! password; Windows: the DPAPI-wrapped master key in `Local State`; Linux: Chromium's basic key), so
//! no new keychain item and no extra access prompt. [`Secrets::migrate`] rewrites `enc:` blobs.
//! Falls back to `plain:` when no OS key is available, exactly like secrets.js.
//! Undecryptable blobs decode to `{}` for callers (like JS), but [`Secrets::check`] reports them so the
//! UI can show "secrets need re-entry" and the caller never overwrites them unasked.
use crate::legacy_secrets::{self, Key, SecretError};
use base64::Engine;
use serde_json::{json, Value};
use std::path::PathBuf;
use std::sync::Mutex;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;

#[derive(Clone)]
enum OsKey {
    #[allow(dead_code)]
    Mac(Vec<u8>),
    #[allow(dead_code)]
    Win(Vec<u8>),
    #[allow(dead_code)]
    Linux(Vec<u8>),
}

pub struct Secrets {
    #[allow(dead_code)]
    app_name: String,
    #[allow(dead_code)]
    dir: PathBuf,
    key: Mutex<Option<Option<OsKey>>>,
    /// `TERMCLAW_SECRETS=plain` disables keychain access (tests, headless CI).
    disabled: bool,
}

impl Secrets {
    pub fn new(dir: impl Into<PathBuf>, app_name: &str) -> Secrets {
        Secrets {
            app_name: app_name.into(),
            dir: dir.into(),
            key: Mutex::new(None),
            disabled: std::env::var("TERMCLAW_SECRETS").is_ok_and(|v| v == "plain"),
        }
    }

    /// A store that never touches the OS keychain (unit tests).
    pub fn plain_only() -> Secrets {
        Secrets { app_name: "TermClaw".into(), dir: PathBuf::new(), key: Mutex::new(Some(None)), disabled: true }
    }

    fn os_key(&self) -> Option<OsKey> {
        let mut g = self.key.lock().unwrap();
        if g.is_none() {
            *g = Some(if self.disabled { None } else { self.load_key() });
        }
        g.clone().unwrap()
    }

    #[cfg(target_os = "macos")]
    fn load_key(&self) -> Option<OsKey> {
        match legacy_secrets::mac_keychain_password(&self.app_name) {
            Ok(pw) => Some(OsKey::Mac(pw)),
            Err(_) => {
                // First run without an Electron install: create the item the way Chromium does
                // (random 16 bytes, base64) so Electron and Rust share it.
                use rand::RngCore;
                let mut b = [0u8; 16];
                rand::thread_rng().fill_bytes(&mut b);
                let pw = B64.encode(b);
                let service = format!("{} Safe Storage", self.app_name);
                match security_framework::passwords::set_generic_password(&service, &self.app_name, pw.as_bytes()) {
                    Ok(()) => Some(OsKey::Mac(pw.into_bytes())),
                    Err(e) => {
                        eprintln!("[secrets] keychain unavailable: {e}");
                        None
                    }
                }
            }
        }
    }

    #[cfg(windows)]
    fn load_key(&self) -> Option<OsKey> {
        let path = self.dir.join("Local State");
        let text = std::fs::read_to_string(&path).unwrap_or_default();
        if let Ok(k) = legacy_secrets::win_master_key(&text) {
            return Some(OsKey::Win(k));
        }
        // Create a key like Chromium: 32 random bytes, DPAPI-wrapped, stored in Local State.
        use rand::RngCore;
        let mut k = vec![0u8; 32];
        rand::thread_rng().fill_bytes(&mut k);
        let wrapped = win_protect(&k)?;
        let mut v: Value = serde_json::from_str(&text).unwrap_or_else(|_| json!({}));
        if !v.is_object() {
            v = json!({});
        }
        let mut blob = b"DPAPI".to_vec();
        blob.extend(wrapped);
        v["os_crypt"] = json!({ "encrypted_key": B64.encode(blob) });
        std::fs::write(&path, serde_json::to_string(&v).ok()?).ok()?;
        Some(OsKey::Win(k))
    }

    #[cfg(all(unix, not(target_os = "macos")))]
    fn load_key(&self) -> Option<OsKey> {
        // Chromium "basic" backend (no libsecret): fixed password, 1 PBKDF2 iteration.
        let mut key = [0u8; 16];
        pbkdf2::pbkdf2_hmac::<sha1::Sha1>(b"peanuts", b"saltysalt", 1, &mut key);
        Some(OsKey::Linux(key.to_vec()))
    }

    /// secrets.js `available()`.
    pub fn available(&self) -> bool {
        self.os_key().is_some()
    }

    /// secrets.js `encrypt(obj)`, in the `enc2:` format.
    pub fn encrypt(&self, obj: &Value) -> String {
        let v = if crate::util::truthy(obj) { obj.clone() } else { json!({}) };
        let text = serde_json::to_string(&v).unwrap_or_else(|_| "{}".into());
        match self.os_key().map(|k| enc2_key(&k)).and_then(|k| encrypt_gcm_raw(text.as_bytes(), &k)) {
            Some(raw) => format!("enc2:{}", B64.encode(raw)),
            None => format!("plain:{}", B64.encode(text)),
        }
    }

    /// The `enc2:` re-encryption of a readable legacy `enc:` blob; `None` for anything else
    /// (already `enc2:`, `plain:`, unreadable, or no OS key).
    pub fn migrate(&self, blob: &str) -> Option<String> {
        if !blob.starts_with("enc:") {
            return None;
        }
        let v = self.check(blob).ok()?;
        let out = self.encrypt(&v);
        out.starts_with("enc2:").then_some(out)
    }

    /// Decodes a blob; errors are reported, never swallowed.
    pub fn check(&self, blob: &str) -> Result<Value, SecretError> {
        if let Some(b64) = blob.strip_prefix("enc2:") {
            let key = self.os_key().ok_or_else(|| SecretError::Key("no OS key".into()))?;
            let raw = B64.decode(b64).map_err(|e| SecretError::Format(e.to_string()))?;
            let pt = decrypt_gcm_raw(&raw, &enc2_key(&key))?;
            return serde_json::from_slice(&pt).map_err(|e| SecretError::Format(e.to_string()));
        }
        if !blob.starts_with("enc:") {
            return legacy_secrets::decode_value(blob, None);
        }
        match self.os_key() {
            Some(OsKey::Mac(pw)) => legacy_secrets::decode_value(blob, Some(Key::MacPassword(&pw))),
            Some(OsKey::Win(k)) => legacy_secrets::decode_value(blob, Some(Key::WinAesKey(&k))),
            Some(OsKey::Linux(k)) => {
                let raw = B64.decode(&blob[4..]).map_err(|e| SecretError::Format(e.to_string()))?;
                let ct = raw.strip_prefix(b"v10").ok_or_else(|| SecretError::Format("missing v10 prefix".into()))?;
                let pt = decrypt_cbc(ct, &k)?;
                serde_json::from_slice(&pt).map_err(|e| SecretError::Format(e.to_string()))
            }
            None => Err(SecretError::Key("no OS key".into())),
        }
    }

    /// secrets.js `decrypt(blob)`: `{}` on any failure.
    pub fn decrypt(&self, blob: &str) -> Value {
        self.check(blob).unwrap_or_else(|_| json!({}))
    }

    /// True when the blob is set but cannot be read with this machine's key.
    pub fn needs_reentry(&self, blob: &str) -> bool {
        !blob.is_empty() && self.check(blob).is_err()
    }
}

/// 256-bit `enc2:` key from the OS key material.
fn enc2_key(k: &OsKey) -> [u8; 32] {
    use sha2::{Digest, Sha256};
    match k {
        OsKey::Win(k) if k.len() == 32 => k.as_slice().try_into().expect("32 bytes"),
        OsKey::Mac(b) | OsKey::Win(b) | OsKey::Linux(b) => {
            let mut h = Sha256::new();
            h.update(b"termclaw-enc2\0");
            h.update(b);
            h.finalize().into()
        }
    }
}

fn encrypt_gcm_raw(pt: &[u8], key: &[u8; 32]) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    use rand::RngCore;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = aes_gcm::Aes256Gcm::new_from_slice(key).ok()?.encrypt((&nonce).into(), pt).ok()?;
    let mut out = nonce.to_vec();
    out.extend(ct);
    Some(out)
}

fn decrypt_gcm_raw(raw: &[u8], key: &[u8; 32]) -> Result<Vec<u8>, SecretError> {
    use aes_gcm::aead::{Aead, KeyInit};
    if raw.len() < 12 + 16 {
        return Err(SecretError::Format("enc2 blob too short".into()));
    }
    let (nonce, ct) = raw.split_at(12);
    aes_gcm::Aes256Gcm::new_from_slice(key).map_err(|_| SecretError::Decrypt)?.decrypt(nonce.into(), ct).map_err(|_| SecretError::Decrypt)
}

/// Legacy Electron `enc:` writers, kept for the format tests (migration fixtures).
#[cfg(test)]
fn encrypt_cbc(pt: &[u8], key: &[u8]) -> Vec<u8> {
    use aes::cipher::{block_padding::Pkcs7, BlockEncryptMut, KeyIvInit};
    let ct = cbc::Encryptor::<aes::Aes128>::new_from_slices(key, &[b' '; 16])
        .expect("16-byte key")
        .encrypt_padded_vec_mut::<Pkcs7>(pt);
    let mut out = b"v10".to_vec();
    out.extend(ct);
    out
}

fn decrypt_cbc(ct: &[u8], key: &[u8]) -> Result<Vec<u8>, SecretError> {
    use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
    cbc::Decryptor::<aes::Aes128>::new_from_slices(key, &[b' '; 16])
        .map_err(|_| SecretError::Decrypt)?
        .decrypt_padded_vec_mut::<Pkcs7>(ct)
        .map_err(|_| SecretError::Decrypt)
}

#[cfg(test)]
fn encrypt_gcm(pt: &[u8], key: &[u8]) -> Option<Vec<u8>> {
    use aes_gcm::aead::{Aead, KeyInit};
    use rand::RngCore;
    let mut nonce = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut nonce);
    let ct = aes_gcm::Aes256Gcm::new_from_slice(key).ok()?.encrypt((&nonce).into(), pt).ok()?;
    let mut out = b"v10".to_vec();
    out.extend(nonce);
    out.extend(ct);
    Some(out)
}

#[cfg(windows)]
fn win_protect(data: &[u8]) -> Option<Vec<u8>> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptProtectData, CRYPT_INTEGER_BLOB};
    let inp = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    let ok = unsafe { CryptProtectData(&inp, std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null(), 0, &mut out) };
    if ok == 0 {
        return None;
    }
    let v = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize) }.to_vec();
    unsafe { LocalFree(out.pbData as _) };
    Some(v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_roundtrip_and_failures() {
        let s = Secrets::plain_only();
        let b = s.encrypt(&json!({"K": "v"}));
        assert!(b.starts_with("plain:"));
        assert_eq!(s.decrypt(&b), json!({"K": "v"}));
        assert_eq!(s.decrypt(""), json!({}));
        assert_eq!(s.decrypt("enc:AAAA"), json!({}));
        assert!(s.needs_reentry("enc:AAAA"));
        assert!(!s.needs_reentry(""));
        assert_eq!(s.encrypt(&Value::Null), format!("plain:{}", B64.encode("{}")));
    }

    fn with_key(k: OsKey) -> Secrets {
        Secrets { app_name: "T".into(), dir: PathBuf::new(), key: Mutex::new(Some(Some(k))), disabled: false }
    }

    #[test]
    fn writes_enc2_for_every_os_key() {
        for k in [OsKey::Mac(b"secretpw".to_vec()), OsKey::Win(vec![7u8; 32]), OsKey::Linux(vec![1; 16])] {
            let s = with_key(k);
            let b = s.encrypt(&json!({"a": 1}));
            assert!(b.starts_with("enc2:"), "{b}");
            assert_eq!(s.decrypt(&b), json!({"a": 1}));
            assert!(!s.needs_reentry(&b));
            // tampering and a different key both fail closed
            let mut raw = B64.decode(&b[5..]).unwrap();
            *raw.last_mut().unwrap() ^= 1;
            assert!(s.needs_reentry(&format!("enc2:{}", B64.encode(raw))));
        }
        let other = with_key(OsKey::Mac(b"otherpw".to_vec()));
        assert!(other.needs_reentry(&with_key(OsKey::Mac(b"secretpw".to_vec())).encrypt(&json!({"a": 1}))));
        assert!(Secrets::plain_only().needs_reentry("enc2:AAAA"));
    }

    #[test]
    fn legacy_enc_blobs_are_read_and_migrated() {
        let pw = b"secretpw".to_vec();
        let mac = with_key(OsKey::Mac(pw.clone()));
        let legacy = format!("enc:{}", B64.encode(encrypt_cbc(br#"{"a":1}"#, &legacy_secrets::mac_derive_key(&pw))));
        assert_eq!(mac.decrypt(&legacy), json!({"a": 1}));
        let m = mac.migrate(&legacy).unwrap();
        assert!(m.starts_with("enc2:"));
        assert_eq!(mac.decrypt(&m), json!({"a": 1}));
        assert_eq!(mac.migrate(&m), None);
        assert_eq!(mac.migrate("plain:e30="), None);
        assert_eq!(mac.migrate("enc:AAAA"), None, "unreadable blobs stay untouched");

        let k = vec![7u8; 32];
        let win = with_key(OsKey::Win(k.clone()));
        let legacy = format!("enc:{}", B64.encode(encrypt_gcm(br#"{"b":2}"#, &k).unwrap()));
        assert_eq!(legacy_secrets::decrypt_win(&B64.decode(&legacy[4..]).unwrap(), &k).unwrap(), br#"{"b":2}"#);
        assert_eq!(win.decrypt(&win.migrate(&legacy).unwrap()), json!({"b": 2}));

        let lin = with_key(OsKey::Linux(vec![1; 16]));
        let legacy = format!("enc:{}", B64.encode(encrypt_cbc(br#"{"c":3}"#, &[1; 16])));
        assert_eq!(lin.decrypt(&lin.migrate(&legacy).unwrap()), json!({"c": 3}));
    }
}

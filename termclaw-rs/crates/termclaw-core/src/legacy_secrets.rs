//! Reads `enc:` blobs written by Electron `safeStorage` (src/main/secrets.js) so existing
//! config.json secrets can be migrated to the Rust app's keyring storage.
//!
//! Formats (Chromium os_crypt):
//! * macOS  `v10` + AES-128-CBC, key = PBKDF2-HMAC-SHA1(keychain password, "saltysalt", 1003, 16),
//!   IV = 16 spaces, PKCS#7 padding.
//! * Windows `v10` + 12-byte nonce + AES-256-GCM ciphertext+tag; the 32-byte key is stored in
//!   `<userData>/Local State` as base64("DPAPI" + CryptProtectData(key)).

use aes::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use aes_gcm::aead::{Aead, KeyInit};
use base64::Engine;

const B64: base64::engine::GeneralPurpose = base64::engine::general_purpose::STANDARD;
const VERSION: &[u8] = b"v10";

#[derive(Debug, PartialEq, Eq)]
pub enum SecretError {
    Format(String),
    Decrypt,
    Key(String),
}

impl std::fmt::Display for SecretError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Format(s) => write!(f, "invalid blob: {s}"),
            Self::Decrypt => write!(f, "decryption failed (wrong key?)"),
            Self::Key(s) => write!(f, "key unavailable: {s}"),
        }
    }
}
impl std::error::Error for SecretError {}

/// How to decrypt the raw safeStorage bytes of an `enc:` blob.
pub enum Key<'a> {
    /// macOS keychain password ("<App> Safe Storage" generic password).
    MacPassword(&'a [u8]),
    /// Windows AES-256 key from Local State (already DPAPI-unwrapped).
    WinAesKey(&'a [u8]),
}

/// Decodes a stored value exactly like secrets.js `decrypt` (minus the swallow-all catch):
/// `enc:` → keychain decryption, `plain:` → base64 JSON, empty → `{}`.
pub fn decode_value(blob: &str, key: Option<Key<'_>>) -> Result<serde_json::Value, SecretError> {
    if blob.is_empty() {
        return Ok(serde_json::json!({}));
    }
    let text = if let Some(rest) = blob.strip_prefix("enc:") {
        let raw = B64.decode(rest).map_err(|e| SecretError::Format(e.to_string()))?;
        match key {
            Some(Key::MacPassword(p)) => decrypt_mac(&raw, p)?,
            Some(Key::WinAesKey(k)) => decrypt_win(&raw, k)?,
            None => return Err(SecretError::Key("no key supplied".into())),
        }
    } else if let Some(rest) = blob.strip_prefix("plain:") {
        B64.decode(rest).map_err(|e| SecretError::Format(e.to_string()))?
    } else {
        return Err(SecretError::Format("unknown prefix".into()));
    };
    serde_json::from_slice(&text).map_err(|e| SecretError::Format(e.to_string()))
}

fn strip_version(raw: &[u8]) -> Result<&[u8], SecretError> {
    raw.strip_prefix(VERSION)
        .ok_or_else(|| SecretError::Format("missing v10 prefix".into()))
}

pub fn mac_derive_key(password: &[u8]) -> [u8; 16] {
    let mut key = [0u8; 16];
    pbkdf2::pbkdf2_hmac::<sha1::Sha1>(password, b"saltysalt", 1003, &mut key);
    key
}

pub fn decrypt_mac(raw: &[u8], password: &[u8]) -> Result<Vec<u8>, SecretError> {
    let ct = strip_version(raw)?;
    let key = mac_derive_key(password);
    cbc::Decryptor::<aes::Aes128>::new(&key.into(), &[b' '; 16].into())
        .decrypt_padded_vec_mut::<Pkcs7>(ct)
        .map_err(|_| SecretError::Decrypt)
}

pub fn decrypt_win(raw: &[u8], key: &[u8]) -> Result<Vec<u8>, SecretError> {
    let rest = strip_version(raw)?;
    if rest.len() < 12 + 16 || key.len() != 32 {
        return Err(SecretError::Format("too short / bad key length".into()));
    }
    let (nonce, ct) = rest.split_at(12);
    aes_gcm::Aes256Gcm::new_from_slice(key)
        .map_err(|_| SecretError::Decrypt)?
        .decrypt(nonce.into(), ct)
        .map_err(|_| SecretError::Decrypt)
}

/// Extracts the still DPAPI-wrapped key bytes from a `Local State` JSON document.
pub fn win_wrapped_key(local_state_json: &str) -> Result<Vec<u8>, SecretError> {
    let v: serde_json::Value =
        serde_json::from_str(local_state_json).map_err(|e| SecretError::Format(e.to_string()))?;
    let b64 = v["os_crypt"]["encrypted_key"]
        .as_str()
        .ok_or_else(|| SecretError::Key("os_crypt.encrypted_key missing".into()))?;
    let raw = B64.decode(b64).map_err(|e| SecretError::Format(e.to_string()))?;
    raw.strip_prefix(b"DPAPI")
        .map(|k| k.to_vec())
        .ok_or_else(|| SecretError::Key("missing DPAPI prefix".into()))
}

/// Reads and DPAPI-unwraps the AES key from `<userData>/Local State` (current user only).
#[cfg(windows)]
pub fn win_master_key(local_state_json: &str) -> Result<Vec<u8>, SecretError> {
    use windows_sys::Win32::Foundation::LocalFree;
    use windows_sys::Win32::Security::Cryptography::{CryptUnprotectData, CRYPT_INTEGER_BLOB};
    let mut wrapped = win_wrapped_key(local_state_json)?;
    let input = CRYPT_INTEGER_BLOB { cbData: wrapped.len() as u32, pbData: wrapped.as_mut_ptr() };
    let mut out = CRYPT_INTEGER_BLOB { cbData: 0, pbData: std::ptr::null_mut() };
    // SAFETY: pointers are valid for the call; the output buffer is freed with LocalFree.
    let ok = unsafe {
        CryptUnprotectData(&input, std::ptr::null_mut(), std::ptr::null(), std::ptr::null(),
            std::ptr::null(), 0, &mut out)
    };
    if ok == 0 {
        return Err(SecretError::Key("CryptUnprotectData failed".into()));
    }
    let key = unsafe { std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec() };
    unsafe { LocalFree(out.pbData as _) };
    Ok(key)
}

/// Reads the safeStorage password from the login keychain (may show a Keychain prompt).
#[cfg(target_os = "macos")]
pub fn mac_keychain_password(app_name: &str) -> Result<Vec<u8>, SecretError> {
    let out = std::process::Command::new("security")
        .args(["find-generic-password", "-w", "-s", &format!("{app_name} Safe Storage")])
        .output()
        .map_err(|e| SecretError::Key(e.to_string()))?;
    if !out.status.success() {
        return Err(SecretError::Key(String::from_utf8_lossy(&out.stderr).trim().to_string()));
    }
    let mut pw = out.stdout;
    while pw.last().is_some_and(|b| *b == b'\n' || *b == b'\r') {
        pw.pop();
    }
    Ok(pw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;

    // Fixtures are produced with the same primitives Chromium uses for encryption.
    fn mac_encrypt(pt: &[u8], password: &[u8]) -> Vec<u8> {
        let key = mac_derive_key(password);
        let ct = cbc::Encryptor::<aes::Aes128>::new(&key.into(), &[b' '; 16].into())
            .encrypt_padded_vec_mut::<Pkcs7>(pt);
        [VERSION, &ct].concat()
    }

    fn win_encrypt(pt: &[u8], key: &[u8], nonce: &[u8; 12]) -> Vec<u8> {
        let ct = aes_gcm::Aes256Gcm::new_from_slice(key).unwrap().encrypt(nonce.into(), pt).unwrap();
        [VERSION, nonce, &ct].concat()
    }

    #[test]
    fn mac_known_key_vector() {
        // PBKDF2-HMAC-SHA1("peanuts","saltysalt",1003,16): Chromium's Linux v10 fallback key,
        // cross-checked with Python hashlib.pbkdf2_hmac as an independent implementation.
        let k = mac_derive_key(b"peanuts");
        let hex: String = k.iter().map(|b| format!("{b:02x}")).collect();
        assert_eq!(hex, "d9a09d499b4e1b7461f28e67972c6dbd");
    }

    #[test]
    fn mac_roundtrip_through_enc_prefix() {
        let raw = mac_encrypt(br#"{"password":"hunter2"}"#, b"keychain-pw");
        let blob = format!("enc:{}", B64.encode(&raw));
        let v = decode_value(&blob, Some(Key::MacPassword(b"keychain-pw"))).unwrap();
        assert_eq!(v["password"], "hunter2");
        assert_eq!(
            decode_value(&blob, Some(Key::MacPassword(b"wrong"))).unwrap_err(),
            SecretError::Decrypt
        );
    }

    #[test]
    fn win_roundtrip_and_tamper() {
        let key = [7u8; 32];
        let mut raw = win_encrypt(br#"{"env":{"A":"1"},"headers":{}}"#, &key, &[1; 12]);
        let blob = format!("enc:{}", B64.encode(&raw));
        let v = decode_value(&blob, Some(Key::WinAesKey(&key))).unwrap();
        assert_eq!(v["env"]["A"], "1");
        let last = raw.len() - 1;
        raw[last] ^= 1;
        assert_eq!(decrypt_win(&raw, &key).unwrap_err(), SecretError::Decrypt);
    }

    #[test]
    fn plain_and_empty() {
        let blob = format!("plain:{}", B64.encode(br#"{"password":"x"}"#));
        assert_eq!(decode_value(&blob, None).unwrap()["password"], "x");
        assert_eq!(decode_value("", None).unwrap(), serde_json::json!({}));
        assert!(decode_value("enc:AAAA", None).is_err());
    }

    #[test]
    fn local_state_key_extraction() {
        let wrapped = [b"DPAPI".as_slice(), &[9, 9, 9]].concat();
        let ls = format!(r#"{{"os_crypt":{{"encrypted_key":"{}"}}}}"#, B64.encode(&wrapped));
        assert_eq!(win_wrapped_key(&ls).unwrap(), vec![9, 9, 9]);
        assert!(win_wrapped_key("{}").is_err());
    }
}

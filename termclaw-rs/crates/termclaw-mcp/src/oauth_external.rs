//! External authorization server (authentik, Keycloak, Entra ID, ...) for the MCP server (port of
//! `src/main/mcp-oauth-external.js`): the identity provider signs users in and issues JWT access tokens;
//! the app only validates them (signature via the provider's JWKS, issuer, audience, expiry) and maps a
//! group claim to full or read-only access.
use base64::alphabet;
use base64::engine::{DecodePaddingMode, Engine, GeneralPurpose, GeneralPurposeConfig};
use ring::signature;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use termclaw_core::util::{js_string, now_ms, truthy};

const META_TTL: i64 = 3600 * 1000;
const JWKS_REFRESH_MIN: i64 = 60 * 1000; // at most one JWKS reload per minute for unknown key ids
const SKEW: i64 = 60; // seconds of clock skew allowed

// ---------- HTTP fetch (injectable for tests, like the JS `fetchImpl`) ----------

pub struct FetchRequest {
    pub url: String,
    pub timeout: Duration,
    /// false = do not follow redirects (a redirect then fails the request).
    pub follow_redirects: bool,
}

pub struct FetchResponse {
    pub status: u16,
    pub body: String,
}

impl FetchResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

pub type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
pub type FetchFn = Arc<dyn Fn(FetchRequest) -> BoxFuture<Result<FetchResponse, String>> + Send + Sync>;

fn client(follow: bool) -> reqwest::Client {
    static FOLLOW: OnceLock<reqwest::Client> = OnceLock::new();
    static NO_FOLLOW: OnceLock<reqwest::Client> = OnceLock::new();
    let cell = if follow { &FOLLOW } else { &NO_FOLLOW };
    cell.get_or_init(|| {
        let policy = if follow { reqwest::redirect::Policy::limited(20) } else { reqwest::redirect::Policy::none() };
        reqwest::Client::builder().redirect(policy).build().unwrap_or_default()
    })
    .clone()
}

/// The real fetch (reqwest, rustls). Error texts follow Node's fetch.
pub fn default_fetch() -> FetchFn {
    Arc::new(|req: FetchRequest| {
        Box::pin(async move {
            let r = client(req.follow_redirects)
                .get(&req.url)
                .header("accept", "application/json")
                .timeout(req.timeout)
                .send()
                .await
                .map_err(|e| if e.is_timeout() { "This operation was aborted".to_string() } else { "fetch failed".to_string() })?;
            let status = r.status().as_u16();
            if !req.follow_redirects && r.status().is_redirection() {
                return Err("fetch failed".into());
            }
            let body = r.text().await.map_err(|_| "fetch failed".to_string())?;
            Ok(FetchResponse { status, body })
        })
    })
}

// ---------- helpers ----------

const B64: GeneralPurpose =
    GeneralPurpose::new(&alphabet::URL_SAFE, GeneralPurposeConfig::new().with_decode_padding_mode(DecodePaddingMode::Indifferent));

/// Lenient base64url decoding (Node's `Buffer.from(s, 'base64url')` also accepts standard base64).
pub(crate) fn b64url_decode(s: &str) -> Vec<u8> {
    let s: String = s.chars().filter(|c| !c.is_whitespace()).map(|c| match c { '+' => '-', '/' => '_', c => c }).collect();
    B64.decode(s.trim_end_matches('=')).unwrap_or_default()
}

fn b64json(s: &str) -> Result<Value, String> {
    let bytes = b64url_decode(s);
    serde_json::from_slice(&bytes).map_err(|e| format!("Unexpected token in JSON: {e}"))
}

fn is_loopback_url(u: &str) -> bool {
    url::Url::parse(u).ok().and_then(|u| u.host_str().map(|h| ["localhost", "127.0.0.1", "[::1]"].contains(&h))).unwrap_or(false)
}

/// The issuer must be https (http only on loopback, for tests and local providers).
pub fn valid_issuer(issuer: &str) -> bool {
    match url::Url::parse(issuer) {
        Ok(u) => u.scheme() == "https" || (u.scheme() == "http" && is_loopback_url(issuer)),
        Err(_) => false,
    }
}

fn trim_slashes(s: &str) -> &str {
    s.trim_end_matches('/')
}

/// A public signing key from a JWK.
#[derive(Debug)]
pub enum PublicKey {
    Rsa { n: Vec<u8>, e: Vec<u8> },
    Ec { crv: String, point: Vec<u8> },
    Ed25519(Vec<u8>),
}

impl PublicKey {
    /// `crypto.createPublicKey({key: jwk, format: 'jwk'})`; None for keys we cannot use.
    pub fn from_jwk(jwk: &Value) -> Option<PublicKey> {
        let f = |k: &str| jwk.get(k).and_then(Value::as_str).map(b64url_decode).filter(|v| !v.is_empty());
        match jwk.get("kty").and_then(Value::as_str)? {
            "RSA" => Some(PublicKey::Rsa { n: f("n")?, e: f("e")? }),
            "EC" => {
                let crv = jwk.get("crv").and_then(Value::as_str)?.to_string();
                let (x, y) = (f("x")?, f("y")?);
                let len = match crv.as_str() {
                    "P-256" => 32,
                    "P-384" => 48,
                    _ => return None,
                };
                if x.len() != len || y.len() != len {
                    return None;
                }
                let mut point = vec![4u8];
                point.extend(x);
                point.extend(y);
                Some(PublicKey::Ec { crv, point })
            }
            "OKP" if jwk.get("crv").and_then(Value::as_str) == Some("Ed25519") => Some(PublicKey::Ed25519(f("x")?)),
            _ => None,
        }
    }
}

/// Signature check for the JWS algorithms identity providers use.
pub fn verify_signature(alg: &str, key: &PublicKey, data: &[u8], sig: &[u8]) -> Result<bool, String> {
    let unsupported = || Err(format!("unsupported token algorithm {alg}"));
    if alg == "EdDSA" {
        return Ok(match key {
            PublicKey::Ed25519(x) => signature::UnparsedPublicKey::new(&signature::ED25519, x).verify(data, sig).is_ok(),
            _ => false,
        });
    }
    let (kind, bits) = match alg.get(..2).zip(alg.get(2..)) {
        Some((k @ ("RS" | "PS" | "ES"), b @ ("256" | "384" | "512"))) => (k, b),
        _ => return unsupported(),
    };
    Ok(match (kind, key) {
        ("RS" | "PS", PublicKey::Rsa { n, e }) => {
            let params: &signature::RsaParameters = match (kind, bits) {
                ("RS", "256") => &signature::RSA_PKCS1_2048_8192_SHA256,
                ("RS", "384") => &signature::RSA_PKCS1_2048_8192_SHA384,
                ("RS", _) => &signature::RSA_PKCS1_2048_8192_SHA512,
                ("PS", "256") => &signature::RSA_PSS_2048_8192_SHA256,
                ("PS", "384") => &signature::RSA_PSS_2048_8192_SHA384,
                _ => &signature::RSA_PSS_2048_8192_SHA512,
            };
            signature::RsaPublicKeyComponents { n: n.as_slice(), e: e.as_slice() }.verify(params, data, sig).is_ok()
        }
        ("ES", PublicKey::Ec { crv, point }) => {
            let algo: &signature::EcdsaVerificationAlgorithm = match (crv.as_str(), bits) {
                ("P-256", "256") => &signature::ECDSA_P256_SHA256_FIXED,
                ("P-384", "384") => &signature::ECDSA_P384_SHA384_FIXED,
                _ => return Ok(false),
            };
            signature::UnparsedPublicKey::new(algo, point).verify(data, sig).is_ok()
        }
        _ => false,
    })
}

/// Group / role names from the configured claim (authentik: "groups", Entra: "groups" or "roles").
pub fn claim_list(claims: &Value, name: &str) -> Vec<String> {
    let mut v = Some(claims);
    for k in name.split('.') {
        v = v.and_then(|o| o.get(k));
    }
    match v {
        Some(Value::Array(a)) => a.iter().map(js_string).collect(),
        Some(Value::String(s)) => s.split(|c: char| c.is_whitespace() || c == ',').filter(|x| !x.is_empty()).map(String::from).collect(),
        _ => vec![],
    }
}

#[derive(Default)]
struct IssuerState {
    meta: Option<(String, Value, i64)>, // issuer, metadata, expires
    keys: HashMap<String, Arc<PublicKey>>,
    keys_loaded: i64,
    jwks_uri: Option<String>,
}

pub struct ExternalIssuer {
    fetch: FetchFn,
    st: Mutex<IssuerState>,
}

impl Default for ExternalIssuer {
    fn default() -> Self {
        Self::new(None)
    }
}

impl ExternalIssuer {
    pub fn new(fetch: Option<FetchFn>) -> ExternalIssuer {
        ExternalIssuer { fetch: fetch.unwrap_or_else(default_fetch), st: Mutex::new(IssuerState::default()) }
    }

    async fn get(&self, url: &str) -> Result<Value, String> {
        let r = (self.fetch)(FetchRequest { url: url.into(), timeout: Duration::from_millis(8000), follow_redirects: true }).await?;
        if !r.ok() {
            return Err(format!("HTTP {} from {url}", r.status));
        }
        serde_json::from_str(&r.body).map_err(|e| format!("Unexpected token in JSON: {e}"))
    }

    /// OpenID Connect discovery, falling back to RFC 8414 authorization server metadata.
    pub async fn metadata(&self, issuer: &str) -> Result<Value, String> {
        {
            let st = self.st.lock().unwrap();
            if let Some((iss, md, exp)) = &st.meta {
                if iss == issuer && *exp > now_ms() {
                    return Ok(md.clone());
                }
            }
        }
        if !valid_issuer(issuer) {
            return Err("Issuer must be an https URL".into());
        }
        let base = trim_slashes(issuer).to_string();
        let u = url::Url::parse(issuer).map_err(|e| e.to_string())?;
        let candidates = [
            format!("{base}/.well-known/openid-configuration"),
            format!("{}/.well-known/oauth-authorization-server{}", u.origin().ascii_serialization(), trim_slashes(u.path())),
        ];
        let mut md = None;
        let mut last_err = String::new();
        for c in &candidates {
            match self.get(c).await {
                Ok(v) => {
                    md = Some(v);
                    break;
                }
                Err(e) => last_err = e,
            }
        }
        let md = md.ok_or_else(|| format!("No discovery metadata for {issuer}: {last_err}"))?;
        let jwks_uri = md.get("jwks_uri").filter(|v| truthy(v)).map(js_string).ok_or("The provider metadata has no jwks_uri")?;
        if let Some(mi) = md.get("issuer").filter(|v| truthy(v)) {
            let mi = js_string(mi);
            if trim_slashes(&mi) != base {
                return Err(format!("Issuer mismatch: the provider calls itself {mi}"));
            }
        }
        let mut st = self.st.lock().unwrap();
        st.meta = Some((issuer.to_string(), md.clone(), now_ms() + META_TTL));
        if st.jwks_uri.as_deref() != Some(jwks_uri.as_str()) {
            st.keys.clear();
            st.keys_loaded = 0;
            st.jwks_uri = Some(jwks_uri);
        }
        Ok(md)
    }

    async fn load_keys(&self) -> Result<(), String> {
        let uri = self.st.lock().unwrap().jwks_uri.clone().unwrap_or_default();
        let set = self.get(&uri).await?;
        let mut st = self.st.lock().unwrap();
        st.keys.clear();
        if let Some(keys) = set.get("keys").and_then(Value::as_array) {
            for jwk in keys {
                if let Some(u) = jwk.get("use").filter(|v| truthy(v)) {
                    if u != "sig" {
                        continue;
                    }
                }
                if let Some(k) = PublicKey::from_jwk(jwk) {
                    let kid = jwk.get("kid").filter(|v| truthy(v)).map(js_string).unwrap_or_default();
                    st.keys.insert(kid, Arc::new(k));
                }
            }
        }
        st.keys_loaded = now_ms();
        Ok(())
    }

    async fn key(&self, kid: &str) -> Result<Arc<PublicKey>, String> {
        let loaded = self.st.lock().unwrap().keys_loaded;
        if loaded == 0 {
            self.load_keys().await?;
        }
        let refresh = {
            let st = self.st.lock().unwrap();
            !st.keys.contains_key(kid) && now_ms() - st.keys_loaded > JWKS_REFRESH_MIN
        };
        if refresh {
            self.load_keys().await?; // key rotation
        }
        let st = self.st.lock().unwrap();
        let k = st.keys.get(kid).cloned().or_else(|| if kid.is_empty() && st.keys.len() == 1 { st.keys.values().next().cloned() } else { None });
        k.ok_or_else(|| format!("unknown signing key {}", if kid.is_empty() { "undefined" } else { kid }))
    }

    /// Validates a JWT access token; returns its claims or an error.
    pub async fn verify(&self, token: &str, issuer: &str, audiences: &[String]) -> Result<Value, String> {
        let md = self.metadata(issuer).await?;
        let parts: Vec<&str> = token.split('.').collect();
        if parts.len() != 3 {
            return Err("not a JWT (the provider must issue JWT access tokens)".into());
        }
        let header = b64json(parts[0])?;
        let alg = header.get("alg").filter(|v| truthy(v)).map(js_string);
        let alg = match alg {
            Some(a) if a != "none" && !a.starts_with("HS") => a,
            other => return Err(format!("unsupported token algorithm {}", other.unwrap_or_else(|| "undefined".into()))),
        };
        let kid = header.get("kid").filter(|v| truthy(v)).map(js_string).unwrap_or_default();
        let key = self.key(&kid).await?;
        let data = format!("{}.{}", parts[0], parts[1]);
        if !verify_signature(&alg, &key, data.as_bytes(), &b64url_decode(parts[2]))? {
            return Err("invalid signature".into());
        }
        let c = b64json(parts[1])?;
        let now = now_ms() / 1000;
        let md_iss = md.get("issuer").filter(|v| truthy(v)).map(js_string).unwrap_or_else(|| issuer.to_string());
        let iss = trim_slashes(&md_iss);
        let c_iss = c.get("iss").filter(|v| truthy(v)).map(js_string).unwrap_or_default();
        if trim_slashes(&c_iss) != iss {
            return Err(format!("wrong issuer {}", c.get("iss").map(js_string).unwrap_or_else(|| "undefined".into())));
        }
        match c.get("exp").and_then(Value::as_f64) {
            Some(exp) if exp >= (now - SKEW) as f64 => {}
            _ => return Err("token expired".into()),
        }
        if let Some(nbf) = c.get("nbf").and_then(Value::as_f64) {
            if nbf > (now + SKEW) as f64 {
                return Err("token not yet valid".into());
            }
        }
        let mut aud: Vec<String> = match c.get("aud") {
            Some(Value::Array(a)) => a.iter().map(js_string).collect(),
            Some(v) if truthy(v) => vec![js_string(v)],
            _ => vec![],
        };
        if let Some(azp) = c.get("azp").filter(|v| truthy(v)) {
            aud.push(js_string(azp));
        }
        if audiences.is_empty() || !aud.iter().any(|a| audiences.contains(a)) {
            let list = if aud.is_empty() { "(none)".to_string() } else { aud.join(", ") };
            return Err(format!("audience {list} is not allowed"));
        }
        Ok(c)
    }

    /// Connection test for the settings page.
    pub async fn test(&self, issuer: &str) -> Result<Value, String> {
        self.st.lock().unwrap().meta = None;
        let md = self.metadata(issuer).await?;
        self.load_keys().await?;
        let keys = self.st.lock().unwrap().keys.len();
        let g = |k: &str| md.get(k).cloned().unwrap_or(Value::Null);
        let pkce = md
            .get("code_challenge_methods_supported")
            .and_then(Value::as_array)
            .map(|a| a.iter().any(|x| x == "S256"))
            .unwrap_or(false);
        let mut out = json!({
            "issuer": md.get("issuer").filter(|v| truthy(v)).cloned().unwrap_or_else(|| Value::from(issuer)),
            "keys": keys,
            "authorizationEndpoint": g("authorization_endpoint"),
            "registration": truthy(&g("registration_endpoint")),
            "cimd": truthy(&g("client_id_metadata_document_supported")),
            "pkce": pkce,
            "scopes": md.get("scopes_supported").filter(|v| truthy(v)).cloned().unwrap_or_else(|| json!([])),
        });
        if out["authorizationEndpoint"].is_null() {
            out.as_object_mut().unwrap().remove("authorizationEndpoint");
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn group_claims_and_issuer_urls() {
        assert_eq!(claim_list(&json!({"groups": ["a", "b"]}), "groups"), vec!["a", "b"]);
        assert_eq!(claim_list(&json!({"realm_access": {"roles": ["x"]}}), "realm_access.roles"), vec!["x"]);
        assert_eq!(claim_list(&json!({"scp": "a b"}), "scp"), vec!["a", "b"]);
        assert!(claim_list(&json!({}), "groups").is_empty());
        assert!(valid_issuer("https://auth.example.com/application/o/termclaw/"));
        assert!(!valid_issuer("http://auth.example.com/"));
        assert!(valid_issuer("http://127.0.0.1:9000/x/"));
    }
}

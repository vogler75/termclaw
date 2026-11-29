//! OAuth 2.1 for the MCP server (port of `src/main/mcp-oauth.js`), so web clients like claude.ai can
//! connect (they sign in with OAuth and cannot send a fixed Authorization header). The app is its own
//! authorization server: protected resource metadata (RFC 9728), authorization server metadata
//! (RFC 8414), Dynamic Client Registration (RFC 7591) and Client ID Metadata Documents, authorization
//! code + PKCE S256, refresh tokens with rotation. Every sign-in is approved by the user in the app.
//! Alternatively (mode "external") an identity provider such as authentik is the authorization server
//! and the app only validates its JWT access tokens (see `oauth_external`).
use crate::oauth_external::{claim_list, ExternalIssuer, FetchFn, FetchRequest};
use axum::body::{Body, Bytes};
use axum::extract::{ConnectInfo, Request};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::Response;
use axum::routing::any;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use termclaw_core::core::Core;
use termclaw_core::util::{get, js_string, now_ms, truthy};

pub const ACCESS_TTL: i64 = 3600; // seconds
const CODE_TTL: i64 = 120 * 1000;
const REQUEST_TTL: i64 = 5 * 60 * 1000; // time the user has to approve in the app
const MAX_PENDING: usize = 3;
const MAX_CLIENTS: usize = 200;
const MAX_BODY: usize = 64 * 1024;
pub const SCOPES: [&str; 2] = ["mcp:read", "mcp:full"];

pub(crate) fn sha256_hex(s: &str) -> String {
    let d = Sha256::digest(s.as_bytes());
    d.iter().map(|b| format!("{b:02x}")).collect()
}

fn rnd(n: usize) -> String {
    let mut b = vec![0u8; n];
    rand::thread_rng().fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

fn is_loopback_host(h: &str) -> bool {
    h == "localhost" || h == "127.0.0.1" || h == "[::1]"
}

/// Redirect URIs: https, or http on a loopback address (native clients such as Claude Code).
pub fn valid_redirect(uri: &str) -> bool {
    match url::Url::parse(uri) {
        Ok(u) => {
            if u.fragment().is_some_and(|f| !f.is_empty()) {
                return false;
            }
            u.scheme() == "https" || (u.scheme() == "http" && u.host_str().is_some_and(is_loopback_host))
        }
        Err(_) => false,
    }
}

/// Exact match, except that loopback redirects match on any port (RFC 8252 7.3).
pub fn redirect_matches(registered: &str, uri: &str) -> bool {
    if registered == uri {
        return true;
    }
    let (Ok(a), Ok(b)) = (url::Url::parse(registered), url::Url::parse(uri)) else { return false };
    let (ah, bh) = (a.host_str().unwrap_or(""), b.host_str().unwrap_or(""));
    a.scheme() == "http"
        && is_loopback_host(ah)
        && is_loopback_host(bh)
        && ah == bh
        && a.path() == b.path()
        && a.query().filter(|q| !q.is_empty()) == b.query().filter(|q| !q.is_empty())
}

/// `new URL(u).host` (with a non-default port), else the input.
pub fn host_of(u: &str) -> String {
    match url::Url::parse(u) {
        Ok(p) if p.host_str().is_some() => match p.port() {
            Some(port) => format!("{}:{port}", p.host_str().unwrap()),
            None => p.host_str().unwrap().to_string(),
        },
        _ => u.to_string(),
    }
}

fn esc(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '&' => o.push_str("&amp;"),
            '<' => o.push_str("&lt;"),
            '>' => o.push_str("&gt;"),
            '"' => o.push_str("&quot;"),
            '\'' => o.push_str("&#39;"),
            c => o.push(c),
        }
    }
    o
}

fn slice100(s: &str) -> String {
    s.chars().take(100).collect()
}

/// `String(v || dflt)`.
fn js_or(v: &Value, dflt: &str) -> String {
    if truthy(v) {
        js_string(v)
    } else {
        dflt.to_string()
    }
}

fn split_ws_comma(s: &str) -> Vec<String> {
    s.split(|c: char| c.is_whitespace() || c == ',').filter(|x| !x.is_empty()).map(String::from).collect()
}

/// Identity of a bearer token issued by OAuth (built-in or external).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OAuthCtx {
    pub token_id: String,
    pub token_name: String,
    pub read_only: bool,
}

impl OAuthCtx {
    /// `{tokenId, tokenName, readOnly}` like the JS context object.
    pub fn to_json(&self) -> Value {
        json!({"tokenId": self.token_id, "tokenName": self.token_name, "readOnly": self.read_only})
    }
}

/// Settings for an external issuer (`_ext()`).
#[derive(Clone, Debug)]
pub struct ExternalConfig {
    pub issuer: String,
    pub audiences: Vec<String>,
    pub groups_claim: String,
    pub allowed_group: String,
    pub full_group: String,
    pub scopes: Vec<String>,
}

#[derive(Clone, Debug)]
struct Client {
    client_id: String,
    client_name: String,
    redirect_uris: Vec<String>,
    cimd: bool,
}

struct Pending {
    id: String,
    client: Client,
    redirect_uri: String,
    redirect_host: String,
    state: Option<String>,
    issuer: String,
    challenge: Option<String>,
    resource: String,
    scope: String,
    remote: Option<String>,
    created: i64,
    decision: Option<String>, // redirect location
}

struct Code {
    client_id: String,
    client_name: String,
    redirect_uri: String,
    challenge: Option<String>,
    #[allow(dead_code)]
    resource: String,
    read_only: bool,
    redirect_host: String,
    expires: i64,
}

#[derive(Default)]
struct State {
    pending: Vec<Pending>, // insertion order, like the JS Map
    codes: HashMap<String, Code>,
    cimd_cache: HashMap<String, (Client, i64)>,
    verified: HashMap<String, (OAuthCtx, i64)>,
}

struct OAuthError {
    code: &'static str,
    message: String,
    status: u16,
}

fn oauth_error(code: &'static str, message: impl Into<String>) -> OAuthError {
    OAuthError { code, message: message.into(), status: 400 }
}

type Listener<T> = Arc<dyn Fn(&T) + Send + Sync>;

/// The OAuth server. Grants and registered clients live in `store.data.oauthGrants` /
/// `store.data.oauthClients` (hashes only); pending sign-ins, codes and caches in memory.
pub struct OAuthServer {
    core: Weak<Core>,
    fetch: FetchFn,
    pub issuer: ExternalIssuer,
    st: Mutex<State>,
    on_request: Mutex<Vec<Listener<Value>>>,
    on_decided: Mutex<Vec<Listener<String>>>,
    on_revoked: Mutex<Vec<Listener<Value>>>,
}

/// The app's OAuth server (module state, created on first use).
pub fn server(core: &Arc<Core>) -> Arc<OAuthServer> {
    let weak = Arc::downgrade(core);
    let holder = core.ext(move || ServerHolder(OAuthServer::new(weak, None)));
    holder.0.clone()
}

struct ServerHolder(Arc<OAuthServer>);

impl OAuthServer {
    /// `fetch` replaces the HTTP client (client metadata documents, external issuer), for tests.
    pub fn new(core: Weak<Core>, fetch: Option<FetchFn>) -> Arc<OAuthServer> {
        let fetch = fetch.unwrap_or_else(crate::oauth_external::default_fetch);
        Arc::new(OAuthServer {
            core,
            issuer: ExternalIssuer::new(Some(fetch.clone())),
            fetch,
            st: Mutex::new(State::default()),
            on_request: Mutex::new(vec![]),
            on_decided: Mutex::new(vec![]),
            on_revoked: Mutex::new(vec![]),
        })
    }

    // ---------- events ----------
    /// 'request': a sign-in waits for approval (payload = public request object).
    pub fn on_request(&self, f: impl Fn(&Value) + Send + Sync + 'static) {
        self.on_request.lock().unwrap().push(Arc::new(f));
    }
    /// 'decided': a request was approved, denied or expired (payload = request id).
    pub fn on_decided(&self, f: impl Fn(&String) + Send + Sync + 'static) {
        self.on_decided.lock().unwrap().push(Arc::new(f));
    }
    /// 'revoked': a grant was revoked (payload = the grant; its sessions must be dropped:
    /// their `tokenId` is `"oauth:" + grant.id`).
    pub fn on_revoked(&self, f: impl Fn(&Value) + Send + Sync + 'static) {
        self.on_revoked.lock().unwrap().push(Arc::new(f));
    }
    fn emit<T>(list: &Mutex<Vec<Listener<T>>>, v: &T) {
        let l = list.lock().unwrap().clone();
        for f in l {
            f(v);
        }
    }

    fn audit(&self, entry: Value) {
        if let Some(c) = self.core.upgrade() {
            c.audit.add(entry);
        }
    }

    fn mcp_settings(&self) -> Value {
        match self.core.upgrade() {
            Some(c) => get(c.store().settings(), "mcp").clone(),
            None => Value::Null,
        }
    }

    pub fn enabled(&self) -> bool {
        truthy(get(&self.mcp_settings(), "oauth"))
    }

    pub fn external(&self) -> bool {
        let m = self.mcp_settings();
        truthy(get(&m, "oauth")) && get(&m, "oauthMode") == "external"
    }

    pub fn ext_config(&self) -> ExternalConfig {
        let m = self.mcp_settings();
        ExternalConfig {
            issuer: js_or(get(&m, "oauthIssuer"), "").trim().to_string(),
            audiences: split_ws_comma(&js_or(get(&m, "oauthAudience"), "")),
            groups_claim: js_or(get(&m, "oauthGroupsClaim"), "groups").trim().to_string(),
            allowed_group: js_or(get(&m, "oauthAllowedGroup"), "").trim().to_string(),
            full_group: js_or(get(&m, "oauthFullGroup"), "").trim().to_string(),
            scopes: js_or(get(&m, "oauthScopes"), "openid profile email").split_whitespace().map(String::from).collect(),
        }
    }

    /// Connection test for the settings page (`oauthTestIssuer`).
    pub async fn test_issuer(&self, issuer: &str) -> Result<Value, String> {
        self.issuer.test(issuer.trim()).await
    }

    /// Base URL of the server as clients see it: the configured public MCP URL without /mcp,
    /// otherwise derived from the request (reverse proxies set X-Forwarded-Proto / -Host).
    pub fn base_url(&self, headers: &HeaderMap) -> String {
        let m = self.mcp_settings();
        let public = js_or(get(&m, "publicUrl"), "");
        let public = public.trim().trim_end_matches('/');
        if !public.is_empty() {
            return public.strip_suffix("/mcp").unwrap_or(public).to_string();
        }
        let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok()).unwrap_or("").to_string();
        let proto = h("x-forwarded-proto").split(',').next().unwrap_or("").trim().to_string();
        let proto = if proto.is_empty() { "http".to_string() } else { proto };
        let fh = h("x-forwarded-host");
        let host_h = h("host");
        let host = if !fh.is_empty() { fh } else if !host_h.is_empty() { host_h } else { "localhost".into() };
        let host = host.split(',').next().unwrap_or("").trim().to_string();
        format!("{proto}://{host}")
    }

    pub fn resource_url(&self, headers: &HeaderMap) -> String {
        self.base_url(headers) + "/mcp"
    }

    /// WWW-Authenticate value for a 401 on /mcp.
    pub fn challenge(&self, headers: &HeaderMap) -> String {
        if !self.enabled() {
            return "Bearer".into();
        }
        let scopes: Vec<String> = if self.external() { self.ext_config().scopes } else { SCOPES.iter().map(|s| s.to_string()).collect() };
        format!(
            "Bearer resource_metadata=\"{}/.well-known/oauth-protected-resource\", scope=\"{}\"",
            self.base_url(headers),
            scopes.join(" ")
        )
    }

    // ---------- grants ----------
    pub fn list_grants(&self) -> Value {
        let Some(c) = self.core.upgrade() else { return json!([]) };
        let st = c.store();
        let list = st.data.get("oauthGrants").and_then(Value::as_array).cloned().unwrap_or_default();
        Value::Array(
            list.into_iter()
                .map(|mut g| {
                    if let Some(o) = g.as_object_mut() {
                        for k in ["refreshHash", "accessHash", "accessExp"] {
                            o.remove(k);
                        }
                    }
                    g
                })
                .collect(),
        )
    }

    pub fn revoke_grant(&self, id: &str) {
        let Some(c) = self.core.upgrade() else { return };
        let g = {
            let mut st = c.store();
            let Some(g) = grants_mut(&mut st.data).iter_mut().find(|x| get(x, "id") == id) else { return };
            g["revoked"] = Value::Bool(true);
            g["refreshHash"] = Value::Null;
            g["accessHash"] = Value::Null;
            let g = g.clone();
            st.save();
            g
        };
        Self::emit(&self.on_revoked, &g);
        self.audit(json!({"source": "app", "action": "oauth.revoke", "detail": js_string(get(&g, "clientName"))}));
    }

    pub fn delete_grant(&self, id: &str) {
        self.revoke_grant(id);
        let Some(c) = self.core.upgrade() else { return };
        let mut st = c.store();
        grants_mut(&mut st.data).retain(|x| get(x, "id") != id);
        st.save();
    }

    /// Context for a bearer token issued by OAuth (built-in or the external provider), or None.
    /// `remote` (X-Forwarded-For or the peer address) is only used for audit entries.
    pub async fn authenticate(&self, token: &str, remote: Option<&str>) -> Option<OAuthCtx> {
        if !self.enabled() || token.is_empty() {
            return None;
        }
        if self.external() {
            return self.authenticate_external(token, remote).await;
        }
        if !token.starts_with("atmo_") {
            return None;
        }
        let h = sha256_hex(token);
        let c = self.core.upgrade()?;
        let mut st = c.store();
        let g = grants_mut(&mut st.data).iter_mut().find(|x| get(x, "accessHash") == h.as_str() && !truthy(get(x, "revoked")))?;
        if g.get("accessExp").and_then(Value::as_f64).is_some_and(|e| e < now_ms() as f64) {
            return None;
        }
        g["lastUsed"] = Value::from(now_ms());
        Some(OAuthCtx {
            token_id: format!("oauth:{}", js_string(get(g, "id"))),
            token_name: format!("{} (OAuth)", js_string(get(g, "clientName"))),
            read_only: truthy(get(g, "readOnly")),
        })
    }

    async fn authenticate_external(&self, token: &str, remote: Option<&str>) -> Option<OAuthCtx> {
        if !token.contains('.') {
            return None; // app tokens (termclaw_...) are checked by the caller
        }
        let h = sha256_hex(token);
        if let Some((ctx, exp)) = self.st.lock().unwrap().verified.get(&h) {
            if *exp > now_ms() {
                return Some(ctx.clone());
            }
        }
        let cfg = self.ext_config();
        let claims = match self.issuer.verify(token, &cfg.issuer, &cfg.audiences).await {
            Ok(c) => c,
            Err(e) => {
                let mut entry = json!({"source": "external", "action": "oauth.reject", "detail": e});
                if let Some(r) = remote {
                    entry["remote"] = Value::from(r);
                }
                self.audit(entry);
                return None;
            }
        };
        let groups = claim_list(&claims, &cfg.groups_claim);
        let user = ["preferred_username", "email", "name", "sub"]
            .iter()
            .map(|k| get(&claims, k))
            .find(|v| truthy(v))
            .map(js_string)
            .unwrap_or_else(|| "undefined".into());
        if !cfg.allowed_group.is_empty() && !groups.contains(&cfg.allowed_group) {
            self.audit(json!({"source": "external", "action": "oauth.reject", "detail": format!("{user}: not in group {}", cfg.allowed_group)}));
            return None;
        }
        let ctx = OAuthCtx {
            token_id: format!("ext:{}", js_string(get(&claims, "sub"))),
            token_name: format!("{user} ({})", host_of(&cfg.issuer)),
            read_only: !cfg.full_group.is_empty() && !groups.contains(&cfg.full_group),
        };
        let exp = get(&claims, "exp").as_f64().unwrap_or(0.0) as i64 * 1000;
        let mut st = self.st.lock().unwrap();
        if st.verified.len() > 500 {
            st.verified.clear();
        }
        st.verified.insert(h, (ctx.clone(), exp.min(now_ms() + 5 * 60 * 1000)));
        Some(ctx)
    }

    // ---------- user decisions ----------
    pub fn list_pending(&self) -> Value {
        let st = self.st.lock().unwrap();
        Value::Array(st.pending.iter().filter(|r| r.decision.is_none()).map(public_request).collect())
    }

    /// `decide(id, {approve, readOnly = true})`; false when the request is unknown or already decided.
    pub fn decide(self: &Arc<Self>, id: &str, decision: &Value) -> bool {
        let approve = truthy(get(decision, "approve"));
        let read_only = match decision.get("readOnly") {
            None => true,
            Some(v) => truthy(v),
        };
        let audit_entry;
        {
            let mut st = self.st.lock().unwrap();
            let State { pending, codes, .. } = &mut *st;
            let Some(r) = pending.iter_mut().find(|r| r.id == id) else { return false };
            if r.decision.is_some() {
                return false;
            }
            if !approve {
                r.decision = Some(redirect(r, &[("error", "access_denied"), ("error_description", "The user denied access in TermClaw")]));
                audit_entry = json!({"source": "app", "action": "oauth.deny", "detail": format!("{} → {}", r.client.client_name, r.redirect_host)});
            } else {
                let code = rnd(32);
                codes.insert(
                    sha256_hex(&code),
                    Code {
                        client_id: r.client.client_id.clone(),
                        client_name: r.client.client_name.clone(),
                        redirect_uri: r.redirect_uri.clone(),
                        challenge: r.challenge.clone(),
                        resource: r.resource.clone(),
                        read_only,
                        redirect_host: r.redirect_host.clone(),
                        expires: now_ms() + CODE_TTL,
                    },
                );
                r.decision = Some(redirect(r, &[("code", &code)]));
                audit_entry = json!({"source": "app", "action": "oauth.approve", "detail": format!("{} → {}{}", r.client.client_name, r.redirect_host, if read_only { " (read-only)" } else { " (full)" })});
            }
        }
        self.audit(audit_entry);
        Self::emit(&self.on_decided, &id.to_string());
        let id2 = id.to_string();
        self.later(60_000, move |s| s.st.lock().unwrap().pending.retain(|r| r.id != id2));
        true
    }

    /// Runs `f` after `ms` if a tokio runtime is available (like an unref'd `setTimeout`).
    fn later(self: &Arc<Self>, ms: u64, f: impl FnOnce(Arc<Self>) + Send + 'static) {
        if let Ok(h) = tokio::runtime::Handle::try_current() {
            let weak = Arc::downgrade(self);
            h.spawn(async move {
                tokio::time::sleep(Duration::from_millis(ms)).await;
                if let Some(s) = weak.upgrade() {
                    f(s);
                }
            });
        }
    }

    // ---------- HTTP ----------
    /// True for the paths this server answers (metadata and `/oauth/...`).
    pub fn is_oauth_path(path: &str) -> bool {
        is_meta(path) || path.starts_with("/oauth/")
    }

    /// Axum routes for all OAuth paths, to merge into the MCP server's router. The remote address
    /// is X-Forwarded-For, else `ConnectInfo<SocketAddr>` (serve with `into_make_service_with_connect_info`).
    pub fn router<S: Clone + Send + Sync + 'static>(self: &Arc<Self>) -> Router<S> {
        let mut r = Router::new();
        for p in [
            "/.well-known/oauth-protected-resource",
            "/.well-known/oauth-authorization-server",
            "/.well-known/openid-configuration",
            "/oauth",
        ] {
            for path in [p.to_string(), format!("{p}/*rest")] {
                if path == "/oauth" {
                    continue;
                }
                let me = self.clone();
                r = r.route(
                    &path,
                    any(move |req: Request| async move {
                        let remote = remote_of(&req);
                        match me.handle(req, remote).await {
                            Ok(res) => res,
                            Err(_) => status_only(404, &[]),
                        }
                    }),
                );
            }
        }
        r
    }

    /// Handles OAuth paths; gives the request back for everything else (JS `handle` returning false).
    pub async fn handle(self: &Arc<Self>, req: Request, remote: Option<String>) -> Result<Response, Request> {
        let p = req.uri().path().to_string();
        let meta = is_meta(&p);
        if !meta && !p.starts_with("/oauth/") {
            return Err(req);
        }
        if !self.enabled() {
            return Ok(status_only(404, &[]));
        }
        if req.method() == Method::OPTIONS {
            return Ok(status_only(204, &CORS));
        }
        let headers = req.headers().clone();
        let base = self.base_url(&headers);

        if p.starts_with("/.well-known/oauth-protected-resource") {
            if self.external() {
                let cfg = self.ext_config();
                return Ok(json_res(200, &json!({"resource": base.clone() + "/mcp", "authorization_servers": [cfg.issuer], "scopes_supported": cfg.scopes, "bearer_methods_supported": ["header"], "resource_name": "TermClaw"})));
            }
            return Ok(json_res(200, &json!({"resource": base.clone() + "/mcp", "authorization_servers": [base], "scopes_supported": SCOPES, "bearer_methods_supported": ["header"], "resource_name": "TermClaw"})));
        }
        // With an external provider the app has no authorization server endpoints of its own.
        if self.external() {
            return Ok(status_only(404, &CORS));
        }
        if meta {
            return Ok(json_res(
                200,
                &json!({
                    "issuer": base,
                    "authorization_endpoint": format!("{base}/oauth/authorize"),
                    "token_endpoint": format!("{base}/oauth/token"),
                    "registration_endpoint": format!("{base}/oauth/register"),
                    "revocation_endpoint": format!("{base}/oauth/revoke"),
                    "response_types_supported": ["code"],
                    "grant_types_supported": ["authorization_code", "refresh_token"],
                    "code_challenge_methods_supported": ["S256"],
                    "token_endpoint_auth_methods_supported": ["none"],
                    "client_id_metadata_document_supported": true,
                    "scopes_supported": ["mcp:read", "mcp:full", "offline_access"],
                    "authorization_response_iss_parameter_supported": true,
                }),
            ));
        }
        let method = req.method().clone();
        let query: HashMap<String, String> = form_urlencoded::parse(req.uri().query().unwrap_or("").as_bytes()).into_owned().collect();
        let result: Result<Response, OAuthError> = async {
            match (p.as_str(), &method) {
                ("/oauth/register", &Method::POST) => {
                    let (code, body) = self.register_client(&read_body(req).await?, remote.as_deref())?;
                    Ok(json_res(code, &body))
                }
                ("/oauth/token", &Method::POST) => {
                    let (code, body) = self.token(&read_body(req).await?, remote.as_deref())?;
                    Ok(json_res(code, &body))
                }
                ("/oauth/revoke", &Method::POST) => {
                    self.revoke_token(&read_body(req).await?);
                    Ok(json_res(200, &json!({})))
                }
                ("/oauth/authorize", &Method::GET) => Ok(self.authorize(&query, &base, remote).await),
                ("/oauth/authorize/status", &Method::GET) => {
                    let id = query.get("request").cloned().unwrap_or_default();
                    let st = self.st.lock().unwrap();
                    let out = match st.pending.iter().find(|r| r.id == id) {
                        Some(r) => match &r.decision {
                            Some(loc) => json!({"done": true, "location": loc}),
                            None => json!({"done": false}),
                        },
                        None => json!({"done": true, "error": "This sign-in request expired. Start again in your client."}),
                    };
                    Ok(json_res(200, &out))
                }
                _ => Ok(status_only(404, &[])),
            }
        }
        .await;
        Ok(result.unwrap_or_else(|e| json_res(e.status, &json!({"error": e.code, "error_description": e.message}))))
    }

    /// RFC 7591: public clients only (no secret); redirect URIs must be https or loopback.
    fn register_client(&self, body: &Value, remote: Option<&str>) -> Result<(u16, Value), OAuthError> {
        let uris: Vec<String> = body.get("redirect_uris").and_then(Value::as_array).map(|a| a.iter().map(js_string).collect()).unwrap_or_default();
        if uris.is_empty() || uris.len() > 10 || !uris.iter().all(|u| valid_redirect(u)) {
            return Err(oauth_error("invalid_redirect_uri", "redirect_uris must be https URLs or http loopback URLs"));
        }
        let name = slice100(&js_or(get(body, "client_name"), "MCP client"));
        let now = now_ms();
        let mut client = json!({
            "client_id": format!("atmc_{}", rnd(16)), "client_name": name, "redirect_uris": uris,
            "client_id_issued_at": now / 1000, "registered": now,
        });
        if let Some(r) = remote {
            client["remote"] = Value::from(r);
        }
        if let Some(c) = self.core.upgrade() {
            let mut st = c.store();
            let used: HashSet<String> = grants_mut(&mut st.data).iter().map(|g| js_string(get(g, "clientId"))).collect();
            let list = array_mut(&mut st.data, "oauthClients");
            list.push(client.clone());
            // Keep the list bounded: drop the oldest clients without an approved sign-in.
            while list.len() > MAX_CLIENTS {
                let i = list.iter().position(|c| !used.contains(&js_string(get(c, "client_id")))).unwrap_or(0);
                list.remove(i);
            }
            st.save();
        }
        let hosts: Vec<String> = uris.iter().map(|u| host_of(u)).collect();
        let mut entry = json!({"source": "external", "action": "oauth.register", "detail": format!("{name} ({})", hosts.join(", "))});
        if let Some(r) = remote {
            entry["remote"] = Value::from(r);
        }
        self.audit(entry);
        let o = client.as_object_mut().unwrap();
        o.remove("registered");
        o.remove("remote");
        o.insert("grant_types".into(), json!(["authorization_code", "refresh_token"]));
        o.insert("response_types".into(), json!(["code"]));
        o.insert("token_endpoint_auth_method".into(), json!("none"));
        Ok((201, client))
    }

    async fn client(&self, client_id: &str) -> Result<Client, OAuthError> {
        if client_id.starts_with("https://") {
            return self.cimd(client_id).await;
        }
        let c = self.core.upgrade().and_then(|core| {
            let st = core.store();
            st.data.get("oauthClients").and_then(Value::as_array).and_then(|l| l.iter().find(|x| get(x, "client_id") == client_id).cloned())
        });
        let c = c.ok_or_else(|| oauth_error("invalid_client", "Unknown client_id"))?;
        Ok(Client {
            client_id: js_string(get(&c, "client_id")),
            client_name: js_string(get(&c, "client_name")),
            redirect_uris: get(&c, "redirect_uris").as_array().map(|a| a.iter().map(js_string).collect()).unwrap_or_default(),
            cimd: truthy(get(&c, "cimd")),
        })
    }

    /// Client ID Metadata Document: the client_id is an https URL serving the client's metadata.
    async fn cimd(&self, client_id: &str) -> Result<Client, OAuthError> {
        if let Some((c, exp)) = self.st.lock().unwrap().cimd_cache.get(client_id) {
            if *exp > now_ms() {
                return Ok(c.clone());
            }
        }
        let doc: Result<Value, String> = async {
            let r = (self.fetch)(FetchRequest { url: client_id.into(), timeout: Duration::from_millis(5000), follow_redirects: false }).await?;
            if !r.ok() {
                return Err(format!("HTTP {}", r.status));
            }
            if r.body.len() > 64 * 1024 {
                return Err("document too large".into());
            }
            serde_json::from_str(&r.body).map_err(|e| format!("Unexpected token in JSON: {e}"))
        }
        .await;
        let doc = doc.map_err(|e| oauth_error("invalid_client", format!("Client metadata document {client_id} could not be read: {e}")))?;
        if get(&doc, "client_id") != client_id {
            return Err(oauth_error("invalid_client", "client_id in the metadata document does not match its URL"));
        }
        let uris: Vec<String> = get(&doc, "redirect_uris").as_array().map(|a| a.iter().map(js_string).filter(|u| valid_redirect(u)).collect()).unwrap_or_default();
        if uris.is_empty() {
            return Err(oauth_error("invalid_client", "Client metadata document has no valid redirect_uris"));
        }
        let client = Client {
            client_id: client_id.into(),
            client_name: slice100(&js_or(get(&doc, "client_name"), &host_of(client_id))),
            redirect_uris: uris,
            cimd: true,
        };
        self.st.lock().unwrap().cimd_cache.insert(client_id.into(), (client.clone(), now_ms() + 3600 * 1000));
        Ok(client)
    }

    async fn authorize(self: &Arc<Self>, q: &HashMap<String, String>, base: &str, remote: Option<String>) -> Response {
        let qs = |k: &str| q.get(k).cloned().unwrap_or_default();
        // Errors before the redirect URI is verified are shown here, never redirected.
        let client = match self.client(&qs("client_id")).await {
            Ok(c) => c,
            Err(e) => return page(400, "Sign-in failed", &format!("<p>{}</p>", esc(&e.message))),
        };
        let mut redirect_uri = qs("redirect_uri");
        if redirect_uri.is_empty() && client.redirect_uris.len() == 1 {
            redirect_uri = client.redirect_uris[0].clone();
        }
        if !client.redirect_uris.iter().any(|r| redirect_matches(r, &redirect_uri)) {
            return page(400, "Sign-in failed", "<p>The redirect URI is not registered for this client.</p>");
        }
        let resource_q = qs("resource");
        let r = Pending {
            id: rnd(18),
            redirect_host: host_of(&redirect_uri),
            redirect_uri,
            client,
            state: q.get("state").cloned(),
            issuer: base.to_string(),
            challenge: q.get("code_challenge").cloned(),
            resource: if resource_q.is_empty() { format!("{base}/mcp") } else { resource_q.clone() },
            scope: qs("scope"),
            remote,
            created: now_ms(),
            decision: None,
        };
        let fail = |error: &str, desc: &str| status_only(302, &[("location", &redirect(&r, &[("error", error), ("error_description", desc)]))]);
        if qs("response_type") != "code" {
            return fail("unsupported_response_type", "Only response_type=code is supported");
        }
        if qs("code_challenge").is_empty() || qs("code_challenge_method") != "S256" {
            return fail("invalid_request", "PKCE with code_challenge_method=S256 is required");
        }
        if !resource_q.is_empty() && resource_q.trim_end_matches('/') != format!("{base}/mcp") {
            return fail("invalid_target", &format!("Unknown resource; use {base}/mcp"));
        }
        {
            let mut st = self.st.lock().unwrap();
            let now = now_ms();
            st.pending.retain(|x| now - x.created <= REQUEST_TTL);
            if st.pending.iter().filter(|x| x.decision.is_none()).count() >= MAX_PENDING {
                drop(st);
                return fail("temporarily_unavailable", "Too many sign-in requests are waiting for approval");
            }
        }
        let public = public_request(&r);
        let (id, client_name, redirect_host) = (r.id.clone(), r.client.client_name.clone(), r.redirect_host.clone());
        let mut entry = json!({"source": "external", "action": "oauth.authorize", "detail": format!("{client_name} → {redirect_host}")});
        if let Some(rm) = &r.remote {
            entry["remote"] = Value::from(rm.clone());
        }
        self.st.lock().unwrap().pending.push(r);
        let id2 = id.clone();
        self.later(REQUEST_TTL as u64, move |s| {
            let expired = {
                let mut st = s.st.lock().unwrap();
                let undecided = st.pending.iter().any(|x| x.id == id2 && x.decision.is_none());
                if undecided {
                    st.pending.retain(|x| x.id != id2);
                }
                undecided
            };
            if expired {
                Self::emit(&s.on_decided, &id2);
            }
        });
        self.audit(entry);
        Self::emit(&self.on_request, &public);
        page(
            200,
            "Approve in TermClaw",
            &format!(
                r#"
<p><b>{name}</b> wants to access your TermClaw.</p>
<p>Open the TermClaw app on your computer and approve or deny the request there.<br>You will be sent back to <b>{host}</b> afterwards.</p>
<p id="st" class="muted">Waiting for approval…</p>
<script>
(function poll(){{fetch('authorize/status?request={id}').then(function(r){{return r.json()}}).then(function(s){{
  if(s.location){{document.getElementById('st').textContent='Done, returning…';location.replace(s.location);}}
  else if(s.error){{document.getElementById('st').textContent=s.error;}}
  else setTimeout(poll,1500);
}}).catch(function(){{setTimeout(poll,3000)}});}})();
</script>"#,
                name = esc(&client_name),
                host = esc(&redirect_host),
            ),
        )
    }

    fn token(&self, body: &Value, remote: Option<&str>) -> Result<(u16, Value), OAuthError> {
        let bs = |k: &str| js_or(get(body, k), "");
        let other_client = |expected: &str| truthy(get(body, "client_id")) && get(body, "client_id") != expected;
        let grant_type = get(body, "grant_type");
        if grant_type == "authorization_code" {
            let c = self.st.lock().unwrap().codes.remove(&sha256_hex(&bs("code")));
            let c = match c {
                Some(c) if c.expires >= now_ms() => c,
                _ => return Err(oauth_error("invalid_grant", "Authorization code is invalid or expired")),
            };
            if other_client(&c.client_id) {
                return Err(oauth_error("invalid_grant", "Code was issued to another client"));
            }
            if truthy(get(body, "redirect_uri")) && get(body, "redirect_uri") != c.redirect_uri.as_str() {
                return Err(oauth_error("invalid_grant", "redirect_uri does not match"));
            }
            let verifier = bs("code_verifier");
            let digest = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
            if verifier.is_empty() || Some(digest) != c.challenge {
                return Err(oauth_error("invalid_grant", "PKCE verification failed"));
            }
            let mut g = json!({
                "id": uuid::Uuid::new_v4().to_string(), "clientId": c.client_id, "clientName": c.client_name,
                "redirectHost": c.redirect_host, "readOnly": c.read_only, "created": now_ms(), "lastUsed": null, "revoked": false,
            });
            let out = issue(&mut g);
            if let Some(core) = self.core.upgrade() {
                let mut st = core.store();
                grants_mut(&mut st.data).push(g);
                st.save();
            }
            let mut entry = json!({"source": "external", "action": "oauth.token", "detail": c.client_name});
            if let Some(r) = remote {
                entry["remote"] = Value::from(r);
            }
            self.audit(entry);
            return Ok((200, out));
        }
        if grant_type == "refresh_token" {
            let h = sha256_hex(&bs("refresh_token"));
            let core = self.core.upgrade().ok_or_else(|| oauth_error("invalid_grant", "Refresh token is invalid or revoked"))?;
            let mut st = core.store();
            let g = grants_mut(&mut st.data)
                .iter_mut()
                .find(|x| get(x, "refreshHash") == h.as_str() && !truthy(get(x, "revoked")))
                .ok_or_else(|| oauth_error("invalid_grant", "Refresh token is invalid or revoked"))?;
            if other_client(&js_string(get(g, "clientId"))) {
                return Err(oauth_error("invalid_grant", "Refresh token was issued to another client"));
            }
            let out = issue(g);
            st.save();
            return Ok((200, out));
        }
        Err(oauth_error("unsupported_grant_type", "Use authorization_code or refresh_token"))
    }

    /// RFC 7009: revoking an access or refresh token ends the grant.
    fn revoke_token(&self, body: &Value) {
        let h = sha256_hex(&js_or(get(body, "token"), ""));
        let id = self.core.upgrade().and_then(|c| {
            let st = c.store();
            st.data
                .get("oauthGrants")
                .and_then(Value::as_array)
                .and_then(|l| l.iter().find(|x| get(x, "accessHash") == h.as_str() || get(x, "refreshHash") == h.as_str()).map(|g| js_string(get(g, "id"))))
        });
        if let Some(id) = id {
            self.revoke_grant(&id);
        }
    }
}

/// New access token and rotated refresh token for a grant (the caller saves the store).
fn issue(g: &mut Value) -> Value {
    let access = format!("atmo_{}", rnd(32));
    let refresh = format!("atmr_{}", rnd(32));
    g["accessHash"] = Value::from(sha256_hex(&access));
    g["accessExp"] = Value::from(now_ms() + ACCESS_TTL * 1000);
    g["refreshHash"] = Value::from(sha256_hex(&refresh));
    g["lastUsed"] = Value::from(now_ms());
    let scope = if truthy(get(g, "readOnly")) { "mcp:read" } else { "mcp:read mcp:full" };
    json!({"access_token": access, "token_type": "Bearer", "expires_in": ACCESS_TTL, "refresh_token": refresh, "scope": scope})
}

fn array_mut<'a>(data: &'a mut Value, key: &str) -> &'a mut Vec<Value> {
    if !data[key].is_array() {
        data[key] = json!([]);
    }
    data[key].as_array_mut().unwrap()
}

fn grants_mut(data: &mut Value) -> &mut Vec<Value> {
    array_mut(data, "oauthGrants")
}

fn is_meta(p: &str) -> bool {
    p.starts_with("/.well-known/oauth-protected-resource")
        || p.starts_with("/.well-known/oauth-authorization-server")
        || p.starts_with("/.well-known/openid-configuration")
}

fn public_request(r: &Pending) -> Value {
    let mut m = Map::new();
    m.insert("id".into(), json!(r.id));
    m.insert("clientName".into(), json!(r.client.client_name));
    m.insert("clientId".into(), json!(r.client.client_id));
    m.insert("redirectHost".into(), json!(r.redirect_host));
    m.insert("scope".into(), json!(r.scope));
    if let Some(rm) = &r.remote {
        m.insert("remote".into(), json!(rm));
    }
    m.insert("created".into(), json!(r.created));
    m.insert("cimd".into(), json!(r.client.cimd));
    Value::Object(m)
}

/// The redirect URI with `params`, `state` and `iss` set (URLSearchParams.set semantics).
fn redirect(r: &Pending, params: &[(&str, &str)]) -> String {
    let Ok(mut u) = url::Url::parse(&r.redirect_uri) else { return r.redirect_uri.clone() };
    let mut pairs: Vec<(String, String)> = u.query_pairs().into_owned().collect();
    let mut set = |k: &str, v: &str| {
        if let Some(i) = pairs.iter().position(|(pk, _)| pk == k) {
            pairs[i].1 = v.to_string();
            let mut n = 0;
            pairs.retain(|(pk, _)| {
                if pk == k {
                    n += 1;
                    n == 1
                } else {
                    true
                }
            });
        } else {
            pairs.push((k.into(), v.into()));
        }
    };
    for (k, v) in params {
        set(k, v);
    }
    if let Some(s) = &r.state {
        set("state", s);
    }
    set("iss", &r.issuer);
    u.query_pairs_mut().clear().extend_pairs(pairs.iter());
    u.to_string()
}

const CORS: [(&str, &str); 3] = [
    ("access-control-allow-origin", "*"),
    ("access-control-allow-headers", "authorization, content-type, mcp-protocol-version"),
    ("access-control-allow-methods", "GET, POST, OPTIONS"),
];

fn status_only(status: u16, headers: &[(&str, &str)]) -> Response {
    let mut b = Response::builder().status(StatusCode::from_u16(status).unwrap_or(StatusCode::NOT_FOUND));
    for (k, v) in headers {
        b = b.header(*k, *v);
    }
    b.body(Body::empty()).unwrap()
}

fn json_res(status: u16, obj: &Value) -> Response {
    let mut b = Response::builder()
        .status(StatusCode::from_u16(status).unwrap_or(StatusCode::BAD_REQUEST))
        .header("content-type", "application/json")
        .header("cache-control", "no-store");
    for (k, v) in CORS {
        b = b.header(k, v);
    }
    b.body(Body::from(obj.to_string())).unwrap()
}

fn page(status: u16, title: &str, body: &str) -> Response {
    Response::builder()
        .status(StatusCode::from_u16(status).unwrap())
        .header("content-type", "text/html; charset=utf-8")
        .header("cache-control", "no-store")
        .header("x-frame-options", "DENY")
        .body(Body::from(html_page(title, body)))
        .unwrap()
}

fn html_page(title: &str, body: &str) -> String {
    format!(
        r#"<!doctype html><html><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1"><title>{t}</title>
<style>body{{font-family:system-ui,sans-serif;max-width:520px;margin:60px auto;padding:0 16px;color:#222;background:#fafafa;line-height:1.5}}
h1{{font-size:20px}}.muted{{color:#777}}@media(prefers-color-scheme:dark){{body{{background:#1b1b1d;color:#ddd}}.muted{{color:#999}}}}</style></head>
<body><h1>{t}</h1>{body}</body></html>"#,
        t = esc(title)
    )
}

/// X-Forwarded-For, else the peer address from `ConnectInfo` (JS `fwd || remote`).
pub fn remote_of(req: &Request) -> Option<String> {
    let fwd = req.headers().get("x-forwarded-for").and_then(|v| v.to_str().ok()).filter(|s| !s.is_empty());
    if let Some(f) = fwd {
        return Some(f.to_string());
    }
    req.extensions().get::<ConnectInfo<SocketAddr>>().map(|c| c.0.ip().to_string())
}

/// Token and revoke requests are form-urlencoded (RFC 6749); registration is JSON.
async fn read_body(req: Request) -> Result<Value, OAuthError> {
    let json_ct = req
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|ct| ct.to_ascii_lowercase().contains("json"));
    let bytes: Bytes = axum::body::to_bytes(req.into_body(), MAX_BODY).await.map_err(|_| oauth_error("invalid_request", "Request too large"))?;
    let text = String::from_utf8_lossy(&bytes);
    if json_ct {
        let t = if text.is_empty() { "{}" } else { &text };
        return serde_json::from_str(t).map_err(|_| oauth_error("invalid_request", "Invalid JSON"));
    }
    let mut m = Map::new();
    for (k, v) in form_urlencoded::parse(text.as_bytes()).into_owned() {
        m.insert(k, Value::String(v));
    }
    Ok(Value::Object(m))
}

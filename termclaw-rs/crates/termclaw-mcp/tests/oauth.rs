//! Port of test/mcp-oauth.test.js and test/mcp-oauth-external.test.js, over a real local listener.
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use ring::signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING};
use rsa::traits::PublicKeyParts;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, OnceLock};
use termclaw_core::api::dispatch;
use termclaw_core::core::{CliOptions, Core};
use termclaw_core::platform::HeadlessPlatform;
use termclaw_mcp::oauth::{self, redirect_matches, valid_redirect, OAuthServer};
use termclaw_mcp::oauth_external::{ExternalIssuer, FetchFn, FetchResponse};

fn setup(mcp: Value) -> (tempfile::TempDir, Arc<Core>) {
    std::env::set_var("TERMCLAW_SECRETS", "plain");
    std::env::set_var("TERMCLAW_NO_DESKTOP_NOTIFICATIONS", "1");
    let dir = tempfile::tempdir().unwrap();
    let core = Core::new(dir.path().to_path_buf(), Arc::new(HeadlessPlatform::default()), CliOptions::default(), &[termclaw_mcp::register]);
    set_mcp(&core, json!({"oauth": true, "publicUrl": ""}));
    set_mcp(&core, mcp);
    (dir, core)
}

fn set_mcp(core: &Arc<Core>, patch: Value) {
    let mut st = core.store();
    for (k, v) in patch.as_object().unwrap() {
        st.data["settings"]["mcp"][k] = v.clone();
    }
}

/// The OAuth routes plus a stand-in for /mcp that answers 401 with the challenge.
async fn serve(srv: &Arc<OAuthServer>) -> String {
    let s2 = srv.clone();
    let app: Router = srv.router().fallback(move |h: HeaderMap| {
        let s = s2.clone();
        async move { (StatusCode::UNAUTHORIZED, [("www-authenticate", s.challenge(&h))]).into_response() }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app.into_make_service_with_connect_info::<SocketAddr>()).await.unwrap() });
    base
}

fn http() -> reqwest::Client {
    reqwest::Client::builder().redirect(reqwest::redirect::Policy::none()).build().unwrap()
}

async fn get_json(c: &reqwest::Client, url: &str) -> Value {
    serde_json::from_str(&c.get(url).send().await.unwrap().text().await.unwrap()).unwrap()
}

async fn post_json(c: &reqwest::Client, url: &str, body: Value) -> (u16, Value) {
    let r = c.post(url).header("content-type", "application/json").body(body.to_string()).send().await.unwrap();
    let st = r.status().as_u16();
    (st, serde_json::from_str(&r.text().await.unwrap()).unwrap_or(Value::Null))
}

fn qs(pairs: &[(&str, &str)]) -> String {
    let mut s = form_urlencoded::Serializer::new(String::new());
    for (k, v) in pairs {
        s.append_pair(k, v);
    }
    s.finish()
}

async fn post_form(c: &reqwest::Client, url: &str, pairs: &[(&str, &str)]) -> (u16, Value) {
    let r = c.post(url).header("content-type", "application/x-www-form-urlencoded").body(qs(pairs)).send().await.unwrap();
    let st = r.status().as_u16();
    (st, serde_json::from_str(&r.text().await.unwrap()).unwrap_or(Value::Null))
}

fn pkce() -> (String, String) {
    let mut b = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut b);
    let verifier = URL_SAFE_NO_PAD.encode(b);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
    (verifier, challenge)
}

fn param(loc: &str, key: &str) -> Option<String> {
    url::Url::parse(loc).unwrap().query_pairs().find(|(k, _)| k == key).map(|(_, v)| v.into_owned())
}

fn capture_requests(srv: &OAuthServer) -> Arc<Mutex<Vec<Value>>> {
    let seen = Arc::new(Mutex::new(vec![]));
    let s2 = seen.clone();
    srv.on_request(move |r| s2.lock().unwrap().push(r.clone()));
    seen
}

async fn next_oauth_event(rx: &mut tokio::sync::broadcast::Receiver<termclaw_core::events::Event>) -> termclaw_core::events::Event {
    loop {
        let ev = rx.recv().await.unwrap();
        if ev.channel.starts_with("oauth:") {
            return ev;
        }
    }
}

fn last(seen: &Arc<Mutex<Vec<Value>>>) -> Value {
    seen.lock().unwrap().last().cloned().unwrap()
}

#[test]
fn redirect_uris_https_or_loopback() {
    assert!(valid_redirect("https://claude.ai/api/mcp/auth_callback"));
    assert!(valid_redirect("http://localhost:3118/callback"));
    assert!(!valid_redirect("http://evil.example.com/cb"));
    assert!(!valid_redirect("javascript:alert(1)"));
    assert!(redirect_matches("http://127.0.0.1/callback", "http://127.0.0.1:5555/callback"));
    assert!(!redirect_matches("http://127.0.0.1/callback", "http://127.0.0.1:5555/other"));
    assert!(!redirect_matches("https://claude.ai/api/mcp/auth_callback", "https://claude.ai/api/mcp/auth_callback2"));
}

#[tokio::test]
async fn oauth_flow_discovery_dcr_approval_pkce_refresh_revoke() {
    let (_d, core) = setup(json!({}));
    let srv = oauth::server(&core);
    let seen = capture_requests(&srv);
    let mut events = core.events.subscribe();
    let base = serve(&srv).await;
    let c = http();

    // 401 points at the protected resource metadata
    let r401 = c.post(format!("{base}/mcp")).send().await.unwrap();
    assert_eq!(r401.status().as_u16(), 401);
    let wa = r401.headers()["www-authenticate"].to_str().unwrap().to_string();
    assert!(wa.contains(&format!("resource_metadata=\"{base}/.well-known/oauth-protected-resource\"")), "{wa}");
    let prm = get_json(&c, &format!("{base}/.well-known/oauth-protected-resource")).await;
    assert_eq!(prm["resource"], format!("{base}/mcp"));
    assert_eq!(prm["authorization_servers"], json!([base]));
    let asm = get_json(&c, &format!("{base}/.well-known/oauth-authorization-server")).await;
    assert_eq!(asm["code_challenge_methods_supported"], json!(["S256"]));
    assert_eq!(asm["client_id_metadata_document_supported"], true);
    assert!(asm["token_endpoint_auth_methods_supported"].as_array().unwrap().contains(&json!("none")));
    let (reg_ep, auth_ep, token_ep) = (asm["registration_endpoint"].as_str().unwrap(), asm["authorization_endpoint"].as_str().unwrap(), asm["token_endpoint"].as_str().unwrap());

    // Dynamic client registration
    let cb = "https://claude.ai/api/mcp/auth_callback";
    let (st, client) = post_json(&c, reg_ep, json!({"client_name": "Claude", "redirect_uris": [cb]})).await;
    assert_eq!(st, 201);
    let client_id = client["client_id"].as_str().unwrap().to_string();
    let (st, _) = post_json(&c, reg_ep, json!({"redirect_uris": ["http://evil.example.com/cb"]})).await;
    assert_eq!(st, 400);

    // Authorization: waits for the user in the app
    let (verifier, challenge) = pkce();
    let q = qs(&[
        ("response_type", "code"),
        ("client_id", &client_id),
        ("redirect_uri", cb),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
        ("state", "xyz"),
        ("scope", "mcp:read mcp:full"),
        ("resource", &format!("{base}/mcp")),
    ]);
    let page = c.get(format!("{auth_ep}?{q}")).send().await.unwrap();
    assert_eq!(page.status().as_u16(), 200);
    assert!(page.text().await.unwrap().contains("Approve in TermClaw"));
    let request = last(&seen);
    assert_eq!(request["clientName"], "Claude");
    assert_eq!(request["redirectHost"], "claude.ai");
    let id = request["id"].as_str().unwrap().to_string();
    // main.js glue: renderer event + desktop notification
    let ev = next_oauth_event(&mut events).await;
    assert_eq!(ev.channel, "oauth:request");
    let notes = core.notification_log.lock().unwrap().clone();
    assert_eq!(notes.last().unwrap()["title"], "MCP sign-in request");
    assert_eq!(notes.last().unwrap()["body"], "Claude wants access (redirects to claude.ai). Approve or deny in the app.");
    assert_eq!(dispatch(&core, "oauthPending", vec![]).await.unwrap().as_array().unwrap().len(), 1);

    assert_eq!(get_json(&c, &format!("{base}/oauth/authorize/status?request={id}")).await, json!({"done": false}));
    assert_eq!(dispatch(&core, "oauthDecide", vec![json!(id), json!({"approve": true, "readOnly": false})]).await.unwrap(), true);
    let ev = next_oauth_event(&mut events).await;
    assert_eq!((ev.channel.as_str(), &ev.payload), ("oauth:decided", &json!({"id": id})));
    let st = get_json(&c, &format!("{base}/oauth/authorize/status?request={id}")).await;
    let loc = st["location"].as_str().unwrap();
    let u = url::Url::parse(loc).unwrap();
    assert_eq!(format!("{}{}", u.origin().ascii_serialization(), u.path()), cb);
    assert_eq!(param(loc, "state").as_deref(), Some("xyz"));
    assert_eq!(param(loc, "iss"), Some(base.clone()));
    let code = param(loc, "code").unwrap();

    // Token exchange: wrong verifier fails, right one works, code is single use
    let (st, wrong) = post_form(&c, token_ep, &[("grant_type", "authorization_code"), ("code", &code), ("client_id", &client_id), ("redirect_uri", cb), ("code_verifier", "nope")]).await;
    assert_eq!(st, 400);
    assert_eq!(wrong["error"], "invalid_grant");
    // the failed attempt consumed the code: start a new one
    c.get(format!("{auth_ep}?{q}")).send().await.unwrap();
    let id2 = last(&seen)["id"].as_str().unwrap().to_string();
    assert!(srv.decide(&id2, &json!({"approve": true, "readOnly": false})));
    let st = get_json(&c, &format!("{base}/oauth/authorize/status?request={id2}")).await;
    let code2 = param(st["location"].as_str().unwrap(), "code").unwrap();
    let (_, tok) = post_form(&c, token_ep, &[("grant_type", "authorization_code"), ("code", &code2), ("client_id", &client_id), ("redirect_uri", cb), ("code_verifier", &verifier)]).await;
    assert_eq!(tok["token_type"], "Bearer");
    let access = tok["access_token"].as_str().unwrap().to_string();
    let refresh = tok["refresh_token"].as_str().unwrap().to_string();
    assert!(access.starts_with("atmo_") && !refresh.is_empty());
    assert!(!srv.authenticate(&access, None).await.unwrap().read_only);
    let (st, _) = post_form(&c, token_ep, &[("grant_type", "authorization_code"), ("code", &code2), ("code_verifier", &verifier)]).await;
    assert_eq!(st, 400);

    // Refresh rotates: the old refresh token and the old access token stop working
    let (_, tok2) = post_form(&c, token_ep, &[("grant_type", "refresh_token"), ("refresh_token", &refresh), ("client_id", &client_id)]).await;
    let access2 = tok2["access_token"].as_str().unwrap().to_string();
    assert!(!access2.is_empty() && tok2["refresh_token"].as_str().unwrap() != refresh);
    assert_eq!(srv.authenticate(&access, None).await, None);
    let ctx = srv.authenticate(&access2, None).await.unwrap();
    assert_eq!(ctx.token_name, "Claude (OAuth)");
    let (_, reuse) = post_form(&c, token_ep, &[("grant_type", "refresh_token"), ("refresh_token", &refresh)]).await;
    assert_eq!(reuse["error"], "invalid_grant");

    // Revoke in the app
    let grants = dispatch(&core, "oauthGrants", vec![]).await.unwrap();
    let g = &grants[0];
    assert_eq!(g["clientName"], "Claude");
    assert!(g.get("refreshHash").is_none());
    assert_eq!(ctx.token_id, format!("oauth:{}", g["id"].as_str().unwrap()));
    let revoked = Arc::new(Mutex::new(vec![]));
    let r2 = revoked.clone();
    srv.on_revoked(move |g| r2.lock().unwrap().push(g["id"].clone()));
    assert_eq!(dispatch(&core, "oauthRevoke", vec![g["id"].clone()]).await.unwrap(), Value::Null);
    assert_eq!(revoked.lock().unwrap().clone(), vec![g["id"].clone()]);
    assert_eq!(srv.authenticate(&access2, None).await, None);
    dispatch(&core, "oauthDelete", vec![g["id"].clone()]).await.unwrap();
    assert_eq!(srv.list_grants(), json!([]));
}

#[tokio::test]
async fn oauth_denial_unknown_redirect_disabled() {
    let (_d, core) = setup(json!({"publicUrl": "https://termclaw.example.com/mcp"}));
    let srv = oauth::server(&core);
    let seen = capture_requests(&srv);
    let base = serve(&srv).await;
    let c = http();
    let prm = get_json(&c, &format!("{base}/.well-known/oauth-protected-resource/mcp")).await;
    assert_eq!(prm["resource"], "https://termclaw.example.com/mcp");
    let (_, client) = post_json(&c, &format!("{base}/oauth/register"), json!({"redirect_uris": ["http://127.0.0.1/callback"]})).await;
    let client_id = client["client_id"].as_str().unwrap();
    let (_, challenge) = pkce();
    let evil = c
        .get(format!("{base}/oauth/authorize?{}", qs(&[("response_type", "code"), ("client_id", client_id), ("redirect_uri", "https://evil.example.com/cb"), ("code_challenge", &challenge), ("code_challenge_method", "S256")])))
        .send()
        .await
        .unwrap();
    assert_eq!(evil.status().as_u16(), 400);
    let no_pkce = c
        .get(format!("{base}/oauth/authorize?{}", qs(&[("response_type", "code"), ("client_id", client_id), ("redirect_uri", "http://127.0.0.1:9999/callback")])))
        .send()
        .await
        .unwrap();
    assert_eq!(no_pkce.status().as_u16(), 302);
    assert!(no_pkce.headers()["location"].to_str().unwrap().contains("error=invalid_request"));
    c.get(format!(
        "{base}/oauth/authorize?{}",
        qs(&[("response_type", "code"), ("client_id", client_id), ("redirect_uri", "http://127.0.0.1:9999/callback"), ("code_challenge", &challenge), ("code_challenge_method", "S256"), ("state", "s1")])
    ))
    .send()
    .await
    .unwrap();
    let id = last(&seen)["id"].as_str().unwrap().to_string();
    assert!(srv.decide(&id, &json!({"approve": false})));
    assert!(!srv.decide(&id, &json!({"approve": true})));
    let st = get_json(&c, &format!("{base}/oauth/authorize/status?request={id}")).await;
    let loc = st["location"].as_str().unwrap();
    assert_eq!(url::Url::parse(loc).unwrap().port(), Some(9999));
    assert_eq!(param(loc, "error").as_deref(), Some("access_denied"));
    assert_eq!(param(loc, "state").as_deref(), Some("s1"));
    set_mcp(&core, json!({"oauth": false}));
    assert_eq!(c.get(format!("{base}/.well-known/oauth-authorization-server")).send().await.unwrap().status().as_u16(), 404);
    assert_eq!(c.get(format!("{base}/mcp")).send().await.unwrap().headers()["www-authenticate"], "Bearer");
}

#[tokio::test]
async fn oauth_client_id_metadata_document() {
    let (_d, core) = setup(json!({}));
    let doc_url = "https://claude.ai/oauth/mcp-client-metadata";
    let fetch: FetchFn = Arc::new(move |req| {
        let ok = req.url == doc_url;
        Box::pin(async move {
            let body = json!({"client_id": doc_url, "client_name": "Claude", "redirect_uris": ["https://claude.ai/api/mcp/auth_callback"]}).to_string();
            Ok(FetchResponse { status: if ok { 200 } else { 404 }, body })
        })
    });
    let srv = OAuthServer::new(Arc::downgrade(&core), Some(fetch));
    let seen = capture_requests(&srv);
    let base = serve(&srv).await;
    let (_, challenge) = pkce();
    let r = http()
        .get(format!(
            "{base}/oauth/authorize?{}",
            qs(&[("response_type", "code"), ("client_id", doc_url), ("redirect_uri", "https://claude.ai/api/mcp/auth_callback"), ("code_challenge", &challenge), ("code_challenge_method", "S256")])
        ))
        .send()
        .await
        .unwrap();
    assert_eq!(r.status().as_u16(), 200);
    let request = last(&seen);
    assert_eq!(request["clientName"], "Claude");
    assert_eq!(request["cimd"], true);
}

// ---------- external issuer ----------

struct Keys {
    rsa: rsa::RsaPrivateKey,
    ec_pkcs8: Vec<u8>,
}

fn keys() -> &'static Keys {
    static K: OnceLock<Keys> = OnceLock::new();
    K.get_or_init(|| Keys {
        rsa: rsa::RsaPrivateKey::new(&mut rand::thread_rng(), 2048).unwrap(),
        ec_pkcs8: EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &ring::rand::SystemRandom::new()).unwrap().as_ref().to_vec(),
    })
}

fn ec_pair() -> EcdsaKeyPair {
    EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &keys().ec_pkcs8, &ring::rand::SystemRandom::new()).unwrap()
}

fn enc(v: &Value) -> String {
    URL_SAFE_NO_PAD.encode(v.to_string())
}

/// A fake identity provider (like authentik) with discovery and JWKS, signing with RSA and EC keys.
struct Idp {
    issuer: String,
}

impl Idp {
    async fn start() -> Idp {
        let k = keys();
        let pubk = k.rsa.to_public_key();
        let point = ec_pair().public_key().as_ref().to_vec(); // 0x04 || x || y
        let jwks = json!({"keys": [
            {"kty": "RSA", "n": URL_SAFE_NO_PAD.encode(pubk.n().to_bytes_be()), "e": URL_SAFE_NO_PAD.encode(pubk.e().to_bytes_be()), "kid": "rsa1", "use": "sig", "alg": "RS256"},
            {"kty": "EC", "crv": "P-256", "x": URL_SAFE_NO_PAD.encode(&point[1..33]), "y": URL_SAFE_NO_PAD.encode(&point[33..65]), "kid": "ec1", "use": "sig", "alg": "ES256"},
        ]});
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let issuer = format!("http://{}/application/o/termclaw/", listener.local_addr().unwrap());
        let config = json!({"issuer": issuer, "jwks_uri": format!("{issuer}jwks/"), "authorization_endpoint": format!("{issuer}authorize/"), "code_challenge_methods_supported": ["S256"], "scopes_supported": ["openid", "profile", "email", "offline_access"]});
        let app = Router::new()
            .route("/application/o/termclaw/.well-known/openid-configuration", get(move || async move { axum::Json(config) }))
            .route("/application/o/termclaw/jwks/", get(move || async move { axum::Json(jwks) }));
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Idp { issuer }
    }

    fn sign_with(&self, claims: Value, kid: &str, alg: &str) -> String {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        let mut payload = json!({"iss": self.issuer, "exp": now + 300, "iat": now});
        for (k, v) in claims.as_object().unwrap() {
            payload[k] = v.clone();
        }
        let data = format!("{}.{}", enc(&json!({"alg": alg, "kid": kid, "typ": "JWT"})), enc(&payload));
        let sig = if alg == "ES256" {
            ec_pair().sign(&ring::rand::SystemRandom::new(), data.as_bytes()).unwrap().as_ref().to_vec()
        } else {
            keys().rsa.sign(rsa::Pkcs1v15Sign::new::<Sha256>(), &Sha256::digest(data.as_bytes())).unwrap()
        };
        format!("{data}.{}", URL_SAFE_NO_PAD.encode(sig))
    }

    fn sign(&self, claims: Value) -> String {
        self.sign_with(claims, "rsa1", "RS256")
    }
}

async fn err_of(ext: &ExternalIssuer, token: &str, issuer: &str) -> String {
    ext.verify(token, issuer, &["claude-client".to_string()]).await.unwrap_err()
}

#[tokio::test]
async fn external_issuer_discovery_rs256_es256_checks() {
    let idp = Idp::start().await;
    let ext = ExternalIssuer::new(None);
    let aud = ["claude-client".to_string()];
    let t = ext.test(&idp.issuer).await.unwrap();
    assert_eq!(t["keys"], 2);
    assert_eq!(t["registration"], false);
    assert_eq!(ext.verify(&idp.sign(json!({"sub": "u1", "aud": "claude-client"})), &idp.issuer, &aud).await.unwrap()["sub"], "u1");
    let es = idp.sign_with(json!({"sub": "u2", "aud": ["x", "claude-client"]}), "ec1", "ES256");
    assert_eq!(ext.verify(&es, &idp.issuer, &aud).await.unwrap()["sub"], "u2");
    assert!(err_of(&ext, &idp.sign(json!({"sub": "u", "aud": "other-app"})), &idp.issuer).await.contains("audience"));
    assert!(err_of(&ext, &idp.sign(json!({"sub": "u", "aud": "claude-client", "exp": 1000})), &idp.issuer).await.contains("expired"));
    assert!(err_of(&ext, &idp.sign(json!({"sub": "u", "aud": "claude-client", "iss": "https://evil.example.com/"})), &idp.issuer).await.contains("wrong issuer"));
    let good = idp.sign(json!({"sub": "u", "aud": "claude-client"}));
    let parts: Vec<&str> = good.split('.').collect();
    let mut payload: Value = serde_json::from_slice(&URL_SAFE_NO_PAD.decode(parts[1]).unwrap()).unwrap();
    payload["sub"] = json!("admin");
    let forged = format!("{}.{}.{}", parts[0], enc(&payload), parts[2]);
    assert!(err_of(&ext, &forged, &idp.issuer).await.contains("invalid signature"));
    let none = format!("{}.{}.", URL_SAFE_NO_PAD.encode("{\"alg\":\"none\"}"), parts[1]);
    assert!(err_of(&ext, &none, &idp.issuer).await.contains("unsupported"));
    assert!(err_of(&ext, "opaque-token", &idp.issuer).await.contains("not a JWT"));
}

#[tokio::test]
async fn external_mode_metadata_points_at_provider_groups_map_to_access() {
    let idp = Idp::start().await;
    let (_d, core) = setup(json!({
        "oauthMode": "external", "publicUrl": "https://termclaw.example.com/mcp", "oauthIssuer": idp.issuer,
        "oauthAudience": "claude-client", "oauthGroupsClaim": "groups", "oauthAllowedGroup": "termclaw-users",
        "oauthFullGroup": "termclaw-admins", "oauthScopes": "openid profile email",
    }));
    let srv = oauth::server(&core);
    let base = serve(&srv).await;
    let c = http();
    let prm = get_json(&c, &format!("{base}/.well-known/oauth-protected-resource")).await;
    assert_eq!(prm["resource"], "https://termclaw.example.com/mcp");
    assert_eq!(prm["authorization_servers"], json!([idp.issuer]));
    assert_eq!(prm["scopes_supported"], json!(["openid", "profile", "email"]));
    assert_eq!(c.post(format!("{base}/oauth/register")).send().await.unwrap().status().as_u16(), 404);
    assert_eq!(c.get(format!("{base}/.well-known/oauth-authorization-server")).send().await.unwrap().status().as_u16(), 404);
    let wa = c.get(format!("{base}/mcp")).send().await.unwrap().headers()["www-authenticate"].to_str().unwrap().to_string();
    assert!(wa.contains("scope=\"openid profile email\""), "{wa}");

    let port = url::Url::parse(&idp.issuer).unwrap().port().unwrap();
    let admin = srv
        .authenticate(&idp.sign(json!({"sub": "a", "preferred_username": "alice", "aud": "claude-client", "groups": ["termclaw-users", "termclaw-admins"]})), None)
        .await
        .unwrap();
    assert!(!admin.read_only);
    assert_eq!(admin.token_name, format!("alice (127.0.0.1:{port})"));
    assert_eq!(admin.token_id, "ext:a");
    let user = srv.authenticate(&idp.sign(json!({"sub": "b", "aud": "claude-client", "groups": ["termclaw-users"]})), None).await.unwrap();
    assert!(user.read_only);
    assert_eq!(srv.authenticate(&idp.sign(json!({"sub": "c", "aud": "claude-client", "groups": ["others"]})), Some("10.0.0.1")).await, None);
    assert_eq!(srv.authenticate("atmo_builtin-token", None).await, None);
    let t = dispatch(&core, "oauthTestIssuer", vec![json!(idp.issuer)]).await.unwrap();
    assert_eq!(t["keys"], 2);
}

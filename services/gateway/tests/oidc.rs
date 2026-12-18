//! Phase 5: sign-in with an OpenID Connect provider, the per-tenant limit
//! and the web UI. A small provider runs on a loopback port and signs tokens
//! with a P-256 key made for these tests only.

use std::sync::Arc;

use axum::body::Body;
use axum::routing::get;
use cdq_common::internal_auth::InternalKey;
use cdq_common::tenancy::{Tenancy, TenancyMode};
use cdq_gateway::{OidcSettings, Settings};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use jsonwebtoken::{Algorithm, EncodingKey, Header};
use serde_json::{Value, json};
use tower::ServiceExt;

/// A P-256 private key made for these tests and used nowhere else.
const TEST_KEY_D: &str = "cac8433691946112edfce9c04389265307a349d6310369cfc83fbc96e932ef49";
const TEST_KEY_X: &str = "l0c3NmWYi05ymL2sTm30qGyCb_mVxnu-0phgfqaxfPU";
const TEST_KEY_Y: &str = "Vxni0M4kxcdEjT3S7ooDKB1MEcQ31W5oymwBZrN8Ouo";
const KID: &str = "test-key-1";

fn signing_key() -> EncodingKey {
    // PKCS#8 wrapping of a bare P-256 scalar.
    let mut der = vec![
        0x30, 0x41, 0x02, 0x01, 0x00, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02,
        0x01, 0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x04, 0x27, 0x30, 0x25,
        0x02, 0x01, 0x01, 0x04, 0x20,
    ];
    for i in (0..TEST_KEY_D.len()).step_by(2) {
        der.push(u8::from_str_radix(&TEST_KEY_D[i..i + 2], 16).unwrap());
    }
    EncodingKey::from_ec_der(&der)
}

/// Starts the fake provider and returns its issuer URL.
async fn provider() -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let issuer = format!("http://{}/realms/cdq", listener.local_addr().unwrap());
    let doc = json!({
        "issuer": issuer,
        "jwks_uri": format!("{issuer}/protocol/openid-connect/certs"),
        "authorization_endpoint": format!("{issuer}/protocol/openid-connect/auth"),
        "token_endpoint": format!("{issuer}/protocol/openid-connect/token"),
        "end_session_endpoint": format!("{issuer}/protocol/openid-connect/logout"),
    });
    let jwks = json!({ "keys": [{
        "kty": "EC", "crv": "P-256", "kid": KID, "use": "sig", "alg": "ES256",
        "x": TEST_KEY_X, "y": TEST_KEY_Y,
    }]});
    let app = axum::Router::new()
        .route(
            "/realms/cdq/.well-known/openid-configuration",
            get(move || {
                let d = doc.clone();
                async move { axum::Json(d) }
            }),
        )
        .route(
            "/realms/cdq/protocol/openid-connect/certs",
            get(move || {
                let k = jwks.clone();
                async move { axum::Json(k) }
            }),
        );
    tokio::spawn(axum::serve(listener, app).into_future());
    issuer
}

fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

fn claims(issuer: &str) -> Value {
    json!({
        "iss": issuer,
        "aud": ["cdq-api", "account"],
        "sub": "user-123",
        "exp": now() + 300,
        "iat": now(),
        "realm_access": { "roles": ["cdq-read", "offline_access", "cdq-repair"] },
        "resource_access": { "cdq-api": { "roles": ["cdq-run"] } },
        "tenant": "acme",
    })
}

fn token(claims: &Value) -> String {
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some(KID.into());
    jsonwebtoken::encode(&header, claims, &signing_key()).unwrap()
}

fn settings(issuer: &str, mode: TenancyMode, tenant_limit: u32) -> Settings {
    Settings {
        bind: "127.0.0.1:0".into(),
        legacy_api_key: None,
        legacy_scopes: vec![cdq_common::Scope::Read],
        database_url: None,
        db_max_connections: 1,
        query_url: "http://127.0.0.1:1".into(),
        catalog_url: None,
        quality_url: None,
        ask_url: None,
        agents_url: None,
        ask_rate_per_minute: 20,
        ask_rate_burst: 5,
        grpc_timeout_ms: 1_000,
        allowed_origins: vec![],
        rate_per_minute: 600,
        rate_burst: 100,
        trust_proxy_headers: false,
        test_faults: false,
        tenancy: Tenancy {
            mode,
            default_tenant: "default".into(),
        },
        metrics_token: None,
        tenant_rate_per_minute: tenant_limit,
        tenant_rate_burst: tenant_limit,
        oidc: Some(OidcSettings {
            issuer: issuer.into(),
            audience: "cdq-api".into(),
            role_prefix: "cdq-".into(),
            tenant_claim: "tenant".into(),
            ui_client_id: "cdq-ui".into(),
            allow_http: true,
            internal_url: None,
        }),
        ui_enabled: true,
    }
}

async fn app(settings: Settings) -> axum::Router {
    let state: Arc<_> = cdq_gateway::build_state(settings, InternalKey::random())
        .await
        .unwrap();
    cdq_gateway::router(state)
}

async fn get_with(
    app: &axum::Router,
    path: &str,
    bearer: Option<&str>,
) -> (StatusCode, http::HeaderMap, Vec<u8>) {
    let mut b = Request::get(path);
    if let Some(t) = bearer {
        b = b.header("authorization", format!("Bearer {t}"));
    }
    let response = app
        .clone()
        .oneshot(b.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

fn json_of(bytes: &[u8]) -> Value {
    serde_json::from_slice(bytes).unwrap_or(Value::Null)
}

#[tokio::test]
async fn signed_in_people_get_their_roles_and_tenant() {
    let issuer = provider().await;
    let app = app(settings(&issuer, TenancyMode::Multi, 0)).await;

    let (status, _, body) = get_with(&app, "/v1/whoami", Some(&token(&claims(&issuer)))).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let me = json_of(&body);
    assert_eq!(me["tenant"], "acme");
    assert_eq!(me["subject"], "oidc:user-123");
    // cdq-repair is never granted through sign-in; the agents use keys.
    assert_eq!(me["scopes"], json!(["read", "run"]));

    // No token at all.
    let (status, _, _) = get_with(&app, "/v1/whoami", None).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn bad_tokens_are_refused() {
    let issuer = provider().await;
    let app = app(settings(&issuer, TenancyMode::Multi, 0)).await;

    let mut cases: Vec<(&str, Value)> = Vec::new();
    let mut c = claims(&issuer);
    c["exp"] = json!(now() - 600);
    cases.push(("expired", c));
    let mut c = claims(&issuer);
    c["aud"] = json!("account");
    cases.push(("other audience", c));
    let mut c = claims(&issuer);
    c["iss"] = json!("http://evil.example/realms/cdq");
    cases.push(("other issuer", c));
    let mut c = claims(&issuer);
    c["tenant"] = json!("../other");
    cases.push(("bad tenant", c));
    let mut c = claims(&issuer);
    c.as_object_mut().unwrap().remove("tenant");
    cases.push(("no tenant in multi mode", c));
    for (name, c) in cases {
        let (status, _, _) = get_with(&app, "/v1/whoami", Some(&token(&c))).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
    }

    // Signed with a shared secret instead of the provider's key.
    let mut header = Header::new(Algorithm::HS256);
    header.kid = Some(KID.into());
    let forged = jsonwebtoken::encode(
        &header,
        &claims(&issuer),
        &EncodingKey::from_secret(b"guess").unwrap(),
    )
    .unwrap();
    let (status, _, _) = get_with(&app, "/v1/whoami", Some(&forged)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "hs256");

    // A key id the provider does not publish.
    let mut header = Header::new(Algorithm::ES256);
    header.kid = Some("unknown".into());
    let other = jsonwebtoken::encode(&header, &claims(&issuer), &signing_key()).unwrap();
    let (status, _, _) = get_with(&app, "/v1/whoami", Some(&other)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "unknown kid");

    // A changed payload breaks the signature.
    let good = token(&claims(&issuer));
    let parts: Vec<&str> = good.split('.').collect();
    let mut c = claims(&issuer);
    c["tenant"] = json!("other");
    let payload = token(&c);
    let swapped = format!(
        "{}.{}.{}",
        parts[0],
        payload.split('.').nth(1).unwrap(),
        parts[2]
    );
    let (status, _, _) = get_with(&app, "/v1/whoami", Some(&swapped)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED, "tampered");
}

#[tokio::test]
async fn single_tenant_mode_ignores_the_claim() {
    let issuer = provider().await;
    let app = app(settings(&issuer, TenancyMode::Single, 0)).await;
    let (status, _, body) = get_with(&app, "/v1/whoami", Some(&token(&claims(&issuer)))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(json_of(&body)["tenant"], "default");
}

#[tokio::test]
async fn one_tenant_cannot_use_up_the_gateway() {
    let issuer = provider().await;
    let app = app(settings(&issuer, TenancyMode::Multi, 3)).await;
    let acme = token(&claims(&issuer));
    let mut other = claims(&issuer);
    other["tenant"] = json!("globex");
    let globex = token(&other);

    for _ in 0..3 {
        let (status, _, _) = get_with(&app, "/v1/whoami", Some(&acme)).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, headers, _) = get_with(&app, "/v1/whoami", Some(&acme)).await;
    assert_eq!(status, StatusCode::TOO_MANY_REQUESTS);
    assert!(headers.contains_key("retry-after"));
    // Another tenant is not affected.
    let (status, _, _) = get_with(&app, "/v1/whoami", Some(&globex)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn ui_is_served_with_a_strict_policy() {
    let issuer = provider().await;
    let app = app(settings(&issuer, TenancyMode::Multi, 0)).await;

    let (status, headers, body) = get_with(&app, "/ui/", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(String::from_utf8_lossy(&body).contains("/ui/app.js"));
    let csp = headers["content-security-policy"].to_str().unwrap();
    assert!(csp.contains("script-src 'self'"));
    assert!(csp.contains("frame-ancestors 'none'"));
    let origin = issuer.trim_end_matches("/realms/cdq");
    assert!(csp.contains(&format!("connect-src 'self' {origin}")));
    assert_eq!(headers["x-frame-options"], "DENY");

    let (status, headers, _) = get_with(&app, "/ui/app.js", None).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        headers["content-type"]
            .to_str()
            .unwrap()
            .starts_with("text/javascript")
    );

    let (status, _, body) = get_with(&app, "/ui/config.json", None).await;
    assert_eq!(status, StatusCode::OK);
    let config = json_of(&body);
    assert_eq!(config["oidc"]["client_id"], "cdq-ui");
    assert_eq!(
        config["oidc"]["authorization_endpoint"],
        format!("{issuer}/protocol/openid-connect/auth")
    );

    let (status, headers, _) = get_with(&app, "/ui", None).await;
    assert_eq!(status, StatusCode::PERMANENT_REDIRECT);
    assert_eq!(headers["location"], "/ui/");
}

#[tokio::test]
async fn ui_can_be_turned_off() {
    let issuer = provider().await;
    let mut s = settings(&issuer, TenancyMode::Multi, 0);
    s.ui_enabled = false;
    let app = app(s).await;
    let (status, _, _) = get_with(&app, "/ui/", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

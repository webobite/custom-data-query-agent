//! Sign-in through an OpenID Connect provider, such as Keycloak.
//!
//! With `OIDC_ISSUER` set, the gateway accepts an access token from that
//! provider as `Authorization: Bearer <token>`, beside API keys. A token is
//! accepted only when:
//!
//! * it is signed with an asymmetric algorithm (RS*, PS* or ES*), by a key
//!   in the provider's published key set, found by its `kid`;
//! * its `iss` is exactly `OIDC_ISSUER` and its `aud` holds `OIDC_AUDIENCE`;
//! * it has not expired and is already valid (30 seconds of clock skew).
//!
//! Scopes come from the token's roles: Keycloak's realm roles
//! (`realm_access.roles`), the client roles of `OIDC_AUDIENCE`
//! (`resource_access.<audience>.roles`) and the space-separated `scope`
//! claim. Only names that start with `OIDC_ROLE_PREFIX` (default `cdq-`)
//! count, so `cdq-read`, `cdq-run` and `cdq-admin` give `read`, `run` and
//! `admin`. The `repair` scope is never taken from a token: it belongs to the
//! agents' own key.
//!
//! In multi-tenant mode the tenant comes from the claim named by
//! `OIDC_TENANT_CLAIM` (default `tenant`), set by the provider. A token
//! without a valid tenant is refused. In single-team mode every token
//! belongs to the default tenant.

use std::time::{Duration, Instant};

use cdq_common::config::{env_flag, env_opt, env_or};
use cdq_common::tenancy::{TenancyMode, is_valid_tenant_id};
use cdq_common::{AuthContext, Scope};
use jsonwebtoken::jwk::JwkSet;
use jsonwebtoken::{Algorithm, DecodingKey, Validation};
use serde::Deserialize;
use serde_json::Value;
use tokio::sync::{OnceCell, RwLock};

use crate::error::ApiError;

/// How long the key set is trusted before it is fetched again.
const JWKS_TTL: Duration = Duration::from_secs(600);
/// The soonest the key set is fetched again for a key id it did not hold.
const JWKS_MIN_REFETCH: Duration = Duration::from_secs(30);
/// Clock skew allowed on `exp` and `nbf`.
const LEEWAY_SECS: u64 = 30;
/// Algorithms accepted. Symmetric ones (HS*) and `none` never are: the
/// gateway holds no secret shared with the provider.
const ALGORITHMS: [Algorithm; 7] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::ES256,
];

#[derive(Debug, Clone)]
pub struct OidcSettings {
    /// `OIDC_ISSUER`, such as `https://sso.example.com/realms/cdq`.
    pub issuer: String,
    /// `OIDC_AUDIENCE`, default `cdq-api`: the audience tokens must carry.
    pub audience: String,
    /// `OIDC_ROLE_PREFIX`, default `cdq-`.
    pub role_prefix: String,
    /// `OIDC_TENANT_CLAIM`, default `tenant`.
    pub tenant_claim: String,
    /// `OIDC_UI_CLIENT_ID`, default `cdq-ui`: the public client the web UI
    /// signs in with (authorization code with PKCE).
    pub ui_client_id: String,
    /// `OIDC_ALLOW_HTTP`: allow an `http://` issuer. Only for a provider on
    /// the same machine, such as Keycloak in docker compose.
    pub allow_http: bool,
    /// `OIDC_INTERNAL_URL`: where the gateway itself reaches the provider
    /// when that differs from the issuer people's browsers use, such as
    /// `http://keycloak:8080` inside docker compose while browsers use
    /// `http://localhost:8180`. Only the scheme, host and port are swapped;
    /// tokens must still name the public issuer.
    pub internal_url: Option<String>,
}

impl OidcSettings {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(issuer) = env_opt("OIDC_ISSUER") else {
            return Ok(None);
        };
        let issuer = issuer.trim_end_matches('/').to_string();
        let allow_http = env_flag("OIDC_ALLOW_HTTP", false);
        check_url("OIDC_ISSUER", &issuer, allow_http)?;
        let internal_url =
            env_opt("OIDC_INTERNAL_URL").map(|u| origin(u.trim_end_matches('/')).to_string());
        if let Some(u) = &internal_url {
            check_url("OIDC_INTERNAL_URL", u, allow_http)?;
        }
        Ok(Some(Self {
            internal_url,
            issuer,
            audience: env_or("OIDC_AUDIENCE", "cdq-api"),
            role_prefix: env_or("OIDC_ROLE_PREFIX", "cdq-"),
            tenant_claim: env_or("OIDC_TENANT_CLAIM", "tenant"),
            ui_client_id: env_or("OIDC_UI_CLIENT_ID", "cdq-ui"),
            allow_http,
        }))
    }
}

fn check_url(name: &str, url: &str, allow_http: bool) -> anyhow::Result<()> {
    let parsed: http::Uri = url
        .parse()
        .map_err(|_| anyhow::anyhow!("{name} is not a URL"))?;
    match parsed.scheme_str() {
        Some("https") => Ok(()),
        Some("http") if allow_http => Ok(()),
        _ => anyhow::bail!(
            "{name} must be an https URL (set OIDC_ALLOW_HTTP=true for a local provider)"
        ),
    }
}

/// `scheme://host[:port]` of a URL.
fn origin(url: &str) -> &str {
    let after_scheme = url.find("://").map_or(0, |i| i + 3);
    match url[after_scheme..].find('/') {
        Some(i) => &url[..after_scheme + i],
        None => url,
    }
}

/// Swaps the origin `from` for `to` at the start of `url`.
fn swap_origin(url: &str, from: &str, to: &str) -> String {
    match url.strip_prefix(from) {
        Some(rest) if rest.is_empty() || rest.starts_with('/') => format!("{to}{rest}"),
        _ => url.to_string(),
    }
}

/// The parts of the provider's discovery document the gateway and UI use.
#[derive(Debug, Clone, Deserialize)]
pub struct Discovery {
    pub issuer: String,
    pub jwks_uri: String,
    pub authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

pub struct Oidc {
    pub settings: OidcSettings,
    http: reqwest::Client,
    discovery: OnceCell<Discovery>,
    keys: RwLock<Option<(JwkSet, Instant)>>,
}

impl Oidc {
    pub fn new(settings: OidcSettings) -> anyhow::Result<Self> {
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(5))
            .connect_timeout(Duration::from_secs(3))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            settings,
            http,
            discovery: OnceCell::new(),
            keys: RwLock::new(None),
        })
    }

    /// The provider's discovery document, fetched once.
    pub async fn discovery(&self) -> Result<&Discovery, ApiError> {
        self.discovery
            .get_or_try_init(|| async {
                let url = format!("{}/.well-known/openid-configuration", self.settings.issuer);
                let doc: Discovery = self.get_json(&self.internal(&url)).await?;
                // The document must describe the issuer it was fetched from.
                if doc.issuer.trim_end_matches('/') != self.settings.issuer {
                    tracing::error!("the OIDC discovery document names another issuer");
                    return Err(unavailable());
                }
                for (name, url) in [
                    ("jwks_uri", &doc.jwks_uri),
                    ("authorization_endpoint", &doc.authorization_endpoint),
                    ("token_endpoint", &doc.token_endpoint),
                ] {
                    if check_url(name, url, self.settings.allow_http).is_err() {
                        tracing::error!(
                            field = name,
                            "the OIDC discovery document has an unsafe URL"
                        );
                        return Err(unavailable());
                    }
                }
                Ok(doc)
            })
            .await
    }

    /// A provider URL as the gateway reaches it.
    fn internal(&self, url: &str) -> String {
        match &self.settings.internal_url {
            Some(internal) => swap_origin(url, origin(&self.settings.issuer), internal),
            None => url.to_string(),
        }
    }

    /// A provider URL as people's browsers reach it.
    fn public(&self, url: &str) -> String {
        match &self.settings.internal_url {
            Some(internal) => swap_origin(url, internal, origin(&self.settings.issuer)),
            None => url.to_string(),
        }
    }

    /// What the web UI needs to sign people in: the public client id and
    /// the provider's browser-facing endpoints.
    pub async fn ui_config(&self) -> Result<serde_json::Value, ApiError> {
        let d = self.discovery().await?;
        Ok(serde_json::json!({
            "issuer": self.settings.issuer,
            "client_id": self.settings.ui_client_id,
            "authorization_endpoint": self.public(&d.authorization_endpoint),
            "token_endpoint": self.public(&d.token_endpoint),
            "end_session_endpoint": d.end_session_endpoint.as_deref().map(|u| self.public(u)),
            "scope": "openid",
        }))
    }

    async fn get_json<T: serde::de::DeserializeOwned>(&self, url: &str) -> Result<T, ApiError> {
        let response = self.http.get(url).send().await.map_err(|e| {
            tracing::warn!(error = %e, "could not reach the OIDC provider");
            unavailable()
        })?;
        if !response.status().is_success() {
            tracing::warn!(status = %response.status(), "the OIDC provider refused a request");
            return Err(unavailable());
        }
        // Discovery documents and key sets are small; refuse anything big.
        let bytes = response.bytes().await.map_err(|e| {
            tracing::warn!(error = %e, "could not read the OIDC provider's answer");
            unavailable()
        })?;
        if bytes.len() > 256 * 1024 {
            tracing::warn!("the OIDC provider's answer is too large");
            return Err(unavailable());
        }
        serde_json::from_slice::<T>(&bytes).map_err(|e| {
            tracing::warn!(error = %e, "the OIDC provider sent something unexpected");
            unavailable()
        })
    }

    /// The key with this id, fetching the key set again when it is old or
    /// does not hold the id (the provider may have rotated its keys).
    async fn key(&self, kid: &str) -> Result<DecodingKey, ApiError> {
        let mut stale = true;
        if let Some((set, at)) = self.keys.read().await.as_ref() {
            if at.elapsed() < JWKS_TTL
                && let Some(jwk) = set.find(kid)
            {
                return DecodingKey::from_jwk(jwk).map_err(|_| ApiError::Unauthorized);
            }
            stale = at.elapsed() >= JWKS_MIN_REFETCH;
        }
        if !stale {
            return Err(ApiError::Unauthorized);
        }
        let jwks_uri = self.discovery().await?.jwks_uri.clone();
        let set: JwkSet = self.get_json(&self.internal(&jwks_uri)).await?;
        let found = set.find(kid).map(DecodingKey::from_jwk);
        *self.keys.write().await = Some((set, Instant::now()));
        match found {
            Some(Ok(key)) => Ok(key),
            _ => Err(ApiError::Unauthorized),
        }
    }

    /// Checks a token and returns who it is for. Every failure is a plain
    /// 401; the reason is logged at debug level only.
    pub async fn verify(
        &self,
        token: &str,
        tenancy: TenancyMode,
        default_tenant: &str,
    ) -> Result<AuthContext, ApiError> {
        let header = jsonwebtoken::decode_header(token).map_err(|_| ApiError::Unauthorized)?;
        if !ALGORITHMS.contains(&header.alg) {
            tracing::debug!(alg = ?header.alg, "token algorithm refused");
            return Err(ApiError::Unauthorized);
        }
        let kid = header.kid.ok_or(ApiError::Unauthorized)?;
        let key = self.key(&kid).await?;

        let mut validation = Validation::new(header.alg);
        validation.set_issuer(&[&self.settings.issuer]);
        validation.set_audience(&[&self.settings.audience]);
        validation.set_required_spec_claims(&["exp", "iss", "aud", "sub"]);
        validation.validate_nbf = true;
        validation.leeway = LEEWAY_SECS;
        let claims = jsonwebtoken::decode::<Value>(token, &key, &validation)
            .map_err(|e| {
                tracing::debug!(error = %e, "token refused");
                ApiError::Unauthorized
            })?
            .claims;
        self.context(&claims, tenancy, default_tenant)
    }

    fn context(
        &self,
        claims: &Value,
        tenancy: TenancyMode,
        default_tenant: &str,
    ) -> Result<AuthContext, ApiError> {
        let sub = claims
            .get("sub")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty() && s.len() <= 200 && !s.chars().any(char::is_control))
            .ok_or(ApiError::Unauthorized)?;
        let tenant_id = match tenancy {
            TenancyMode::Single => default_tenant.to_string(),
            TenancyMode::Multi => claims
                .get(&self.settings.tenant_claim)
                .and_then(Value::as_str)
                .filter(|t| is_valid_tenant_id(t))
                .ok_or(ApiError::Unauthorized)?
                .to_string(),
        };
        Ok(AuthContext {
            tenant_id,
            subject: format!("oidc:{sub}"),
            scopes: self.scopes(claims),
        })
    }

    fn scopes(&self, claims: &Value) -> Vec<Scope> {
        fn roles(v: Option<&Value>) -> Vec<&str> {
            v.and_then(|r| r.get("roles"))
                .and_then(Value::as_array)
                .map(|a| a.iter().filter_map(Value::as_str).collect())
                .unwrap_or_default()
        }
        let mut names: Vec<&str> = Vec::new();
        names.extend(roles(claims.get("realm_access")));
        names.extend(roles(
            claims
                .get("resource_access")
                .and_then(|r| r.get(&self.settings.audience)),
        ));
        if let Some(scope) = claims.get("scope").and_then(Value::as_str) {
            names.extend(scope.split_whitespace());
        }
        let mut scopes = Vec::new();
        for name in names {
            let Some(rest) = name.strip_prefix(&self.settings.role_prefix) else {
                continue;
            };
            if let Ok(scope) = rest.parse::<Scope>()
                && scope != Scope::Repair
                && !scopes.contains(&scope)
            {
                scopes.push(scope);
            }
        }
        scopes
    }
}

fn unavailable() -> ApiError {
    ApiError::Unavailable("Sign-in is not available right now")
}

/// True when a presented credential is shaped like a JWT rather than an API
/// key: three base64url parts, the first of them a JSON object.
pub fn looks_like_jwt(token: &str) -> bool {
    let mut parts = token.split('.');
    let ok_part = |p: Option<&str>| {
        p.is_some_and(|p| {
            !p.is_empty()
                && p.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        })
    };
    token.starts_with("eyJ")
        && ok_part(parts.next())
        && ok_part(parts.next())
        && ok_part(parts.next())
        && parts.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn oidc() -> Oidc {
        Oidc::new(OidcSettings {
            issuer: "https://sso.example.com/realms/cdq".into(),
            audience: "cdq-api".into(),
            role_prefix: "cdq-".into(),
            tenant_claim: "tenant".into(),
            ui_client_id: "cdq-ui".into(),
            allow_http: false,
            internal_url: None,
        })
        .unwrap()
    }

    #[test]
    fn origins_swap_only_at_the_start() {
        assert_eq!(
            origin("http://localhost:8180/realms/cdq"),
            "http://localhost:8180"
        );
        assert_eq!(origin("https://sso.example.com"), "https://sso.example.com");
        assert_eq!(
            swap_origin(
                "http://localhost:8180/realms/cdq/certs",
                "http://localhost:8180",
                "http://keycloak:8080"
            ),
            "http://keycloak:8080/realms/cdq/certs"
        );
        // A longer host that only begins with the same text is not swapped.
        assert_eq!(
            swap_origin(
                "http://localhost:81800/x",
                "http://localhost:8180",
                "http://keycloak:8080"
            ),
            "http://localhost:81800/x"
        );
    }

    #[test]
    fn jwt_shape() {
        assert!(looks_like_jwt("eyJhbGc.eyJzdWIi.c2ln"));
        assert!(!looks_like_jwt("cdq_0123456789ab_00"));
        assert!(!looks_like_jwt("eyJ.a.b.c"));
        assert!(!looks_like_jwt("eyJa..c"));
        assert!(!looks_like_jwt("eyJa.b c.d"));
    }

    #[test]
    fn roles_map_to_scopes() {
        let o = oidc();
        let claims = json!({
            "sub": "u1",
            "realm_access": {"roles": ["cdq-read", "offline_access", "cdq-repair"]},
            "resource_access": {"cdq-api": {"roles": ["cdq-admin"]}, "other": {"roles": ["cdq-run"]}},
            "scope": "openid cdq-read profile",
        });
        let ctx = o.context(&claims, TenancyMode::Single, "default").unwrap();
        assert_eq!(ctx.scopes, vec![Scope::Read, Scope::Admin]);
        assert_eq!(ctx.tenant_id, "default");
        assert_eq!(ctx.subject, "oidc:u1");
    }

    #[test]
    fn tenant_comes_from_the_token_in_multi_mode() {
        let o = oidc();
        let with = json!({"sub": "u1", "tenant": "acme"});
        assert_eq!(
            o.context(&with, TenancyMode::Multi, "default")
                .unwrap()
                .tenant_id,
            "acme"
        );
        for bad in [
            json!({"sub": "u1"}),
            json!({"sub": "u1", "tenant": "Acme.Corp"}),
            json!({"sub": "", "tenant": "acme"}),
        ] {
            assert!(o.context(&bad, TenancyMode::Multi, "default").is_err());
        }
    }

    #[test]
    fn issuer_must_be_https_unless_allowed() {
        assert!(check_url("x", "https://a/b", false).is_ok());
        assert!(check_url("x", "http://a/b", false).is_err());
        assert!(check_url("x", "http://a/b", true).is_ok());
        assert!(check_url("x", "ftp://a/b", true).is_err());
    }
}

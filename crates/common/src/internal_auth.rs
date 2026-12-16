//! Short-lived signed tokens for calls between services.
//!
//! Only the gateway is reachable from outside. After it checks a user's API
//! key, it signs a token that names the tenant, the caller and the scopes, and
//! sends it with every gRPC call. Each service checks the signature, expiry and
//! audience before it does any work, so a service that is reached directly,
//! without the gateway, refuses the call.
//!
//! Tokens are HMAC-SHA256 JWTs with a shared secret from
//! `INTERNAL_TOKEN_SECRET`. They live for 60 seconds.

use std::fmt;
use std::str::FromStr;

use jsonwebtoken::{Algorithm, DecodingKey, EncodingKey, Header, Validation, decode, encode};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use tonic::{Request, Status};

const ISSUER: &str = "cdq-gateway";
const TOKEN_TTL_SECS: i64 = 60;
const MIN_SECRET_BYTES: usize = 32;

/// What a caller may do. Keys hold one or more scopes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Scope {
    /// Query data, read schemas and run records.
    Read,
    /// Start pipeline runs.
    Run,
    /// Register sources and pipelines, manage keys.
    Admin,
    /// Phase 4: the repair agents' own scope. Read run and check records,
    /// start trial runs on copies and nothing else: no live runs, no
    /// approvals, no key or pipeline changes.
    Repair,
}

impl Scope {
    pub const ALL: [Scope; 4] = [Scope::Read, Scope::Run, Scope::Admin, Scope::Repair];

    pub fn as_str(self) -> &'static str {
        match self {
            Scope::Read => "read",
            Scope::Run => "run",
            Scope::Admin => "admin",
            Scope::Repair => "repair",
        }
    }
}

impl fmt::Display for Scope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Scope {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(Scope::Read),
            "run" => Ok(Scope::Run),
            "admin" => Ok(Scope::Admin),
            "repair" => Ok(Scope::Repair),
            other => Err(format!(
                "unknown scope {other:?}; use read, run, admin or repair"
            )),
        }
    }
}

/// Parses a comma-separated scope list such as `read,run`.
pub fn parse_scopes(raw: &str) -> Result<Vec<Scope>, String> {
    let mut scopes = raw
        .split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(Scope::from_str)
        .collect::<Result<Vec<_>, _>>()?;
    scopes.sort();
    scopes.dedup();
    if scopes.is_empty() {
        return Err("at least one scope is needed".into());
    }
    Ok(scopes)
}

/// Who is calling, for which tenant, with which scopes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthContext {
    pub tenant_id: String,
    /// The user or key that made the request, for run records and audit logs.
    pub subject: String,
    pub scopes: Vec<Scope>,
}

impl AuthContext {
    pub fn has(&self, scope: Scope) -> bool {
        self.scopes.contains(&scope)
    }

    /// Fails with `PERMISSION_DENIED` when the scope is missing.
    #[allow(clippy::result_large_err)]
    pub fn require(&self, scope: Scope) -> Result<(), Status> {
        if self.has(scope) {
            Ok(())
        } else {
            Err(Status::permission_denied("missing scope"))
        }
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct Claims {
    iss: String,
    aud: String,
    sub: String,
    tenant: String,
    scopes: Vec<Scope>,
    iat: i64,
    exp: i64,
}

/// A shared secret for signing and checking internal tokens.
#[derive(Clone)]
pub struct InternalKey {
    encoding: EncodingKey,
    decoding: DecodingKey,
}

impl fmt::Debug for InternalKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("InternalKey(..)")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum KeyError {
    #[error("INTERNAL_TOKEN_SECRET must be at least {MIN_SECRET_BYTES} bytes")]
    TooShort,
    #[error(
        "INTERNAL_TOKEN_SECRET is not set; every service needs the same secret (generate one with `openssl rand -hex 32`)"
    )]
    Missing,
}

impl InternalKey {
    pub fn new(secret: impl Into<Vec<u8>>) -> Result<Self, KeyError> {
        let secret = secret.into();
        if secret.len() < MIN_SECRET_BYTES {
            return Err(KeyError::TooShort);
        }
        Self::from_bytes(&secret).ok_or(KeyError::TooShort)
    }

    fn from_bytes(secret: &[u8]) -> Option<Self> {
        Some(Self {
            encoding: EncodingKey::from_secret(secret).ok()?,
            decoding: DecodingKey::from_secret(secret).ok()?,
        })
    }

    /// Reads `INTERNAL_TOKEN_SECRET`.
    pub fn from_env() -> Result<Self, KeyError> {
        match crate::config::env_opt("INTERNAL_TOKEN_SECRET") {
            Some(s) => Self::new(s.into_bytes()),
            None => Err(KeyError::Missing),
        }
    }

    /// A random key, for the all-in-one binary where every service shares one
    /// process and nothing outside it needs the secret.
    pub fn random() -> Self {
        let mut secret = vec![0u8; 32];
        rand::rng().fill_bytes(&mut secret);
        Self::from_bytes(&secret).expect("a 32-byte HMAC key is always valid")
    }

    /// Signs a token for one service (`audience`, such as `query`).
    pub fn mint(&self, ctx: &AuthContext, audience: &str) -> String {
        let now = chrono::Utc::now().timestamp();
        let claims = Claims {
            iss: ISSUER.into(),
            aud: audience.into(),
            sub: ctx.subject.clone(),
            tenant: ctx.tenant_id.clone(),
            scopes: ctx.scopes.clone(),
            iat: now,
            exp: now + TOKEN_TTL_SECS,
        };
        // Encoding with an HMAC key cannot fail for these claims.
        encode(&Header::new(Algorithm::HS256), &claims, &self.encoding)
            .expect("HS256 signing never fails")
    }

    /// Checks a token's signature, issuer, audience and expiry.
    pub fn verify(&self, token: &str, audience: &str) -> Result<AuthContext, Status> {
        let mut validation = Validation::new(Algorithm::HS256);
        validation.set_audience(&[audience]);
        validation.set_issuer(&[ISSUER]);
        validation.set_required_spec_claims(&["exp", "aud", "iss", "sub"]);
        validation.leeway = 5;
        let data = decode::<Claims>(token, &self.decoding, &validation)
            .map_err(|_| Status::unauthenticated("invalid internal token"))?;
        let c = data.claims;
        if !crate::tenancy::is_valid_tenant_id(&c.tenant) {
            return Err(Status::unauthenticated("invalid internal token"));
        }
        Ok(AuthContext {
            tenant_id: c.tenant,
            subject: c.sub,
            scopes: c.scopes,
        })
    }

    /// Adds a signed token to an outgoing gRPC request.
    #[allow(clippy::result_large_err)]
    pub fn attach<T>(
        &self,
        mut request: Request<T>,
        ctx: &AuthContext,
        audience: &str,
    ) -> Result<Request<T>, Status> {
        let value = format!("Bearer {}", self.mint(ctx, audience))
            .parse()
            .map_err(|_| Status::internal("could not attach token"))?;
        request.metadata_mut().insert("authorization", value);
        Ok(request)
    }

    /// A tonic interceptor that checks the token on every incoming call and
    /// stores the caller's [`AuthContext`] in the request extensions.
    pub fn interceptor(
        &self,
        audience: &'static str,
    ) -> impl FnMut(Request<()>) -> Result<Request<()>, Status> + Clone + use<> {
        let key = self.clone();
        move |mut request: Request<()>| {
            let token = request
                .metadata()
                .get("authorization")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
                .ok_or_else(|| Status::unauthenticated("missing internal token"))?;
            let ctx = key.verify(token, audience)?;
            request.extensions_mut().insert(ctx);
            Ok(request)
        }
    }
}

/// Reads the caller set by [`InternalKey::interceptor`].
#[allow(clippy::result_large_err)]
pub fn caller<T>(request: &Request<T>) -> Result<AuthContext, Status> {
    request
        .extensions()
        .get::<AuthContext>()
        .cloned()
        .ok_or_else(|| Status::unauthenticated("missing internal token"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> AuthContext {
        AuthContext {
            tenant_id: "default".into(),
            subject: "user:1".into(),
            scopes: vec![Scope::Read],
        }
    }

    #[test]
    fn round_trip() {
        let key = InternalKey::random();
        let token = key.mint(&ctx(), "query");
        assert_eq!(key.verify(&token, "query").unwrap(), ctx());
    }

    #[test]
    fn wrong_audience_is_refused() {
        let key = InternalKey::random();
        let token = key.mint(&ctx(), "query");
        assert!(key.verify(&token, "catalog").is_err());
    }

    #[test]
    fn other_secret_is_refused() {
        let token = InternalKey::random().mint(&ctx(), "query");
        assert!(InternalKey::random().verify(&token, "query").is_err());
    }

    #[test]
    fn short_secret_is_refused() {
        assert!(InternalKey::new(b"short".to_vec()).is_err());
    }

    #[test]
    fn interceptor_requires_token() {
        let key = InternalKey::random();
        let mut check = key.interceptor("query");
        assert!(check(Request::new(())).is_err());
        let ok = key.attach(Request::new(()), &ctx(), "query").unwrap();
        let checked = check(ok).unwrap();
        assert_eq!(caller(&checked).unwrap(), ctx());
    }

    #[test]
    fn scopes_parse_and_dedupe() {
        assert_eq!(
            parse_scopes("run, read,read").unwrap(),
            vec![Scope::Read, Scope::Run]
        );
        assert!(parse_scopes("").is_err());
        assert!(parse_scopes("root").is_err());
    }
}

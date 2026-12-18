//! API keys.
//!
//! Two kinds of key are accepted:
//!
//! * The legacy shared key from `API_KEY`, which the Python server and the
//!   current CLI use. It acts for the default tenant with `LEGACY_KEY_SCOPES`.
//!   It is compared in constant time.
//! * Per-user keys, when `DATABASE_URL` is set. They look like
//!   `cdq_<key id>_<secret>`. Only an Argon2 hash is stored. Each key belongs
//!   to one tenant and one user and carries its own scopes. A successful check
//!   is cached for 60 seconds so Argon2 does not run on every request.
//!
//! With neither configured the server is open, as the Python server was, but
//! callers get the `read` scope only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use argon2::Argon2;
use argon2::password_hash::phc::PasswordHash;
use argon2::password_hash::{PasswordHasher, PasswordVerifier};
use cdq_common::{AuthContext, Scope};
use http::HeaderMap;
use rand::RngCore;
use sha2::{Digest, Sha256};
use sqlx::PgPool;
use subtle::ConstantTimeEq;

use crate::error::ApiError;
use crate::limits::Limiter;
use crate::oidc::{Oidc, looks_like_jwt};
use crate::settings::Settings;
use cdq_common::TenancyMode;

const KEY_PREFIX: &str = "cdq_";
const KEY_ID_HEX: usize = 12;
const SECRET_BYTES: usize = 24;
const CACHE_TTL: Duration = Duration::from_secs(60);
const CACHE_MAX: usize = 10_000;

pub struct Authenticator {
    legacy: Option<(Vec<u8>, Vec<Scope>)>,
    pool: Option<PgPool>,
    default_tenant: String,
    tenancy: TenancyMode,
    cache: Mutex<HashMap<[u8; 32], (AuthContext, Instant)>>,
    /// Sign-in tokens from an OpenID Connect provider (Phase 5).
    pub(crate) oidc: Option<Arc<Oidc>>,
    /// A limit on all of one tenant's requests together (Phase 5).
    tenant_limiter: Option<Limiter>,
}

impl Authenticator {
    pub fn new(settings: &Settings, pool: Option<PgPool>) -> anyhow::Result<Self> {
        let oidc = settings
            .oidc
            .clone()
            .map(Oidc::new)
            .transpose()?
            .map(Arc::new);
        let tenant_limiter = (settings.tenant_rate_per_minute > 0).then(|| {
            Limiter::new(
                settings.tenant_rate_per_minute,
                settings.tenant_rate_burst,
                false,
            )
        });
        Ok(Self {
            legacy: settings
                .legacy_api_key
                .as_ref()
                .map(|k| (k.as_bytes().to_vec(), settings.legacy_scopes.clone())),
            pool,
            default_tenant: settings.tenancy.default_tenant.clone(),
            tenancy: settings.tenancy.mode,
            cache: Mutex::new(HashMap::new()),
            oidc,
            tenant_limiter,
        })
    }

    /// Forgets idle tenant buckets. Called on a timer.
    pub fn sweep(&self) {
        if let Some(l) = &self.tenant_limiter {
            l.sweep();
        }
    }

    /// True when every request to a protected route must carry a key.
    pub fn keys_required(&self) -> bool {
        self.legacy.is_some() || self.pool.is_some() || self.oidc.is_some()
    }

    /// Finds the caller for a request, from `X-API-Key` or a bearer token,
    /// then counts the request against the caller's tenant.
    pub async fn authenticate(&self, headers: &HeaderMap) -> Result<AuthContext, ApiError> {
        let ctx = self.identify(headers).await?;
        if let Some(limiter) = &self.tenant_limiter {
            limiter.check(&format!("tenant:{}", ctx.tenant_id))?;
        }
        Ok(ctx)
    }

    async fn identify(&self, headers: &HeaderMap) -> Result<AuthContext, ApiError> {
        let presented = presented_key(headers);
        if !self.keys_required() {
            return Ok(AuthContext {
                tenant_id: self.default_tenant.clone(),
                subject: "anonymous".into(),
                scopes: vec![Scope::Read],
            });
        }
        let key = presented.ok_or(ApiError::Unauthorized)?;

        if let Some(oidc) = &self.oidc
            && looks_like_jwt(key)
        {
            return oidc.verify(key, self.tenancy, &self.default_tenant).await;
        }

        if let Some((expected, scopes)) = &self.legacy
            && bool::from(key.as_bytes().ct_eq(expected))
        {
            return Ok(AuthContext {
                tenant_id: self.default_tenant.clone(),
                subject: "legacy-key".into(),
                scopes: scopes.clone(),
            });
        }

        if let Some(pool) = &self.pool
            && let Some((key_id, _)) = split_key(key)
        {
            return self.check_user_key(pool, key, key_id).await;
        }
        Err(ApiError::Unauthorized)
    }

    async fn check_user_key(
        &self,
        pool: &PgPool,
        key: &str,
        key_id: &str,
    ) -> Result<AuthContext, ApiError> {
        let fingerprint: [u8; 32] = Sha256::digest(key.as_bytes()).into();
        if let Some(ctx) = self.cached(&fingerprint) {
            return Ok(ctx);
        }

        let row: Option<(String, uuid::Uuid, String, Vec<String>)> = sqlx::query_as(
            "SELECT tenant_id, user_id, hash, scopes FROM api_keys \
             WHERE key_id = $1 AND revoked_at IS NULL",
        )
        .bind(key_id)
        .fetch_optional(pool)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "key lookup failed");
            ApiError::Unavailable("Key check is not available")
        })?;
        let Some((tenant_id, user_id, hash, scopes)) = row else {
            return Err(ApiError::Unauthorized);
        };

        let owned_key = key.to_string();
        let valid = tokio::task::spawn_blocking(move || verify_hash(&owned_key, &hash))
            .await
            .unwrap_or(false);
        if !valid {
            return Err(ApiError::Unauthorized);
        }

        let scopes = scopes
            .iter()
            .filter_map(|s| s.parse::<Scope>().ok())
            .collect::<Vec<_>>();
        let ctx = AuthContext {
            tenant_id,
            subject: format!("user:{user_id}"),
            scopes,
        };

        // Best effort; a failure here must not fail the request.
        let pool = pool.clone();
        let id = key_id.to_string();
        tokio::spawn(async move {
            let _ = sqlx::query("UPDATE api_keys SET last_used_at = now() WHERE key_id = $1")
                .bind(id)
                .execute(&pool)
                .await;
        });

        self.store(fingerprint, ctx.clone());
        Ok(ctx)
    }

    fn cached(&self, fingerprint: &[u8; 32]) -> Option<AuthContext> {
        let cache = self.cache.lock().ok()?;
        cache
            .get(fingerprint)
            .filter(|(_, at)| at.elapsed() < CACHE_TTL)
            .map(|(ctx, _)| ctx.clone())
    }

    fn store(&self, fingerprint: [u8; 32], ctx: AuthContext) {
        if let Ok(mut cache) = self.cache.lock() {
            if cache.len() >= CACHE_MAX {
                cache.retain(|_, (_, at)| at.elapsed() < CACHE_TTL);
                if cache.len() >= CACHE_MAX {
                    cache.clear();
                }
            }
            cache.insert(fingerprint, (ctx, Instant::now()));
        }
    }
}

/// The key a request carries, from `X-API-Key` or `Authorization: Bearer`.
fn presented_key(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-api-key")
        .and_then(|v| v.to_str().ok())
        .or_else(|| {
            headers
                .get(http::header::AUTHORIZATION)
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("Bearer "))
        })
        .filter(|k| !k.is_empty())
}

/// Splits `cdq_<id>_<secret>` into its id and secret.
pub fn split_key(key: &str) -> Option<(&str, &str)> {
    let rest = key.strip_prefix(KEY_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    let ok = id.len() == KEY_ID_HEX
        && id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
        && secret.len() >= 32
        && secret.bytes().all(|b| b.is_ascii_hexdigit());
    ok.then_some((id, secret))
}

/// A new key, returned once, and its id and hash for storage.
pub struct NewKey {
    pub key_id: String,
    pub key: String,
    pub hash: String,
}

pub fn generate_key() -> anyhow::Result<NewKey> {
    let mut id = [0u8; KEY_ID_HEX / 2];
    let mut secret = [0u8; SECRET_BYTES];
    rand::rng().fill_bytes(&mut id);
    rand::rng().fill_bytes(&mut secret);
    let key_id = hex::encode(id);
    let key = format!("{KEY_PREFIX}{key_id}_{}", hex::encode(secret));
    let hash = hash_key(&key)?;
    Ok(NewKey { key_id, key, hash })
}

fn hash_key(key: &str) -> anyhow::Result<String> {
    let hash: PasswordHash = Argon2::default()
        .hash_password(key.as_bytes())
        .map_err(|e| anyhow::anyhow!("hash: {e}"))?;
    Ok(hash.to_string())
}

fn verify_hash(key: &str, hash: &str) -> bool {
    PasswordHash::new(hash)
        .map(|parsed| {
            Argon2::default()
                .verify_password(key.as_bytes(), &parsed)
                .is_ok()
        })
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_keys_split_and_verify() {
        let k = generate_key().unwrap();
        let (id, _) = split_key(&k.key).unwrap();
        assert_eq!(id, k.key_id);
        assert!(verify_hash(&k.key, &k.hash));
        assert!(!verify_hash(&format!("{}0", k.key), &k.hash));
    }

    #[test]
    fn malformed_keys_do_not_split() {
        assert!(split_key("test-key").is_none());
        assert!(split_key("cdq_short_abc").is_none());
        assert!(split_key("cdq_ABCDEF012345_00000000000000000000000000000000").is_none());
    }

    #[test]
    fn header_sources() {
        let mut h = HeaderMap::new();
        assert!(presented_key(&h).is_none());
        h.insert("authorization", "Bearer abc".parse().unwrap());
        assert_eq!(presented_key(&h), Some("abc"));
        h.insert("x-api-key", "xyz".parse().unwrap());
        assert_eq!(presented_key(&h), Some("xyz"));
    }
}

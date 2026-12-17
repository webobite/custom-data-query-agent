//! Gateway settings, all read from the environment.

use cdq_common::Scope;
use cdq_common::config::{env_flag, env_list, env_opt, env_or, env_parse};
use cdq_common::internal_auth::parse_scopes;
use cdq_common::tenancy::Tenancy;

#[derive(Debug, Clone)]
pub struct Settings {
    /// `BIND_ADDR` (default `0.0.0.0`) and `PORT` (default 8000; hosts like
    /// Render set it).
    pub bind: String,
    /// `API_KEY`: the single shared key the Python server used. Still
    /// accepted so the current CLI keeps working. Compared in constant time.
    pub legacy_api_key: Option<String>,
    /// `LEGACY_KEY_SCOPES`, default `read`.
    pub legacy_scopes: Vec<Scope>,
    /// `DATABASE_URL`. With it, per-user keys are checked, and a key is
    /// always required.
    pub database_url: Option<String>,
    /// `DB_MAX_CONNECTIONS`, default 5.
    pub db_max_connections: u32,
    /// `QUERY_GRPC_URL`, default `http://127.0.0.1:50051`.
    pub query_url: String,
    /// `CATALOG_GRPC_URL`. Without it, the pipeline routes answer 503.
    pub catalog_url: Option<String>,
    /// `QUALITY_GRPC_URL`. Without it, the rejects route answers 503.
    pub quality_url: Option<String>,
    /// `ASK_GRPC_URL`. Without it, `/v1/ask` answers 503 and `/v1/query`
    /// still works.
    pub ask_url: Option<String>,
    /// `AGENTS_GRPC_URL` (Phase 4). Without it, the incident routes answer
    /// 503; trials and config versions still work.
    pub agents_url: Option<String>,
    /// `ASK_RATE_LIMIT_PER_MINUTE` (default 20) and `ASK_RATE_LIMIT_BURST`
    /// (default 5): questions per key, on top of the general limit, because
    /// each one may call a model.
    pub ask_rate_per_minute: u32,
    pub ask_rate_burst: u32,
    /// `GRPC_TIMEOUT_MS`, the deadline for each internal call, default 15000.
    pub grpc_timeout_ms: u64,
    /// `ALLOWED_ORIGINS`: comma-separated origins for CORS. `*` is ignored.
    pub allowed_origins: Vec<String>,
    /// `RATE_LIMIT_PER_MINUTE` (default 300) and `RATE_LIMIT_BURST` (default
    /// 100), per key, or per client address for requests without a key.
    pub rate_per_minute: u32,
    pub rate_burst: u32,
    /// `TRUST_PROXY_HEADERS`: use the first `X-Forwarded-For` address for
    /// rate limits. Turn on only behind a proxy that sets it (Render does).
    pub trust_proxy_headers: bool,
    /// `CDQ_ENABLE_TEST_FAULTS`: lets the parity tests make a request fail
    /// on purpose. Never turn on in production.
    pub test_faults: bool,
    pub tenancy: Tenancy,
    /// `METRICS_TOKEN`: turns on `GET /metrics` on the public port, for a
    /// scraper that sends it as a bearer token. Without it the route answers
    /// 404; use `METRICS_ADDR` for a private metrics port instead.
    pub metrics_token: Option<String>,
    /// `TENANT_RATE_LIMIT_PER_MINUTE` (default 6000) and
    /// `TENANT_RATE_LIMIT_BURST` (default 1000): all of a tenant's keys and
    /// sign-ins together, on top of the per-key limit, so one tenant cannot
    /// use up a shared gateway. `0` turns it off.
    pub tenant_rate_per_minute: u32,
    pub tenant_rate_burst: u32,
    /// OpenID Connect sign-in (Phase 5). `None` unless `OIDC_ISSUER` is set.
    pub oidc: Option<crate::oidc::OidcSettings>,
    /// `UI_ENABLED` (default true): serve the web UI at `/ui/`.
    pub ui_enabled: bool,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        let port: u16 = env_parse("PORT", 8000)?;
        let legacy_scopes = parse_scopes(&env_or("LEGACY_KEY_SCOPES", "read"))
            .map_err(|e| anyhow::anyhow!("LEGACY_KEY_SCOPES: {e}"))?;
        Ok(Self {
            bind: format!("{}:{port}", env_or("BIND_ADDR", "0.0.0.0")),
            legacy_api_key: env_opt("API_KEY"),
            legacy_scopes,
            database_url: env_opt("DATABASE_URL"),
            db_max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            query_url: env_or("QUERY_GRPC_URL", "http://127.0.0.1:50051"),
            catalog_url: env_opt("CATALOG_GRPC_URL"),
            quality_url: env_opt("QUALITY_GRPC_URL"),
            ask_url: env_opt("ASK_GRPC_URL"),
            agents_url: env_opt("AGENTS_GRPC_URL"),
            ask_rate_per_minute: env_parse("ASK_RATE_LIMIT_PER_MINUTE", 20)?,
            ask_rate_burst: env_parse("ASK_RATE_LIMIT_BURST", 5)?,
            grpc_timeout_ms: env_parse("GRPC_TIMEOUT_MS", 15_000)?,
            allowed_origins: env_list("ALLOWED_ORIGINS")
                .into_iter()
                .filter(|o| o != "*")
                .collect(),
            rate_per_minute: env_parse("RATE_LIMIT_PER_MINUTE", 300)?,
            rate_burst: env_parse("RATE_LIMIT_BURST", 100)?,
            trust_proxy_headers: env_flag("TRUST_PROXY_HEADERS", false),
            test_faults: env_flag("CDQ_ENABLE_TEST_FAULTS", false),
            tenancy: Tenancy::from_env()?,
            metrics_token: env_opt("METRICS_TOKEN"),
            tenant_rate_per_minute: env_parse("TENANT_RATE_LIMIT_PER_MINUTE", 6_000)?,
            tenant_rate_burst: env_parse("TENANT_RATE_LIMIT_BURST", 1_000)?,
            oidc: crate::oidc::OidcSettings::from_env()?,
            ui_enabled: env_flag("UI_ENABLED", true),
        })
    }
}

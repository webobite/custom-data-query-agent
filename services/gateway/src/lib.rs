//! The gateway: the only service reachable from outside.
//!
//! It checks API keys, scopes and rate limits, serves the HTTP API and calls
//! the query, catalog, quality, ask and agents services over gRPC with a short-lived signed token
//! that names the tenant and the caller.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

mod auth;
mod error;
mod limits;
mod model;
mod oidc;
mod pipelines;
mod repairs;
mod routes;
pub mod settings;
mod ui;

use std::future::Future;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::routing::{get, post};
use axum::serve::ListenerExt;
use cdq_common::AuthContext;
use cdq_common::internal_auth::InternalKey;
use cdq_contracts::agents::v1::agents_service_client::AgentsServiceClient;
use cdq_contracts::ask::v1::ask_service_client::AskServiceClient;
use cdq_contracts::catalog::v1::catalog_service_client::CatalogServiceClient;
use cdq_contracts::quality::v1::quality_service_client::QualityServiceClient;
use cdq_contracts::query::v1::query_service_client::QueryServiceClient;
use http::{HeaderName, HeaderValue, Method};
use sqlx::PgPool;
use tonic::transport::Channel;
use tower_http::catch_panic::CatchPanicLayer;
use tower_http::cors::{AllowOrigin, CorsLayer};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

pub use auth::{NewKey, generate_key, split_key};
pub use oidc::OidcSettings;
pub use settings::Settings;

use auth::Authenticator;
use error::ApiError;
use limits::Limiter;

/// The gateway's Postgres schema and migrations.
pub const SCHEMA: &str = "gateway";
pub static MIGRATOR: sqlx::migrate::Migrator = sqlx::migrate!("./migrations");

pub struct AppState {
    pub settings: Settings,
    auth: Authenticator,
    limiter: Limiter,
    /// A second, tighter limit for questions, per key.
    ask_limiter: Limiter,
    key: InternalKey,
    query: QueryServiceClient<Channel>,
    catalog: Option<CatalogServiceClient<Channel>>,
    quality: Option<QualityServiceClient<Channel>>,
    ask: Option<AskServiceClient<Channel>>,
    agents: Option<AgentsServiceClient<Channel>>,
    pool: Option<PgPool>,
}

impl AppState {
    /// Builds an internal gRPC request with a signed token, a deadline and
    /// the request id for tracing.
    fn internal<T>(
        &self,
        message: T,
        ctx: &AuthContext,
        audience: &str,
        request_id: Option<String>,
    ) -> Result<tonic::Request<T>, ApiError> {
        let mut request = tonic::Request::new(message);
        request.set_timeout(Duration::from_millis(self.settings.grpc_timeout_ms));
        if let Some(id) = request_id.and_then(|id| id.parse().ok()) {
            request.metadata_mut().insert("x-request-id", id);
        }
        // Joins the internal call to this request's trace.
        if let Some(parent) =
            cdq_common::telemetry::current_traceparent().and_then(|t| t.parse().ok())
        {
            request.metadata_mut().insert("traceparent", parent);
        }
        self.key
            .attach(request, ctx, audience)
            .map_err(|_| ApiError::Internal)
    }

    /// Records an admin action. Best effort: a failure is logged, not
    /// returned, because the action itself already succeeded.
    async fn audit(
        &self,
        ctx: &AuthContext,
        action: &str,
        target: Option<&str>,
        ip: Option<String>,
    ) {
        self.audit_detail(ctx, action, target, ip, serde_json::json!({}))
            .await;
    }

    /// Records an action with details, such as a question and the SQL that
    /// answered it. Best effort, as [`Self::audit`].
    async fn audit_detail(
        &self,
        ctx: &AuthContext,
        action: &str,
        target: Option<&str>,
        ip: Option<String>,
        detail: serde_json::Value,
    ) {
        tracing::info!(tenant = %ctx.tenant_id, actor = %ctx.subject, action, target, "audit");
        if let Some(pool) = &self.pool {
            let result = sqlx::query(
                "INSERT INTO audit_log (tenant_id, actor, action, target, source_ip, detail) \
                 VALUES ($1, $2, $3, $4, $5, $6)",
            )
            .bind(&ctx.tenant_id)
            .bind(&ctx.subject)
            .bind(action)
            .bind(target)
            .bind(ip)
            .bind(detail)
            .execute(pool)
            .await;
            if let Err(err) = result {
                tracing::warn!(error = %err, "could not write the audit log");
            }
        }
    }
}

/// A channel to a service, spread over every copy of it (see
/// [`cdq_common::grpc`]).
fn channel(url: &str, timeout_ms: u64) -> anyhow::Result<Channel> {
    cdq_common::grpc::client_channel(url, timeout_ms)
}

/// Opens the database (when set) and the service connections.
pub async fn build_state(settings: Settings, key: InternalKey) -> anyhow::Result<Arc<AppState>> {
    let pool = match &settings.database_url {
        Some(url) => Some(
            cdq_common::db::connect_and_migrate(
                url,
                SCHEMA,
                settings.db_max_connections,
                &MIGRATOR,
            )
            .await?,
        ),
        None => None,
    };
    let query = QueryServiceClient::new(channel(&settings.query_url, settings.grpc_timeout_ms)?);
    let catalog = settings
        .catalog_url
        .as_deref()
        .map(|url| channel(url, settings.grpc_timeout_ms).map(CatalogServiceClient::new))
        .transpose()?;
    let quality = settings
        .quality_url
        .as_deref()
        .map(|url| channel(url, settings.grpc_timeout_ms).map(QualityServiceClient::new))
        .transpose()?;

    let ask = settings
        .ask_url
        .as_deref()
        .map(|url| channel(url, settings.grpc_timeout_ms).map(AskServiceClient::new))
        .transpose()?;

    let agents = settings
        .agents_url
        .as_deref()
        .map(|url| channel(url, settings.grpc_timeout_ms).map(AgentsServiceClient::new))
        .transpose()?;

    let auth = Authenticator::new(&settings, pool.clone())?;
    if !auth.keys_required() {
        tracing::warn!(
            "API_KEY and DATABASE_URL are not set: /query is open to anyone who can reach this server"
        );
    }
    if settings.test_faults {
        tracing::warn!("CDQ_ENABLE_TEST_FAULTS is on; never use this in production");
    }
    let limiter = Limiter::new(
        settings.rate_per_minute,
        settings.rate_burst,
        settings.trust_proxy_headers,
    );
    let ask_limiter = Limiter::new(
        settings.ask_rate_per_minute,
        settings.ask_rate_burst,
        settings.trust_proxy_headers,
    );
    Ok(Arc::new(AppState {
        settings,
        auth,
        limiter,
        ask_limiter,
        key,
        query,
        catalog,
        quality,
        ask,
        agents,
        pool,
    }))
}

pub fn router(state: Arc<AppState>) -> Router {
    let x_request_id = HeaderName::from_static("x-request-id");
    let ui_routes = if state.settings.ui_enabled {
        Router::new()
            .route("/ui", get(ui::redirect))
            .route("/ui/", get(ui::index))
            .route("/ui/app.js", get(ui::app_js))
            .route("/ui/app.css", get(ui::app_css))
            .route("/ui/config.json", get(ui::config))
    } else {
        Router::new()
    };
    let mut app = Router::new()
        .merge(ui_routes)
        .route("/", get(routes::root))
        .route("/health", get(routes::health))
        .route("/ready", get(routes::ready))
        .route("/query", post(routes::query))
        .route("/schema", get(routes::schema))
        .route("/v1/query", post(routes::query))
        .route("/v1/schema", get(routes::schema))
        .route("/v1/ask", post(routes::ask))
        .route("/v1/audit", get(routes::list_audit))
        .route("/v1/sources", post(routes::create_source))
        .route(
            "/v1/pipelines",
            post(routes::create_pipeline).get(routes::list_pipelines),
        )
        .route("/v1/pipelines/{pipeline_id}", get(routes::get_pipeline))
        .route(
            "/v1/pipelines/{pipeline_id}/runs",
            post(routes::request_run),
        )
        .route("/v1/runs", get(routes::list_runs))
        .route("/v1/runs/{run_id}", get(routes::get_run))
        .route("/v1/runs/{run_id}/retry", post(routes::retry_run))
        .route("/v1/tables/{table}/rejects", get(routes::list_rejects))
        .route(
            "/v1/tables/{table}/rollback",
            post(routes::request_rollback),
        )
        .route("/v1/rollbacks/{rollback_id}", get(routes::get_rollback))
        .route("/v1/dead-letters", get(routes::list_dead_letters))
        .route("/v1/alerts", get(routes::list_alerts))
        .route("/v1/schedules/run-due", post(routes::run_due))
        .route("/v1/whoami", get(repairs::whoami))
        .route("/v1/runs/{run_id}/checks", get(repairs::run_checks))
        .route(
            "/v1/pipelines/{pipeline_id}/trials",
            post(repairs::start_trial),
        )
        .route(
            "/v1/pipelines/{pipeline_id}/versions",
            get(repairs::list_versions),
        )
        .route("/v1/incidents", get(repairs::list_incidents))
        .route("/v1/incidents/{incident_id}", get(repairs::get_incident))
        .route(
            "/v1/incidents/{incident_id}/approve",
            post(repairs::approve_incident),
        )
        .route(
            "/v1/incidents/{incident_id}/reject",
            post(repairs::reject_incident),
        )
        .route(
            "/v1/agents/settings",
            get(repairs::get_settings).put(repairs::put_settings),
        )
        .route("/metrics", get(routes::metrics))
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::method_not_allowed)
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            limits::rate_limit,
        ))
        .layer(CatchPanicLayer::custom(
            |_: Box<dyn std::any::Any + Send>| {
                tracing::error!("request handler panicked");
                let mut response = error::panic_response();
                limits::add_security_headers(&mut response);
                response
            },
        ))
        .layer(axum::middleware::from_fn(limits::body_limit_and_headers))
        .layer(axum::middleware::from_fn(http_metrics));

    let origins: Vec<HeaderValue> = state
        .settings
        .allowed_origins
        .iter()
        .filter_map(|o| o.parse().ok())
        .collect();
    if !origins.is_empty() {
        app = app.layer(
            CorsLayer::new()
                .allow_origin(AllowOrigin::list(origins))
                .allow_methods([Method::GET, Method::POST])
                .allow_headers([
                    http::header::CONTENT_TYPE,
                    http::header::AUTHORIZATION,
                    HeaderName::from_static("x-api-key"),
                ]),
        );
    }
    app.layer(TraceLayer::new_for_http())
        .layer(PropagateRequestIdLayer::new(x_request_id.clone()))
        .layer(SetRequestIdLayer::new(x_request_id, MakeRequestUuid))
        .with_state(state)
}

/// Counts requests and times them, by route pattern (never the raw path,
/// which would hold ids) and status.
async fn http_metrics(
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let route = request
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map_or_else(|| "unmatched".to_string(), |p| p.as_str().to_string());
    let method = request.method().as_str().to_string();
    let started = std::time::Instant::now();
    let response = next.run(request).await;
    let status = response.status().as_u16().to_string();
    metrics::counter!("cdq_http_requests_total", "method" => method.clone(), "route" => route.clone(), "status" => status)
        .increment(1);
    metrics::histogram!("cdq_http_request_seconds", "method" => method, "route" => route)
        .record(started.elapsed().as_secs_f64());
    response
}

/// Serves HTTP on `listener` until `shutdown` resolves.
pub async fn serve(
    settings: Settings,
    key: InternalKey,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let state = build_state(settings, key).await?;
    let sweeper = state.clone();
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(Duration::from_secs(60));
        loop {
            tick.tick().await;
            sweeper.limiter.sweep();
            sweeper.ask_limiter.sweep();
            sweeper.auth.sweep();
        }
    });
    let app = router(state).into_make_service_with_connect_info::<SocketAddr>();
    // Without TCP_NODELAY a response written in two parts can wait for the
    // client's delayed ACK (about 40 ms). The gRPC clients already set it.
    let listener = listener.tap_io(|tcp| {
        if let Err(err) = tcp.set_nodelay(true) {
            tracing::debug!(error = %err, "could not set TCP_NODELAY");
        }
    });
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown)
        .await?;
    Ok(())
}

/// Opens the database for the key commands.
pub async fn open_database(settings: &Settings) -> anyhow::Result<PgPool> {
    let url = settings
        .database_url
        .as_deref()
        .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is not set; per-user keys need a database"))?;
    cdq_common::db::connect_and_migrate(url, SCHEMA, settings.db_max_connections, &MIGRATOR).await
}

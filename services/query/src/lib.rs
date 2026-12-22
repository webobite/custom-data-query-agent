//! The query service.
//!
//! Phase 0 serves the same data the Python server does: the sample CSV, loaded
//! into an in-memory DuckDB database at startup. From Phase 1 it opens the
//! DuckLake tables the lake writer commits, read-only, with the same API.
//!
//! Only the gateway calls this service. Every call must carry a signed
//! internal token for the `query` audience.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

mod cache;
mod engine;
mod grpc;

use std::future::Future;
use std::path::PathBuf;
use std::sync::Arc;

use cdq_common::config::{env_or, env_parse};
use cdq_common::internal_auth::InternalKey;
use cdq_contracts::query::v1::query_service_server::QueryServiceServer;

pub use engine::{Engine, QueryError, SqlAnswer, SqlColumn, SqlTable};

/// The gRPC audience the gateway signs tokens for.
pub const AUDIENCE: &str = "query";

#[derive(Debug, Clone)]
pub struct Settings {
    /// `QUERY_GRPC_ADDR`, default `0.0.0.0:50051`.
    pub grpc_addr: String,
    /// `DATA_FILE_PATH`, the CSV to serve until the lake arrives in Phase 1.
    pub data_file: PathBuf,
    /// `QUERY_MEMORY_LIMIT_MB`, DuckDB's memory cap, default 512.
    pub memory_limit_mb: u32,
    /// `QUERY_THREADS`, DuckDB worker threads, default 2.
    pub threads: u32,
    /// `QUERY_TIMEOUT_MS`, the longest one query may run, default 10000.
    pub timeout_ms: u64,
    /// `QUERY_PERSONAL_COLUMNS`, comma-separated columns that hold personal
    /// data, default `name`. Checked SQL from a key without the admin scope
    /// reads them masked.
    pub personal_columns: Vec<String>,
    /// `QUERY_SQL_MAX_ROWS`, the most rows one checked SELECT may return,
    /// default 1000.
    pub sql_max_rows: u64,
    /// `QUERY_DATA_TENANT`, the tenant the data file belongs to, default
    /// `DEFAULT_TENANT`. Every other tenant sees no data here: a caller's
    /// tenant comes from its signed token, never from the request.
    pub data_tenant: String,
    /// `QUERY_TENANT_MAX_CONCURRENT`, how many queries one tenant may run at
    /// once on this copy, default 8, so one busy tenant cannot take every
    /// DuckDB thread from the others.
    pub tenant_max_concurrent: usize,
    /// `QUERY_QUEUE_WAIT_MS`, how long a query waits for one of its tenant's
    /// slots before it is refused as too many requests, default 2000.
    pub queue_wait_ms: u64,
    /// `QUERY_CACHE_MAX_MB` (default 64) and `QUERY_CACHE_TTL_SECS` (default
    /// 300): the result cache's size and how long an entry is kept. A zero
    /// turns the cache off.
    pub cache_max_bytes: usize,
    pub cache_ttl_secs: u64,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            grpc_addr: env_or("QUERY_GRPC_ADDR", "0.0.0.0:50051"),
            data_file: PathBuf::from(env_or(
                "DATA_FILE_PATH",
                "mcp-server-python/data/sample_data.csv",
            )),
            memory_limit_mb: env_parse("QUERY_MEMORY_LIMIT_MB", 512)?,
            threads: env_parse("QUERY_THREADS", 2)?,
            timeout_ms: env_parse("QUERY_TIMEOUT_MS", 10_000)?,
            personal_columns: env_or("QUERY_PERSONAL_COLUMNS", "name")
                .split(',')
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .map(String::from)
                .collect(),
            sql_max_rows: env_parse("QUERY_SQL_MAX_ROWS", 1_000)?,
            data_tenant: env_or(
                "QUERY_DATA_TENANT",
                &cdq_common::tenancy::Tenancy::from_env()?.default_tenant,
            ),
            tenant_max_concurrent: env_parse("QUERY_TENANT_MAX_CONCURRENT", 8)?,
            queue_wait_ms: env_parse("QUERY_QUEUE_WAIT_MS", 2_000)?,
            cache_max_bytes: env_parse::<usize>("QUERY_CACHE_MAX_MB", 64)?
                .saturating_mul(1024 * 1024),
            cache_ttl_secs: env_parse("QUERY_CACHE_TTL_SECS", 300)?,
        })
    }
}

/// Loads the data and serves gRPC on `listener` until `shutdown` resolves.
///
/// If the data cannot be loaded, the service still starts and reports itself
/// not ready, and every query fails with `UNAVAILABLE` (fail closed), as the
/// Python server does.
pub async fn serve(
    settings: Settings,
    key: InternalKey,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let engine = match Engine::load(&settings) {
        Ok(engine) => {
            tracing::info!(records = engine.records(), "data loaded");
            Some(Arc::new(engine))
        }
        Err(err) => {
            // Log the cause without the full path, which may name the host's layout.
            let name = settings
                .data_file
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            tracing::error!(file = %name, error = %format!("{err:#}"), "could not load data; reporting not ready");
            None
        }
    };
    anyhow::ensure!(
        cdq_common::tenancy::is_valid_tenant_id(&settings.data_tenant),
        "QUERY_DATA_TENANT must be 1 to 63 lower-case letters, digits or dashes"
    );
    let service = grpc::QueryGrpc::new(engine, &settings);
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tonic::transport::Server::builder()
        .trace_fn(cdq_common::telemetry::grpc_span)
        .add_service(QueryServiceServer::with_interceptor(
            service,
            key.interceptor(AUDIENCE),
        ))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await?;
    Ok(())
}

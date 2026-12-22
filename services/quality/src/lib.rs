//! The quality service: checks each staged batch against its pipeline's
//! contract and keeps the rows that fail.
//!
//! It hears `batch.staged.<tenant>`, reads the staged Parquet file, runs the
//! checks ([`checks::evaluate`]) and then either
//! - writes the passing rows, typed, to `<tenant>/staging/<run>/passed.parquet`
//!   and announces `batch.passed.<tenant>`, or
//! - fails the run with `run.failed.<tenant>` when more rows fail than the
//!   pipeline allows (`max_reject_fraction`, default 0), so a broken file never
//!   reaches the lake.
//!
//! Either way the rejected rows, the per-check counts and the outgoing event
//! are written in one Postgres transaction, so a repeat delivery changes
//! nothing. The gateway reads rejects through gRPC (`ListRejects`).

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod checks;
mod grpc;
mod handler;

use std::future::Future;
use std::sync::Arc;

use cdq_common::config::{env_opt, env_or, env_parse};
use cdq_common::internal_auth::InternalKey;
use cdq_contracts::quality::v1::quality_service_server::QualityServiceServer;
use cdq_outbox::consumer::{ConsumerSettings, run_consumer};
use cdq_outbox::nats::NatsSettings;
use cdq_storage::Storage;
use sqlx::migrate::Migrator;
use tokio::sync::watch;

pub use grpc::QualityGrpc;
pub use handler::StagedHandler;

/// The gRPC audience the gateway signs tokens for.
pub const AUDIENCE: &str = "quality";
/// The Postgres schema this service owns.
pub const SCHEMA: &str = "quality";
/// Durable consumer name; also the crash-point prefix in tests.
pub const CONSUMER: &str = "quality";

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone)]
pub struct Settings {
    /// `QUALITY_GRPC_ADDR`, default `0.0.0.0:50053`.
    pub grpc_addr: String,
    /// `DATABASE_URL` (required).
    pub database_url: String,
    /// `DB_MAX_CONNECTIONS`, default 5.
    pub max_connections: u32,
    /// `NATS_URL` and friends. Without them the service only serves rejects.
    pub nats: Option<NatsSettings>,
    /// `QUALITY_DEGRADED_FRACTION`, default 0.1 (Phase 4): a batch that
    /// passes with at least this share of rows rejected is announced as
    /// `checks.degraded`, so the repair agents can look at it. 1 turns it off.
    pub degraded_fraction: f64,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            grpc_addr: env_or("QUALITY_GRPC_ADDR", "0.0.0.0:50053"),
            database_url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required for quality"))?,
            max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            nats: NatsSettings::from_env("cdq-quality"),
            degraded_fraction: {
                let f: f64 = env_parse("QUALITY_DEGRADED_FRACTION", 0.1)?;
                anyhow::ensure!(
                    f > 0.0 && f <= 1.0,
                    "QUALITY_DEGRADED_FRACTION must be above 0 and at most 1"
                );
                f
            },
        })
    }
}

/// Connects to Postgres, NATS and storage, starts the batch consumer and the
/// outbox relay, and serves gRPC on `listener` until `shutdown` resolves.
pub async fn serve(
    settings: Settings,
    key: InternalKey,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let pool = cdq_common::db::connect_and_migrate(
        &settings.database_url,
        SCHEMA,
        settings.max_connections,
        &MIGRATOR,
    )
    .await?;
    let storage = Storage::from_env()?;
    tracing::info!(storage = %storage.describe(), "quality database ready");

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    match &settings.nats {
        Some(nats) => {
            let (js, relay) = cdq_outbox::nats::start(nats, pool.clone(), stop_rx.clone()).await?;
            tasks.push(relay);
            let consumer = ConsumerSettings::from_env(
                cdq_outbox::nats::BATCHES_STREAM,
                CONSUMER,
                "batch.staged.>",
            )?;
            let handler = Arc::new(
                StagedHandler::new(pool.clone(), storage)
                    .with_degraded_fraction(settings.degraded_fraction),
            );
            tasks.push(tokio::spawn(run_consumer(js, consumer, handler, stop_rx)));
        }
        None => tracing::warn!("NATS_URL is not set: batches are not checked until it is"),
    }

    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let result = tonic::transport::Server::builder()
        .trace_fn(cdq_common::telemetry::grpc_span)
        .add_service(QualityServiceServer::with_interceptor(
            QualityGrpc::new(pool),
            key.interceptor(AUDIENCE),
        ))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    let _ = stop_tx.send(true);
    for task in tasks {
        let _ = task.await;
    }
    result?;
    Ok(())
}

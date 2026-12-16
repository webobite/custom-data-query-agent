//! The catalog service: sources, pipelines and run records.
//!
//! It stores the catalog, announces each requested run on NATS
//! (`run.requested.<tenant>`, carrying the pipeline's spec) through the
//! outbox, starts runs whose schedule is due when asked (`StartDueRuns`), and
//! follows the pipeline's events to keep each run's status current.

mod grpc;
mod progress;

use std::future::Future;

use cdq_common::config::{env_opt, env_or, env_parse};
use cdq_common::internal_auth::InternalKey;
use cdq_contracts::catalog::v1::catalog_service_server::CatalogServiceServer;
use std::sync::Arc;

use cdq_outbox::consumer::{ConsumerSettings, run_consumer};
use cdq_outbox::nats::NatsSettings;
use sqlx::migrate::Migrator;
use tokio::sync::watch;

pub use grpc::CatalogGrpc;

/// The gRPC audience the gateway signs tokens for.
pub const AUDIENCE: &str = "catalog";
/// The Postgres schema this service owns.
pub const SCHEMA: &str = "catalog";

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone)]
pub struct Settings {
    /// `CATALOG_GRPC_ADDR`, default `0.0.0.0:50052`.
    pub grpc_addr: String,
    /// `DATABASE_URL` (required).
    pub database_url: String,
    /// `DB_MAX_CONNECTIONS`, default 5.
    pub max_connections: u32,
    /// `NATS_URL` and friends. Without them, events wait in the outbox.
    pub nats: Option<NatsSettings>,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            grpc_addr: env_or("CATALOG_GRPC_ADDR", "0.0.0.0:50052"),
            database_url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required for the catalog"))?,
            max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            nats: NatsSettings::from_env("cdq-catalog"),
        })
    }
}

/// Connects to Postgres (running migrations) and NATS, starts the outbox
/// relay and serves gRPC on `listener` until `shutdown` resolves.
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
    tracing::info!("catalog database ready");

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    match &settings.nats {
        Some(nats) => {
            let (js, relay) = cdq_outbox::nats::start(nats, pool.clone(), stop_rx.clone()).await?;
            tasks.push(relay);
            let handler = Arc::new(progress::ProgressHandler::new(pool.clone()));
            let batches = ConsumerSettings::from_env(
                cdq_outbox::nats::BATCHES_STREAM,
                progress::CONSUMER,
                "batch.>",
            )?;
            let failures = ConsumerSettings::from_env(
                cdq_outbox::nats::RUNS_STREAM,
                "catalog-failures",
                "run.failed.>",
            )?;
            tasks.push(tokio::spawn(run_consumer(
                js.clone(),
                batches,
                handler.clone(),
                stop_rx.clone(),
            )));
            tasks.push(tokio::spawn(run_consumer(js, failures, handler, stop_rx)));
            tracing::info!("connected to NATS; outbox relay and run progress started");
        }
        None => {
            tracing::warn!("NATS_URL is not set: run events stay in the outbox until it is");
        }
    }

    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let result = tonic::transport::Server::builder()
        .add_service(CatalogServiceServer::with_interceptor(
            CatalogGrpc::new(pool),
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

//! The catalog service: sources, pipelines and run records.
//!
//! Phase 0 stores the catalog and announces each requested run on NATS
//! (`run.requested.<tenant>`) through the outbox. The services that hear that
//! event (ingest, quality, lake writer) arrive in Phase 1, and the scheduler
//! and run history routes in Phase 2.

mod grpc;

use std::future::Future;

use cdq_common::config::{env_opt, env_or, env_parse};
use cdq_common::internal_auth::InternalKey;
use cdq_contracts::catalog::v1::catalog_service_server::CatalogServiceServer;
use cdq_outbox::nats::NatsSettings;
use cdq_outbox::{Relay, RelaySettings};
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
    let relay_task = match &settings.nats {
        Some(nats) => {
            let client = cdq_outbox::nats::connect(nats).await?;
            let js = async_nats::jetstream::new(client);
            cdq_outbox::nats::ensure_streams(&js).await?;
            tracing::info!("connected to NATS; outbox relay started");
            let relay = Relay::new(pool.clone(), js, RelaySettings::default());
            Some(tokio::spawn(relay.run(stop_rx)))
        }
        None => {
            tracing::warn!("NATS_URL is not set: run events stay in the outbox until it is");
            None
        }
    };

    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let result = tonic::transport::Server::builder()
        .add_service(CatalogServiceServer::with_interceptor(
            CatalogGrpc::new(pool),
            key.interceptor(AUDIENCE),
        ))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    let _ = stop_tx.send(true);
    if let Some(task) = relay_task {
        let _ = task.await;
    }
    result?;
    Ok(())
}

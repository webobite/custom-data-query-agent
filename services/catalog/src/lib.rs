//! The catalog service: sources, pipelines and run records.
//!
//! It stores the catalog, announces each requested run on NATS
//! (`run.requested.<tenant>`, carrying the pipeline's spec) through the
//! outbox, starts runs whose schedule is due when asked (`StartDueRuns`), and
//! follows the pipeline's events to keep each run's status current.
//!
//! Phase 2 adds its own scheduler loop (scheduled runs and automatic
//! retries, with no outside timer needed), run history, backfills, dead
//! letter records, alerts (stored, and sent to a webhook when one is set)
//! and table rollbacks.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod alerts;
mod grpc;
pub mod operations;
pub mod progress;
pub mod repairs;
pub mod runs;
mod util;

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
    /// `SCHEDULER_INTERVAL_SECS`, default 30: how often the catalog starts
    /// due scheduled runs and retries by itself. 0 turns the loop off (the
    /// `/v1/schedules/run-due` route still works).
    pub scheduler_interval_secs: u64,
    /// `ALERT_REJECT_FRACTION`, default 0.1: a committed run that rejected
    /// at least this share of its rows raises an alert. Above 1 turns it off.
    pub reject_alert_fraction: f64,
    /// `ALERT_WEBHOOK_URL` (and `ALERT_WEBHOOK_TOKEN`). Without it alerts
    /// are only stored and listed.
    pub webhook: Option<alerts::WebhookSettings>,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            grpc_addr: env_or("CATALOG_GRPC_ADDR", "0.0.0.0:50052"),
            database_url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required for the catalog"))?,
            max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            nats: NatsSettings::from_env("cdq-catalog"),
            scheduler_interval_secs: env_parse("SCHEDULER_INTERVAL_SECS", 30)?,
            reject_alert_fraction: env_parse("ALERT_REJECT_FRACTION", 0.1)?,
            webhook: alerts::WebhookSettings::from_env()?,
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
            let progress = Arc::new(progress::ProgressHandler::new(
                pool.clone(),
                settings.reject_alert_fraction,
            ));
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
            let dead = ConsumerSettings::from_env(
                cdq_outbox::nats::DEAD_LETTER_STREAM,
                operations::DEAD_LETTERS,
                "dlq.>",
            )?;
            let rollbacks = ConsumerSettings::from_env(
                cdq_outbox::nats::TABLES_STREAM,
                operations::ROLLBACKS,
                "table.rolled_back.>",
            )?;
            tasks.push(tokio::spawn(run_consumer(
                js.clone(),
                batches,
                progress.clone(),
                stop_rx.clone(),
            )));
            tasks.push(tokio::spawn(run_consumer(
                js.clone(),
                failures,
                progress,
                stop_rx.clone(),
            )));
            tasks.push(tokio::spawn(run_consumer(
                js.clone(),
                dead,
                Arc::new(operations::DeadLetterHandler::new(pool.clone())),
                stop_rx.clone(),
            )));
            let fixes = ConsumerSettings::from_env(
                cdq_outbox::nats::REPAIRS_STREAM,
                repairs::FIXES,
                "fix.approved.>",
            )?;
            tasks.push(tokio::spawn(run_consumer(
                js.clone(),
                fixes,
                Arc::new(repairs::FixApprovedHandler::new(pool.clone())),
                stop_rx.clone(),
            )));
            tasks.push(tokio::spawn(run_consumer(
                js,
                rollbacks,
                Arc::new(operations::RollbackResultHandler::new(pool.clone())),
                stop_rx.clone(),
            )));
            tracing::info!(
                "connected to NATS; outbox relay, run progress, dead letters, rollbacks and fixes started"
            );
        }
        None => {
            tracing::warn!("NATS_URL is not set: run events stay in the outbox until it is");
        }
    }
    if settings.scheduler_interval_secs > 0 {
        tasks.push(tokio::spawn(run_scheduler(
            pool.clone(),
            std::time::Duration::from_secs(settings.scheduler_interval_secs),
            stop_rx.clone(),
        )));
    }
    if let Some(webhook) = settings.webhook.clone() {
        tasks.push(tokio::spawn(alerts::run_sender(
            pool.clone(),
            webhook,
            stop_rx.clone(),
        )));
    }

    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let result = tonic::transport::Server::builder()
        .trace_fn(cdq_common::telemetry::grpc_span)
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

/// Starts due scheduled runs and retries every `interval`, until `shutdown`
/// flips. Several catalog copies may run it at once: each scheduled time and
/// each retry is claimed by one of them.
pub async fn run_scheduler(
    pool: sqlx::PgPool,
    interval: std::time::Duration,
    mut shutdown: watch::Receiver<bool>,
) {
    tracing::info!(interval_secs = interval.as_secs(), "scheduler started");
    loop {
        if let Err(status) = scheduler_tick(&pool).await {
            tracing::warn!(error = %status.message(), "scheduler tick failed");
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = shutdown.changed() => break,
        }
    }
}

/// One pass of the scheduler: due scheduled runs for every tenant, then due
/// retries. Returns how many runs it started.
pub async fn scheduler_tick(pool: &sqlx::PgPool) -> Result<usize, tonic::Status> {
    let scheduled = runs::start_due_runs(pool, None, "schedule").await?;
    let retries = runs::start_due_retries(pool).await?;
    metrics::gauge!("cdq_scheduler_last_tick_seconds").set(chrono::Utc::now().timestamp() as f64);
    Ok(scheduled.len() + retries.len())
}

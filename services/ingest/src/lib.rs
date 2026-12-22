//! The ingest service: reads a pipeline's source and stages the rows.
//!
//! It hears `run.requested.<tenant>`, builds the source's connector from the
//! pipeline spec carried by the event, reads the rows and writes them as
//! Parquet (every column as text, plus a row number) to
//! `<tenant>/staging/<run>/raw.parquet`. Then, in one Postgres transaction, it
//! records the read and announces `batch.staged.<tenant>` through the outbox.
//!
//! A source that cannot be read for good (missing file, bad settings, a file
//! that is not the format it claims) fails the run at once with
//! `run.failed.<tenant>`. A source that is only unreachable is retried; if it
//! stays unreachable through every delivery, the run fails as `retryable`, so
//! the catalog can start a new run later if the pipeline allows retries.
//!
//! Incremental pipelines: the spec carries the pipeline's cursor column and
//! the cursor its last committed run stopped at. Ingest reads only newer rows
//! and reports the new cursor in `batch.staged`; the catalog stores it when
//! the run commits. Backfill runs read an inclusive cursor range instead.
//!
//! Trial runs (Phase 4, a repair agent trying a fix) read the same rows as
//! the run they repair and stage under `<tenant>/trials/<run>/` instead.
//!
//! Writing the staged file is safe to repeat (same key, same content), and
//! the transaction records the event id, so a repeat delivery after a crash
//! stages once and announces once.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

use std::future::Future;
use std::sync::Arc;

use cdq_common::config::{env_opt, env_parse};
use cdq_connectors::{ConnectorEnv, ConnectorError, CursorRange, connector_for, frames};
use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{ConsumerSettings, Delivery, Handler, run_consumer};
use cdq_outbox::events::{enqueue_event, enqueue_run_failed, envelope, read_envelope};
use cdq_outbox::nats::NatsSettings;
use cdq_outbox::stages;
use cdq_storage::{Storage, batch_key};
use prost::Message;
use sqlx::PgPool;
use sqlx::migrate::Migrator;
use tokio::sync::watch;
use uuid::Uuid;

/// The Postgres schema this service owns.
pub const SCHEMA: &str = "ingest";
/// Durable consumer name; also the crash-point prefix in tests.
pub const CONSUMER: &str = "ingest";

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone)]
pub struct Settings {
    /// `DATABASE_URL` (required).
    pub database_url: String,
    /// `DB_MAX_CONNECTIONS`, default 5.
    pub max_connections: u32,
    /// `NATS_URL` and friends (required: ingest only works from events).
    pub nats: NatsSettings,
    /// Connector settings: `FILE_SOURCE_ROOT`, `SOURCE_MAX_BYTES`, the
    /// `POSTGRES_SOURCE_*` and `REST_*` limits. Source secrets are read from
    /// `CDQ_SECRET_*` variables when a run needs them.
    pub connectors: ConnectorEnv,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            database_url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required for ingest"))?,
            max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            nats: NatsSettings::from_env("cdq-ingest")
                .ok_or_else(|| anyhow::anyhow!("NATS_URL is required for ingest"))?,
            connectors: ConnectorEnv::from_env()?,
        })
    }
}

/// Connects to Postgres, NATS and storage and handles run requests until
/// `shutdown` resolves.
pub async fn serve(
    settings: Settings,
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
    tracing::info!(storage = %storage.describe(), "ingest database ready");

    let (stop_tx, stop_rx) = watch::channel(false);
    let (js, relay) =
        cdq_outbox::nats::start(&settings.nats, pool.clone(), stop_rx.clone()).await?;
    let consumer =
        ConsumerSettings::from_env(cdq_outbox::nats::RUNS_STREAM, CONSUMER, "run.requested.>")?;
    let handler = Arc::new(RunRequestedHandler::new(pool, storage, settings.connectors));
    let consumer_task = tokio::spawn(run_consumer(js, consumer, handler, stop_rx));

    shutdown.await;
    let _ = stop_tx.send(true);
    let _ = consumer_task.await;
    let _ = relay.await;
    Ok(())
}

/// Handles `run.requested.<tenant>`.
pub struct RunRequestedHandler {
    pool: PgPool,
    storage: Storage,
    connectors: ConnectorEnv,
}

impl RunRequestedHandler {
    pub fn new(pool: PgPool, storage: Storage, connectors: ConnectorEnv) -> Self {
        Self {
            pool,
            storage,
            connectors,
        }
    }

    /// Records a failed read and announces the failed run, once.
    async fn fail(
        &self,
        event_id: Uuid,
        tenant: &str,
        trace: &str,
        event: &ev::RunRequested,
        reason: &str,
        retryable: bool,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            return Ok(());
        }
        if let (Ok(run_id), Ok(pipeline_id)) = (
            Uuid::parse_str(&event.run_id),
            Uuid::parse_str(&event.pipeline_id),
        ) {
            sqlx::query(
                "INSERT INTO reads (run_id, tenant_id, pipeline_id, source_kind, error) \
                 VALUES ($1,$2,$3,$4,$5) ON CONFLICT (run_id) DO NOTHING",
            )
            .bind(run_id)
            .bind(tenant)
            .bind(pipeline_id)
            .bind(event.spec.as_ref().map_or("", |s| s.source_kind.as_str()))
            .bind(reason)
            .execute(&mut *tx)
            .await?;
        }
        enqueue_run_failed(
            &mut tx,
            tenant,
            trace,
            &event.run_id,
            &event.pipeline_id,
            "ingest",
            reason,
            0,
            0,
            retryable,
        )
        .await?;
        metrics::counter!("cdq_runs_failed_total", "stage" => "ingest").increment(1);
        tx.commit().await?;
        tracing::warn!(run_id = %event.run_id, reason, "run failed at ingest");
        Ok(())
    }
}

#[async_trait::async_trait]
impl Handler for RunRequestedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::RunRequested::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        if cdq_outbox::already_processed(&self.pool, CONSUMER, event_id).await? {
            return Ok(());
        }
        let Some(spec) = event.spec.clone() else {
            return self
                .fail(
                    event_id,
                    &tenant,
                    &trace,
                    &event,
                    "the run request carries no pipeline spec; upgrade the catalog",
                    false,
                )
                .await;
        };
        let run_id = Uuid::parse_str(&event.run_id)?;
        let pipeline_id = Uuid::parse_str(&event.pipeline_id)?;

        let connector = match connector_for(
            &spec.source_kind,
            &spec.source_settings_json,
            non_empty(&spec.cursor_column),
            &self.connectors,
        ) {
            Ok(c) => c,
            Err(e) => {
                return self
                    .fail(event_id, &tenant, &trace, &event, &e.to_string(), false)
                    .await;
            }
        };
        // A trial (Phase 4) reads what the run it repairs read: the same
        // cursor start, or the same backfill range.
        let ranged = spec.run_kind == "backfill"
            || (spec.run_kind == "trial"
                && !(spec.backfill_from.is_empty() && spec.backfill_to.is_empty()));
        let read = if ranged {
            let range = CursorRange {
                from: non_empty(&spec.backfill_from).map(str::to_owned),
                to: non_empty(&spec.backfill_to).map(str::to_owned),
            };
            connector.read_range(&range).await
        } else {
            connector.read(non_empty(&spec.cursor_after)).await
        };
        let read = match read {
            Ok(r) => r,
            Err(e @ ConnectorError::Unavailable(_)) => return Err(e.into()),
            Err(e) => {
                return self
                    .fail(event_id, &tenant, &trace, &event, &e.to_string(), false)
                    .await;
            }
        };
        // A backfill or a trial never moves the stored cursor.
        let cursor_end = if spec.run_kind == "backfill" || spec.run_kind == "trial" {
            String::new()
        } else {
            read.cursor.clone().unwrap_or_default()
        };
        let rows_read = read.frame.height() as i64;
        let mut staged = frames::with_row_numbers(read.frame)?;
        let bytes = frames::to_parquet(&mut staged)?;
        let batch_path = batch_key(&tenant, &event.run_id, &spec.run_kind, "raw.parquet");
        self.storage.put(&batch_path, bytes).await?;
        cdq_common::faults::crash_point("ingest.after_stage");

        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO reads (run_id, tenant_id, pipeline_id, source_kind, batch_path, rows_read, \
             bytes_read, fingerprint) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) ON CONFLICT (run_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(&tenant)
        .bind(pipeline_id)
        .bind(connector.kind())
        .bind(&batch_path)
        .bind(rows_read)
        .bind(i64::try_from(read.bytes_read).unwrap_or(i64::MAX))
        .bind(&read.fingerprint)
        .execute(&mut *tx)
        .await?;
        let env = envelope(&tenant, &trace, &event.run_id, "staged");
        let out = ev::BatchStaged {
            envelope: Some(env.clone()),
            run_id: event.run_id.clone(),
            pipeline_id: event.pipeline_id.clone(),
            spec: Some(spec),
            batch_path,
            rows_read,
            source_fingerprint: read.fingerprint,
            cursor_end,
        };
        enqueue_event(&mut tx, &env, stages::BATCH_STAGED, &out).await?;
        tx.commit().await?;
        metrics::counter!("cdq_rows_read_total", "source_kind" => connector.kind())
            .increment(u64::try_from(rows_read).unwrap_or(0));
        tracing::info!(run_id = %event.run_id, rows_read, "batch staged");
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        let event = ev::RunRequested::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        self.fail(
            event_id,
            &tenant,
            &trace,
            &event,
            &format!(
                "could not read the source after {} tries: {error}",
                delivery.attempt
            ),
            true,
        )
        .await
    }
}

fn non_empty(value: &str) -> Option<&str> {
    (!value.is_empty()).then_some(value)
}

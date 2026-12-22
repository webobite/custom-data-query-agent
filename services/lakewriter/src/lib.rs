//! The lake writer: commits each checked batch to its DuckLake table.
//!
//! It hears `batch.passed.<tenant>`, copies the passed Parquet file to a
//! local temporary file and writes it in one DuckLake transaction (append,
//! merge on the primary key, or replace). The snapshot's commit message holds
//! the run id; before writing, the lake writer looks for it, so a batch
//! delivered again after a crash is never written twice. Then, in one
//! Postgres transaction, it records the commit and announces
//! `batch.committed.<tenant>`, and finally deletes the run's staged files.
//!
//! Since Phase 2 it also does table rollbacks (`table.rollback.<tenant>`,
//! see [`rollback`]).

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod lake;
pub mod rollback;

use std::future::Future;
use std::io::Write;
use std::path::PathBuf;
use std::sync::Arc;

use cdq_common::config::{env_opt, env_or, env_parse};
use cdq_common::pipeline::WriteMode;
use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{ConsumerSettings, Delivery, Handler, run_consumer};
use cdq_outbox::events::{enqueue_event, enqueue_run_failed, envelope, read_envelope};
use cdq_outbox::nats::NatsSettings;
use cdq_outbox::stages;
use cdq_storage::{Storage, StorageError, batch_prefix};
use prost::Message;
use sqlx::PgPool;
use sqlx::migrate::Migrator;
use tokio::sync::watch;
use uuid::Uuid;

use crate::lake::{CatalogLocation, CommitRequest, LakeConfig};

/// The Postgres schema this service owns.
pub const SCHEMA: &str = "lakewriter";
/// Durable consumer name; also the crash-point prefix in tests.
pub const CONSUMER: &str = "lakewriter";
/// Default DuckLake catalog file.
pub const DEFAULT_CATALOG_FILE: &str = ".cdq/lake/catalog.ducklake";

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone)]
pub struct Settings {
    /// `DATABASE_URL` (required).
    pub database_url: String,
    /// `DB_MAX_CONNECTIONS`, default 5.
    pub max_connections: u32,
    /// `NATS_URL` and friends (required).
    pub nats: NatsSettings,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            database_url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required for the lake writer"))?,
            max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            nats: NatsSettings::from_env("cdq-lakewriter")
                .ok_or_else(|| anyhow::anyhow!("NATS_URL is required for the lake writer"))?,
        })
    }
}

/// Reads the lake settings:
/// - `LAKE_CATALOG`: `postgres` (use `DATABASE_URL`), a `postgres://` URL, or
///   a DuckDB file path (default `.cdq/lake/catalog.ducklake`).
/// - `LAKE_METADATA_SCHEMA`: Postgres schema for the catalog, default
///   `lake_catalog`.
/// - `LAKE_EXTENSION_DIR`: where DuckDB keeps its extensions.
/// - `STORAGE_URL`: the lake's data files go under `<storage>/lake/`.
pub fn lake_config_from_env() -> anyhow::Result<LakeConfig> {
    let raw = env_or("LAKE_CATALOG", DEFAULT_CATALOG_FILE);
    let metadata_schema = env_or("LAKE_METADATA_SCHEMA", "lake_catalog");
    anyhow::ensure!(
        cdq_common::pipeline::is_valid_ident(&metadata_schema),
        "LAKE_METADATA_SCHEMA must be a lower-case name"
    );
    let catalog = if raw == "postgres" {
        CatalogLocation::Postgres {
            url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("LAKE_CATALOG=postgres needs DATABASE_URL"))?,
            metadata_schema,
        }
    } else if raw.starts_with("postgres://") || raw.starts_with("postgresql://") {
        CatalogLocation::Postgres {
            url: raw,
            metadata_schema,
        }
    } else {
        let path = PathBuf::from(raw.strip_prefix("file://").unwrap_or(&raw));
        let path = if path.is_absolute() {
            path
        } else {
            std::env::current_dir()?.join(path)
        };
        CatalogLocation::File(path)
    };
    let storage = Storage::from_env()?;
    Ok(LakeConfig {
        catalog,
        data_path: storage.lake_data_path()?,
        extension_dir: env_opt("LAKE_EXTENSION_DIR"),
    })
}

/// Connects to Postgres, NATS and storage and commits passed batches until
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
    let lake = lake_config_from_env()?;
    // Fail at start, not on the first batch, if the lake cannot be opened.
    {
        let lake = lake.clone();
        tokio::task::spawn_blocking(move || lake::open(&lake).map(drop)).await??;
    }
    tracing::info!(data = %lake.data_path, "lake writer ready");

    let (stop_tx, stop_rx) = watch::channel(false);
    let (js, relay) =
        cdq_outbox::nats::start(&settings.nats, pool.clone(), stop_rx.clone()).await?;
    let consumer =
        ConsumerSettings::from_env(cdq_outbox::nats::BATCHES_STREAM, CONSUMER, "batch.passed.>")?;
    let rollbacks = ConsumerSettings::from_env(
        cdq_outbox::nats::TABLES_STREAM,
        rollback::CONSUMER,
        "table.rollback.>",
    )?;
    let rollback_handler = Arc::new(rollback::RollbackHandler::new(pool.clone(), lake.clone()));
    let handler = Arc::new(PassedHandler::new(pool, storage, lake));
    let consumer_task = tokio::spawn(run_consumer(js.clone(), consumer, handler, stop_rx.clone()));
    let rollback_task = tokio::spawn(run_consumer(js, rollbacks, rollback_handler, stop_rx));

    shutdown.await;
    let _ = stop_tx.send(true);
    let _ = consumer_task.await;
    let _ = rollback_task.await;
    let _ = relay.await;
    Ok(())
}

/// Handles `batch.passed.<tenant>`.
pub struct PassedHandler {
    pool: PgPool,
    storage: Storage,
    lake: LakeConfig,
}

impl PassedHandler {
    pub fn new(pool: PgPool, storage: Storage, lake: LakeConfig) -> Self {
        Self {
            pool,
            storage,
            lake,
        }
    }

    async fn fail(
        &self,
        event_id: Uuid,
        tenant: &str,
        trace: &str,
        event: &ev::BatchPassed,
        reason: &str,
        retryable: bool,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            enqueue_run_failed(
                &mut tx,
                tenant,
                trace,
                &event.run_id,
                &event.pipeline_id,
                "lakewriter",
                reason,
                event.rows_read,
                event.rows_rejected,
                retryable,
            )
            .await?;
            metrics::counter!("cdq_runs_failed_total", "stage" => "lakewriter").increment(1);
        }
        tx.commit().await?;
        tracing::warn!(run_id = %event.run_id, reason, "run failed at the lake writer");
        Ok(())
    }
}

impl PassedHandler {
    /// Phase 4: writes a trial batch into a private copy of the table at the
    /// last good run's snapshot and reports how it went. The lake is never
    /// changed and no commit is recorded.
    #[allow(clippy::too_many_arguments)]
    async fn trial(
        &self,
        event_id: Uuid,
        tenant: &str,
        trace: &str,
        event: &ev::BatchPassed,
        spec: &ev::PipelineSpec,
        req: CommitRequest,
        file: tempfile::NamedTempFile,
    ) -> anyhow::Result<()> {
        let lake = self.lake.clone();
        let base = spec.trial_base_snapshot;
        let outcome = tokio::task::spawn_blocking(move || lake::trial(&lake, &req, base)).await?;
        drop(file);
        let result = match outcome {
            Ok(r) => r,
            Err(e) => {
                let reason = match e.downcast_ref::<lake::Refused>() {
                    Some(refused) => refused.to_string(),
                    None => format!("the trial could not be written to the copy: {e}"),
                };
                let reason: String = reason.chars().take(400).collect();
                let out = self
                    .fail(event_id, tenant, trace, event, &reason, false)
                    .await;
                let _ = self
                    .storage
                    .delete_prefix(&batch_prefix(tenant, &event.run_id, "trial"))
                    .await;
                return out;
            }
        };
        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            return Ok(());
        }
        let env = envelope(tenant, trace, &event.run_id, "committed");
        let out = ev::BatchCommitted {
            envelope: Some(env.clone()),
            run_id: event.run_id.clone(),
            pipeline_id: event.pipeline_id.clone(),
            target_table: spec.target_table.clone(),
            rows_loaded: result.rows_loaded,
            snapshot_id: 0,
            trial: true,
            table_rows: result.table_rows,
        };
        enqueue_event(&mut tx, &env, stages::BATCH_COMMITTED, &out).await?;
        tx.commit().await?;
        tracing::info!(
            run_id = %event.run_id,
            base_snapshot = result.base_snapshot,
            rows = result.rows_loaded,
            "trial written to a private copy"
        );
        let _ = self
            .storage
            .delete_prefix(&batch_prefix(tenant, &event.run_id, "trial"))
            .await;
        Ok(())
    }
}

#[async_trait::async_trait]
impl Handler for PassedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::BatchPassed::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        if cdq_outbox::already_processed(&self.pool, CONSUMER, event_id).await? {
            return Ok(());
        }
        let spec = event.spec.clone().unwrap_or_default();
        let write_mode: WriteMode = match spec.write_mode.parse() {
            Ok(m) => m,
            Err(e) => {
                return self
                    .fail(event_id, &tenant, &trace, &event, &e, false)
                    .await;
            }
        };
        if !cdq_common::pipeline::is_valid_ident(&spec.target_table) {
            return self
                .fail(
                    event_id,
                    &tenant,
                    &trace,
                    &event,
                    "the target table name is not valid",
                    false,
                )
                .await;
        }
        let run_id = Uuid::parse_str(&event.run_id)?;
        let pipeline_id = Uuid::parse_str(&event.pipeline_id)?;

        let bytes = match self.storage.get(&event.batch_path).await {
            Ok(b) => b,
            Err(StorageError::NotFound(_)) => {
                return self
                    .fail(
                        event_id,
                        &tenant,
                        &trace,
                        &event,
                        "the checked batch is missing",
                        false,
                    )
                    .await;
            }
            Err(e) => return Err(e.into()),
        };
        let mut file = tempfile::Builder::new()
            .prefix("cdq-batch-")
            .suffix(".parquet")
            .tempfile()?;
        file.write_all(&bytes)?;
        file.flush()?;

        let req = CommitRequest {
            tenant: tenant.clone(),
            table: spec.target_table.clone(),
            write_mode,
            primary_key: spec.primary_key.clone(),
            parquet_path: file.path().to_path_buf(),
            run_id: event.run_id.clone(),
        };
        if spec.run_kind == "trial" {
            return self
                .trial(event_id, &tenant, &trace, &event, &spec, req, file)
                .await;
        }
        let lake = self.lake.clone();
        let result = match tokio::task::spawn_blocking(move || lake::commit(&lake, &req)).await? {
            Ok(r) => r,
            Err(e) => match e.downcast_ref::<lake::Refused>() {
                Some(refused) => {
                    let reason = refused.to_string();
                    return self
                        .fail(event_id, &tenant, &trace, &event, &reason, false)
                        .await;
                }
                None => return Err(e),
            },
        };
        drop(file);
        cdq_common::faults::crash_point("lakewriter.after_lake_commit");
        let rows_loaded = if result.already_committed {
            event.rows_passed
        } else {
            result.rows_loaded
        };

        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            return Ok(());
        }
        sqlx::query(
            "INSERT INTO commits (run_id, tenant_id, pipeline_id, table_name, write_mode, \
             snapshot_id, rows_loaded) VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT (run_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(&tenant)
        .bind(pipeline_id)
        .bind(&spec.target_table)
        .bind(write_mode.as_str())
        .bind(result.snapshot_id)
        .bind(rows_loaded)
        .execute(&mut *tx)
        .await?;
        let env = envelope(&tenant, &trace, &event.run_id, "committed");
        let out = ev::BatchCommitted {
            envelope: Some(env.clone()),
            run_id: event.run_id.clone(),
            pipeline_id: event.pipeline_id.clone(),
            target_table: spec.target_table.clone(),
            rows_loaded,
            snapshot_id: result.snapshot_id,
            trial: false,
            table_rows: 0,
        };
        enqueue_event(&mut tx, &env, stages::BATCH_COMMITTED, &out).await?;
        tx.commit().await?;
        if !result.already_committed {
            metrics::counter!("cdq_rows_loaded_total")
                .increment(u64::try_from(rows_loaded).unwrap_or(0));
        }
        tracing::info!(
            run_id = %event.run_id,
            snapshot = result.snapshot_id,
            rows_loaded,
            repeat = result.already_committed,
            "batch committed"
        );
        let _ = self
            .storage
            .delete_prefix(&batch_prefix(&tenant, &event.run_id, &spec.run_kind))
            .await;
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        let event = ev::BatchPassed::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        self.fail(
            event_id,
            &tenant,
            &trace,
            &event,
            &format!(
                "could not write to the lake after {} tries: {error}",
                delivery.attempt
            ),
            true,
        )
        .await
    }
}

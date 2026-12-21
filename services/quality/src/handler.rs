//! Handles `batch.staged.<tenant>`.
//!
//! Phase 4: the pipeline's column map renames source columns before the
//! checks, the column names a batch arrived with are kept (names only), and
//! a batch that passes with many rejects is announced as `checks.degraded`.
//! Trial runs read and write under their own prefix and are never announced
//! as degraded.

use cdq_common::pipeline::{Contract, WriteMode, parse_column_map};
use cdq_connectors::frames;
use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler};
use cdq_outbox::events::{enqueue_event, enqueue_run_failed, envelope, read_envelope};
use cdq_outbox::stages;
use cdq_storage::{Storage, StorageError, batch_key, batch_prefix};
use prost::Message;
use sqlx::PgPool;
use uuid::Uuid;

use crate::CONSUMER;
use crate::checks::{self, Outcome};

pub struct StagedHandler {
    pool: PgPool,
    storage: Storage,
    degraded_fraction: f64,
}

impl StagedHandler {
    pub fn new(pool: PgPool, storage: Storage) -> Self {
        Self {
            pool,
            storage,
            degraded_fraction: 0.1,
        }
    }

    /// Sets the reject share at which a passing batch counts as degraded.
    pub fn with_degraded_fraction(mut self, fraction: f64) -> Self {
        self.degraded_fraction = fraction;
        self
    }
}

/// What checking a batch came to.
enum Verdict {
    Passed(Outcome),
    Failed {
        reason: String,
        outcome: Option<Outcome>,
    },
}

#[async_trait::async_trait]
impl Handler for StagedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::BatchStaged::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        if cdq_outbox::already_processed(&self.pool, CONSUMER, event_id).await? {
            return Ok(());
        }
        let spec = event.spec.clone().unwrap_or_default();
        let run_id = Uuid::parse_str(&event.run_id)?;
        let pipeline_id = Uuid::parse_str(&event.pipeline_id)?;

        let (checked, columns_seen) = self.check(&event, &spec).await?;
        let verdict = match checked {
            Ok(outcome) => {
                if outcome.reject_fraction() > spec.max_reject_fraction {
                    Verdict::Failed {
                        reason: outcome.summary(),
                        outcome: Some(outcome),
                    }
                } else {
                    Verdict::Passed(outcome)
                }
            }
            Err(reason) => Verdict::Failed {
                reason,
                outcome: None,
            },
        };

        let passed_key = batch_key(&tenant, &event.run_id, &spec.run_kind, "passed.parquet");
        if let Verdict::Passed(outcome) = &verdict {
            let mut passed = outcome.passed.clone();
            let bytes = frames::to_parquet(&mut passed)?;
            self.storage.put(&passed_key, bytes).await?;
            cdq_common::faults::crash_point("quality.after_write");
        }

        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            return Ok(());
        }
        let (outcome, failed_reason) = match &verdict {
            Verdict::Passed(o) => (Some(o), None),
            Verdict::Failed { reason, outcome } => (outcome.as_ref(), Some(reason.clone())),
        };
        let rows_read = outcome.map_or(event.rows_read, |o| o.rows_read as i64);
        let rows_rejected = outcome.map_or(0, |o| o.rows_rejected as i64);
        let rows_passed = match &verdict {
            Verdict::Passed(o) => o.passed.height() as i64,
            Verdict::Failed { .. } => 0,
        };
        sqlx::query(
            "INSERT INTO batch_results (run_id, tenant_id, pipeline_id, table_name, rows_read, \
             rows_passed, rows_rejected, passed, reason, columns_seen, run_kind) \
             VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11) ON CONFLICT (run_id) DO NOTHING",
        )
        .bind(run_id)
        .bind(&tenant)
        .bind(pipeline_id)
        .bind(&spec.target_table)
        .bind(rows_read)
        .bind(rows_passed)
        .bind(rows_rejected)
        .bind(failed_reason.is_none())
        .bind(&failed_reason)
        .bind(&columns_seen)
        .bind(&spec.run_kind)
        .execute(&mut *tx)
        .await?;
        if let Some(outcome) = outcome {
            for (name, failed) in &outcome.check_counts {
                sqlx::query(
                    "INSERT INTO check_results (run_id, check_name, failed_rows) VALUES ($1,$2,$3) \
                     ON CONFLICT DO NOTHING",
                )
                .bind(run_id)
                .bind(name)
                .bind(i64::try_from(*failed).unwrap_or(i64::MAX))
                .execute(&mut *tx)
                .await?;
            }
            for reject in &outcome.rejects {
                sqlx::query(
                    "INSERT INTO rejects (run_id, tenant_id, table_name, source_row, failed_checks, \
                     row_data) VALUES ($1,$2,$3,$4,$5,$6)",
                )
                .bind(run_id)
                .bind(&tenant)
                .bind(&spec.target_table)
                .bind(reject.source_row)
                .bind(&reject.failed_checks)
                .bind(serde_json::Value::Object(reject.row.clone()))
                .execute(&mut *tx)
                .await?;
            }
        }
        match &verdict {
            Verdict::Passed(_) => {
                let env = envelope(&tenant, &trace, &event.run_id, "passed");
                let out = ev::BatchPassed {
                    envelope: Some(env.clone()),
                    run_id: event.run_id.clone(),
                    pipeline_id: event.pipeline_id.clone(),
                    spec: Some(spec.clone()),
                    batch_path: passed_key,
                    rows_read,
                    rows_passed,
                    rows_rejected,
                };
                enqueue_event(&mut tx, &env, stages::BATCH_PASSED, &out).await?;
                if spec.run_kind != "trial"
                    && rows_read > 0
                    && rows_rejected as f64 / rows_read as f64 >= self.degraded_fraction
                {
                    let env = envelope(&tenant, &trace, &event.run_id, "degraded");
                    let out = ev::ChecksDegraded {
                        envelope: Some(env.clone()),
                        run_id: event.run_id.clone(),
                        pipeline_id: event.pipeline_id.clone(),
                        target_table: spec.target_table.clone(),
                        rows_read,
                        rows_rejected,
                    };
                    enqueue_event(&mut tx, &env, stages::CHECKS_DEGRADED, &out).await?;
                }
            }
            Verdict::Failed { reason, .. } => {
                enqueue_run_failed(
                    &mut tx,
                    &tenant,
                    &trace,
                    &event.run_id,
                    &event.pipeline_id,
                    "quality",
                    reason,
                    rows_read,
                    rows_rejected,
                    false,
                )
                .await?;
            }
        }
        tx.commit().await?;

        match &verdict {
            Verdict::Passed(_) => {
                metrics::counter!("cdq_rows_rejected_total")
                    .increment(u64::try_from(rows_rejected).unwrap_or(0));
                tracing::info!(run_id = %event.run_id, rows_passed, rows_rejected, "batch passed");
            }
            Verdict::Failed { reason, .. } => {
                metrics::counter!("cdq_runs_failed_total", "stage" => "quality").increment(1);
                tracing::warn!(run_id = %event.run_id, %reason, "batch failed checks");
                // Nothing goes on to the lake; drop the staged files.
                let _ = self
                    .storage
                    .delete_prefix(&batch_prefix(&tenant, &event.run_id, &spec.run_kind))
                    .await;
            }
        }
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        let event = ev::BatchStaged::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        let mut tx = self.pool.begin().await?;
        if cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            enqueue_run_failed(
                &mut tx,
                &tenant,
                &trace,
                &event.run_id,
                &event.pipeline_id,
                "quality",
                &format!(
                    "could not check the batch after {} tries: {error}",
                    delivery.attempt
                ),
                event.rows_read,
                0,
                true,
            )
            .await?;
        }
        tx.commit().await?;
        Ok(())
    }
}

impl StagedHandler {
    /// Reads the staged batch and runs the checks. `Ok(Err(reason))` means the
    /// batch can never pass; `Err` means try again later. Also returns the
    /// column names the batch arrived with, when it could be read.
    async fn check(
        &self,
        event: &ev::BatchStaged,
        spec: &ev::PipelineSpec,
    ) -> anyhow::Result<(Result<Outcome, String>, Vec<String>)> {
        let mut seen = Vec::new();
        let result = self.check_inner(event, spec, &mut seen).await?;
        Ok((result, seen))
    }

    async fn check_inner(
        &self,
        event: &ev::BatchStaged,
        spec: &ev::PipelineSpec,
        seen: &mut Vec<String>,
    ) -> anyhow::Result<Result<Outcome, String>> {
        let write_mode: WriteMode = match spec.write_mode.parse() {
            Ok(m) => m,
            Err(e) => return Ok(Err(e)),
        };
        let column_map = match parse_column_map(&spec.column_map_json) {
            Ok(m) => m,
            Err(e) => return Ok(Err(format!("the pipeline's column map is not valid: {e}"))),
        };
        let contract = match Contract::from_parts(
            &spec.columns_json,
            &spec.checks_json,
            spec.max_reject_fraction,
            &spec.primary_key,
        ) {
            Ok(c) => c,
            Err(e) => return Ok(Err(format!("the pipeline's contract is not valid: {e}"))),
        };
        let bytes = match self.storage.get(&event.batch_path).await {
            Ok(b) => b,
            Err(StorageError::NotFound(_)) => {
                return Ok(Err("the staged batch is missing".into()));
            }
            Err(e) => return Err(e.into()),
        };
        let mut raw = match frames::from_parquet(bytes) {
            Ok(df) => df,
            Err(e) => return Ok(Err(format!("the staged batch cannot be read: {e}"))),
        };
        *seen = checks::column_names(&raw);
        checks::apply_column_map(&mut raw, &column_map)?;
        let pk = spec.primary_key.clone();
        let result =
            tokio::task::spawn_blocking(move || checks::evaluate(&raw, &contract, write_mode, &pk))
                .await?;
        Ok(match result {
            Ok(outcome) => Ok(outcome),
            Err(checks::BatchError::Engine(e)) => return Err(anyhow::anyhow!(e)),
            Err(e) => Err(e.to_string()),
        })
    }
}

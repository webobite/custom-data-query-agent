//! Keeps run records up to date from the pipeline's events.
//!
//! `batch.staged`, `batch.passed` and `batch.committed` move a run forward
//! (requested, staged, checked, committed); `run.failed` ends it. A run never
//! moves backwards and a finished run never changes, so events that arrive
//! late or twice are harmless.

use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler};
use cdq_outbox::events::read_envelope;
use cdq_outbox::stages;
use prost::Message;
use sqlx::PgPool;
use uuid::Uuid;

/// Consumer name for run progress.
pub const CONSUMER: &str = "catalog-progress";

pub struct ProgressHandler {
    pool: PgPool,
}

impl ProgressHandler {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

fn stage_of(subject: &str) -> &str {
    // Subjects are <a>.<b>.<tenant>; the stage is the first two parts.
    match subject.rmatch_indices('.').next() {
        Some((i, _)) => &subject[..i],
        None => subject,
    }
}

#[async_trait::async_trait]
impl Handler for ProgressHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let payload = delivery.payload.as_ref();
        let stage = stage_of(&delivery.subject);
        let mut tx = self.pool.begin().await?;
        match stage {
            stages::BATCH_STAGED => {
                let e = ev::BatchStaged::decode(payload)?;
                let (id, tenant, _) = read_envelope(e.envelope.as_ref())?;
                if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, id).await? {
                    return Ok(());
                }
                sqlx::query(
                    "UPDATE runs SET status = 'staged', rows_read = $3, \
                     started_at = COALESCE(started_at, now()) \
                     WHERE id = $1 AND tenant_id = $2 AND status = 'requested'",
                )
                .bind(Uuid::parse_str(&e.run_id)?)
                .bind(&tenant)
                .bind(e.rows_read)
                .execute(&mut *tx)
                .await?;
            }
            stages::BATCH_PASSED => {
                let e = ev::BatchPassed::decode(payload)?;
                let (id, tenant, _) = read_envelope(e.envelope.as_ref())?;
                if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, id).await? {
                    return Ok(());
                }
                sqlx::query(
                    "UPDATE runs SET status = 'checked', rows_read = $3, rows_rejected = $4, \
                     started_at = COALESCE(started_at, now()) \
                     WHERE id = $1 AND tenant_id = $2 AND status IN ('requested', 'staged')",
                )
                .bind(Uuid::parse_str(&e.run_id)?)
                .bind(&tenant)
                .bind(e.rows_read)
                .bind(e.rows_rejected)
                .execute(&mut *tx)
                .await?;
            }
            stages::BATCH_COMMITTED => {
                let e = ev::BatchCommitted::decode(payload)?;
                let (id, tenant, _) = read_envelope(e.envelope.as_ref())?;
                if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, id).await? {
                    return Ok(());
                }
                sqlx::query(
                    "UPDATE runs SET status = 'committed', rows_loaded = $3, snapshot_id = $4, \
                     finished_at = now(), started_at = COALESCE(started_at, now()) \
                     WHERE id = $1 AND tenant_id = $2 AND status IN ('requested', 'staged', 'checked')",
                )
                .bind(Uuid::parse_str(&e.run_id)?)
                .bind(&tenant)
                .bind(e.rows_loaded)
                .bind(e.snapshot_id)
                .execute(&mut *tx)
                .await?;
            }
            stages::RUN_FAILED => {
                let e = ev::RunFailed::decode(payload)?;
                let (id, tenant, _) = read_envelope(e.envelope.as_ref())?;
                if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, id).await? {
                    return Ok(());
                }
                sqlx::query(
                    "UPDATE runs SET status = 'failed', error = $3, failed_stage = $4, \
                     rows_read = GREATEST(rows_read, $5), rows_rejected = $6, finished_at = now() \
                     WHERE id = $1 AND tenant_id = $2 AND status NOT IN ('committed', 'failed')",
                )
                .bind(Uuid::parse_str(&e.run_id)?)
                .bind(&tenant)
                .bind(e.reason.chars().take(500).collect::<String>())
                .bind(&e.stage)
                .bind(e.rows_read)
                .bind(e.rows_rejected)
                .execute(&mut *tx)
                .await?;
            }
            other => {
                tracing::debug!(stage = other, "ignoring event");
                return Ok(());
            }
        }
        tx.commit().await?;
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        // A progress update that cannot be applied is logged and dropped; the
        // run's own stages carry on.
        tracing::error!(subject = %delivery.subject, error = %format!("{error:#}"), "dropping run progress event");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn stage_names() {
        assert_eq!(super::stage_of("batch.staged.acme"), "batch.staged");
        assert_eq!(super::stage_of("run.failed.default"), "run.failed");
    }
}

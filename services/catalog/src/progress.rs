//! Keeps run records up to date from the pipeline's events.
//!
//! `batch.staged`, `batch.passed` and `batch.committed` move a run forward
//! (requested, staged, checked, committed); `run.failed` ends it. A run never
//! moves backwards and a finished run never changes, so events that arrive
//! late or twice are harmless.
//!
//! Phase 2 adds three things here, each in the same transaction as the
//! status change: a committed incremental run moves its pipeline's stored
//! cursor, a failed run raises an alert and (when the failure may pass and
//! the pipeline allows it) gets a retry time, and a committed run that
//! rejected too many rows raises an alert.
//!
//! Phase 4: a trial run (a repair agent's try of a fix on a private copy)
//! moves through the same statuses, but never moves a cursor, raises no
//! alert and is never retried. Its "commit" wrote only to the copy, so it
//! records the copy's row count and no snapshot.

use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler};
use cdq_outbox::events::read_envelope;
use cdq_outbox::stages;
use prost::Message;
use sqlx::{PgPool, Postgres, Row, Transaction};
use uuid::Uuid;

use crate::alerts;
use crate::runs::retry_wait;

/// Consumer name for run progress.
pub const CONSUMER: &str = "catalog-progress";

pub struct ProgressHandler {
    pool: PgPool,
    /// Share of rows rejected (0 to 1) at or above which a committed run
    /// raises an alert. Above 1 turns the alert off.
    reject_alert_fraction: f64,
}

impl ProgressHandler {
    pub fn new(pool: PgPool, reject_alert_fraction: f64) -> Self {
        Self {
            pool,
            reject_alert_fraction,
        }
    }
}

/// Moves the pipeline's stored cursor to where committed run `run_id`
/// stopped. Backfills never move it, and it only moves from where the run
/// started, so an older run that commits late cannot move it back.
async fn advance_cursor(tx: &mut Transaction<'_, Postgres>, run_id: Uuid) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE pipelines p SET cursor_value = r.cursor_end FROM runs r \
         WHERE r.id = $1 AND p.id = r.pipeline_id AND p.tenant_id = r.tenant_id \
         AND r.status = 'committed' AND r.kind NOT IN ('backfill', 'trial') \
         AND p.cursor_column IS NOT NULL \
         AND r.cursor_end IS NOT NULL AND r.cursor_end <> '' \
         AND p.cursor_value IS NOT DISTINCT FROM r.cursor_start",
    )
    .bind(run_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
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
                let run_id = Uuid::parse_str(&e.run_id)?;
                sqlx::query(
                    "UPDATE runs SET status = 'staged', rows_read = $3, \
                     started_at = COALESCE(started_at, now()) \
                     WHERE id = $1 AND tenant_id = $2 AND status = 'requested'",
                )
                .bind(run_id)
                .bind(&tenant)
                .bind(e.rows_read)
                .execute(&mut *tx)
                .await?;
                // The cursor is kept whatever the status, since batch.committed
                // can arrive first; the pipeline's cursor moves once both have.
                sqlx::query(
                    "UPDATE runs SET cursor_end = $3 WHERE id = $1 AND tenant_id = $2 \
                     AND cursor_end IS NULL",
                )
                .bind(run_id)
                .bind(&tenant)
                .bind(
                    e.cursor_end
                        .chars()
                        .take(crate::runs::MAX_CURSOR_LEN * 2)
                        .collect::<String>(),
                )
                .execute(&mut *tx)
                .await?;
                advance_cursor(&mut tx, run_id).await?;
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
                let run_id = Uuid::parse_str(&e.run_id)?;
                if e.trial {
                    sqlx::query(
                        "UPDATE runs SET status = 'committed', rows_loaded = $3, table_rows = $4, \
                         finished_at = now(), started_at = COALESCE(started_at, now()) \
                         WHERE id = $1 AND tenant_id = $2 AND kind = 'trial' \
                         AND status IN ('requested', 'staged', 'checked')",
                    )
                    .bind(run_id)
                    .bind(&tenant)
                    .bind(e.rows_loaded)
                    .bind(e.table_rows)
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    return Ok(());
                }
                let committed = sqlx::query(
                    "UPDATE runs SET status = 'committed', rows_loaded = $3, snapshot_id = $4, \
                     finished_at = now(), started_at = COALESCE(started_at, now()), retry_at = NULL \
                     WHERE id = $1 AND tenant_id = $2 AND status IN ('requested', 'staged', 'checked') \
                     AND kind <> 'trial' \
                     RETURNING pipeline_id, rows_read, rows_rejected",
                )
                .bind(run_id)
                .bind(&tenant)
                .bind(e.rows_loaded)
                .bind(e.snapshot_id)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(row) = committed {
                    advance_cursor(&mut tx, run_id).await?;
                    let read: i64 = row.try_get("rows_read")?;
                    let rejected: i64 = row.try_get("rows_rejected")?;
                    if high_reject_rate(read, rejected, self.reject_alert_fraction) {
                        alerts::raise(
                            &mut tx,
                            &tenant,
                            alerts::kinds::HIGH_REJECT_RATE,
                            &format!(
                                "run {run_id} loaded into {} but rejected {rejected} of {read} rows",
                                e.target_table
                            ),
                            Some(run_id),
                            Some(row.try_get("pipeline_id")?),
                        )
                        .await?;
                    }
                }
            }
            stages::RUN_FAILED => {
                let e = ev::RunFailed::decode(payload)?;
                let (id, tenant, _) = read_envelope(e.envelope.as_ref())?;
                if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, id).await? {
                    return Ok(());
                }
                let run_id = Uuid::parse_str(&e.run_id)?;
                let reason = e.reason.chars().take(500).collect::<String>();
                let failed = sqlx::query(
                    "UPDATE runs SET status = 'failed', error = $3, failed_stage = $4, \
                     rows_read = GREATEST(rows_read, $5), rows_rejected = $6, finished_at = now(), \
                     retryable = $7 \
                     WHERE id = $1 AND tenant_id = $2 AND status NOT IN ('committed', 'failed') \
                     RETURNING pipeline_id, attempt, kind",
                )
                .bind(run_id)
                .bind(&tenant)
                .bind(&reason)
                .bind(&e.stage)
                .bind(e.rows_read)
                .bind(e.rows_rejected)
                .bind(e.retryable)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(row) = failed.filter(|r| {
                    // A failed trial only tells the agents their fix did not
                    // hold; it is not a pipeline failure.
                    r.try_get::<String, _>("kind").is_ok_and(|k| k != "trial")
                }) {
                    let pipeline_id: Uuid = row.try_get("pipeline_id")?;
                    let attempt: i32 = row.try_get("attempt")?;
                    on_run_failed(
                        &mut tx,
                        &tenant,
                        run_id,
                        pipeline_id,
                        attempt,
                        &e.stage,
                        &reason,
                        e.retryable,
                    )
                    .await?;
                }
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

/// Raises the failure alert and, when the failure may pass on its own and
/// the pipeline has retries left, sets when the retry starts.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn on_run_failed(
    tx: &mut Transaction<'_, Postgres>,
    tenant: &str,
    run_id: Uuid,
    pipeline_id: Uuid,
    attempt: i32,
    stage: &str,
    reason: &str,
    retryable: bool,
) -> sqlx::Result<()> {
    let mut message = format!("run {run_id} failed in {stage}: {reason}");
    if retryable {
        let limits = sqlx::query(
            "SELECT max_retries, retry_delay_secs FROM pipelines WHERE id = $1 AND tenant_id = $2",
        )
        .bind(pipeline_id)
        .bind(tenant)
        .fetch_optional(&mut **tx)
        .await?;
        if let Some(limits) = limits {
            let max_retries: i32 = limits.try_get("max_retries")?;
            let delay: i32 = limits.try_get("retry_delay_secs")?;
            // attempt 1 is the first run, so max_retries 2 allows tries 2 and 3.
            if attempt <= max_retries {
                let wait = retry_wait(delay, attempt);
                let at: chrono::DateTime<chrono::Utc> = sqlx::query_scalar(
                    "UPDATE runs SET retry_at = now() + make_interval(secs => $2) \
                     WHERE id = $1 RETURNING retry_at",
                )
                .bind(run_id)
                .bind(wait.num_seconds() as f64)
                .fetch_one(&mut **tx)
                .await?;
                message.push_str(&format!(
                    "; try {} starts at {}",
                    attempt + 1,
                    at.to_rfc3339()
                ));
            }
        }
    }
    alerts::raise(
        tx,
        tenant,
        alerts::kinds::RUN_FAILED,
        &message,
        Some(run_id),
        Some(pipeline_id),
    )
    .await
}

/// Whether a committed run rejected enough rows to raise an alert.
pub(crate) fn high_reject_rate(read: i64, rejected: i64, threshold: f64) -> bool {
    rejected > 0 && read > 0 && threshold <= 1.0 && (rejected as f64 / read as f64) >= threshold
}

#[cfg(test)]
mod tests {
    #[test]
    fn reject_rates() {
        assert!(super::high_reject_rate(100, 10, 0.1));
        assert!(!super::high_reject_rate(100, 9, 0.1));
        assert!(!super::high_reject_rate(100, 0, 0.0));
        assert!(!super::high_reject_rate(100, 100, 1.5));
    }

    #[test]
    fn stage_names() {
        assert_eq!(super::stage_of("batch.staged.acme"), "batch.staged");
        assert_eq!(super::stage_of("run.failed.default"), "run.failed");
    }
}

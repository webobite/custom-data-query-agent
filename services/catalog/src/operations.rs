//! Consumers for dead letters and rollback results.

use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler, dead_letter_headers as h};
use cdq_outbox::events::read_envelope;
use prost::Message;
use sqlx::{PgPool, Row};
use uuid::Uuid;

use crate::alerts;

/// Consumer name for dead letters.
pub const DEAD_LETTERS: &str = "catalog-dead-letters";
/// Consumer name for rollback results.
pub const ROLLBACKS: &str = "catalog-rollbacks";

/// Consumers whose events are a run's own stages: a dead letter from one of
/// them means the run cannot finish.
const RUN_STAGES: [&str; 3] = ["ingest", "quality", "lakewriter"];

/// Any pipeline event's run id, which is field 2 in every one of them.
#[derive(Clone, PartialEq, prost::Message)]
struct RunRef {
    #[prost(string, tag = "2")]
    run_id: String,
}

/// Records each dead letter, marks its run failed when the run can no longer
/// finish, and raises an alert.
pub struct DeadLetterHandler {
    pool: PgPool,
}

impl DeadLetterHandler {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

/// What a dead letter says about itself, from its headers (or its subject
/// when a header is missing).
#[derive(Debug, PartialEq)]
pub struct DeadLetterInfo {
    pub consumer: String,
    pub subject: String,
    pub error: String,
    pub deliveries: i32,
    pub stream_sequence: i64,
}

pub fn read_dead_letter(delivery: &Delivery) -> anyhow::Result<DeadLetterInfo> {
    let rest = delivery
        .subject
        .strip_prefix(&format!("{}.", cdq_outbox::nats::DEAD_LETTER_PREFIX))
        .ok_or_else(|| anyhow::anyhow!("not a dead-letter subject"))?;
    let (consumer_from_subject, subject_from_subject) = rest
        .split_once('.')
        .ok_or_else(|| anyhow::anyhow!("dead-letter subject has no original subject"))?;
    let consumer = delivery
        .header(h::CONSUMER)
        .unwrap_or(consumer_from_subject)
        .chars()
        .take(100)
        .collect();
    let subject = delivery
        .header(h::SUBJECT)
        .unwrap_or(subject_from_subject)
        .chars()
        .take(300)
        .collect();
    Ok(DeadLetterInfo {
        consumer,
        subject,
        error: delivery
            .header(h::ERROR)
            .unwrap_or("")
            .chars()
            .take(500)
            .collect(),
        deliveries: delivery
            .header(h::DELIVERIES)
            .and_then(|d| d.parse().ok())
            .unwrap_or(0),
        stream_sequence: delivery
            .header(h::STREAM_SEQUENCE)
            .and_then(|d| d.parse().ok())
            .unwrap_or(0),
    })
}

#[async_trait::async_trait]
impl Handler for DeadLetterHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let info = read_dead_letter(delivery)?;
        let Some(tenant) = cdq_outbox::tenant_of_subject(&info.subject)
            .filter(|t| cdq_common::tenancy::is_valid_tenant_id(t))
            .map(str::to_owned)
        else {
            tracing::warn!(subject = %info.subject, "dead letter without a tenant; dropped");
            return Ok(());
        };
        let run_id = if info.subject.starts_with("run.") || info.subject.starts_with("batch.") {
            RunRef::decode(delivery.payload.as_ref())
                .ok()
                .and_then(|r| Uuid::parse_str(&r.run_id).ok())
        } else {
            None
        };
        // The same stream position always gets the same id.
        let id = Uuid::new_v5(
            &Uuid::NAMESPACE_OID,
            format!(
                "{}:{}:{}",
                info.consumer, info.subject, info.stream_sequence
            )
            .as_bytes(),
        );
        let mut tx = self.pool.begin().await?;
        let inserted = sqlx::query(
            "INSERT INTO dead_letters (id, tenant_id, subject, consumer, stream_sequence, run_id, \
             deliveries, error) VALUES ($1, $2, $3, $4, $5, $6, $7, $8) \
             ON CONFLICT DO NOTHING",
        )
        .bind(id)
        .bind(&tenant)
        .bind(&info.subject)
        .bind(&info.consumer)
        .bind(info.stream_sequence)
        .bind(run_id)
        .bind(info.deliveries)
        .bind(&info.error)
        .execute(&mut *tx)
        .await?
        .rows_affected();
        if inserted == 0 {
            return Ok(());
        }
        metrics::counter!("cdq_dead_letters_total", "consumer" => info.consumer.clone())
            .increment(1);

        let mut pipeline_id = None;
        if let Some(run_id) = run_id {
            if RUN_STAGES.contains(&info.consumer.as_str()) {
                // Normally the stage already sent run.failed; this covers
                // the case where even that could not be recorded.
                let failed = sqlx::query(
                    "UPDATE runs SET status = 'failed', failed_stage = $3, finished_at = now(), \
                     error = COALESCE(error, 'an event for this run failed every delivery') \
                     WHERE id = $1 AND tenant_id = $2 AND status NOT IN ('committed', 'failed') \
                     RETURNING pipeline_id",
                )
                .bind(run_id)
                .bind(&tenant)
                .bind(&info.consumer)
                .fetch_optional(&mut *tx)
                .await?;
                if let Some(row) = failed {
                    pipeline_id = Some(row.try_get::<Uuid, _>("pipeline_id")?);
                }
            }
            if pipeline_id.is_none() {
                pipeline_id = sqlx::query_scalar(
                    "SELECT pipeline_id FROM runs WHERE id = $1 AND tenant_id = $2",
                )
                .bind(run_id)
                .bind(&tenant)
                .fetch_optional(&mut *tx)
                .await?;
            }
        }
        let message = format!(
            "{} could not handle {} after {} deliveries: {}",
            info.consumer, info.subject, info.deliveries, info.error
        );
        // Alerts are one per kind and run; a dead letter with no run gets
        // its own alert each time.
        alerts::raise(
            &mut tx,
            &tenant,
            alerts::kinds::DEAD_LETTER,
            &message,
            run_id,
            pipeline_id,
        )
        .await?;
        tx.commit().await?;
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        tracing::error!(subject = %delivery.subject, error = %format!("{error:#}"), "could not record a dead letter; it stays in the dead-letter stream");
        Ok(())
    }
}

/// Updates rollback records from the lake writer's `table.rolled_back`
/// events.
pub struct RollbackResultHandler {
    pool: PgPool,
}

impl RollbackResultHandler {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl Handler for RollbackResultHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let e = ev::RollbackFinished::decode(delivery.payload.as_ref())?;
        let (id, tenant, _) = read_envelope(e.envelope.as_ref())?;
        let rollback_id = Uuid::parse_str(&e.rollback_id)?;
        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, ROLLBACKS, id).await? {
            return Ok(());
        }
        let reason = e.reason.chars().take(500).collect::<String>();
        let updated = sqlx::query(
            "UPDATE rollbacks SET status = $3, finished_at = now(), new_snapshot_id = $4, \
             rows = $5, error = $6 WHERE id = $1 AND tenant_id = $2 AND status = 'requested' \
             RETURNING snapshot_id",
        )
        .bind(rollback_id)
        .bind(&tenant)
        .bind(if e.ok { "done" } else { "failed" })
        .bind(e.ok.then_some(e.new_snapshot_id))
        .bind(e.rows)
        .bind((!e.ok).then_some(reason.as_str()))
        .fetch_optional(&mut *tx)
        .await?;
        if let (Some(row), false) = (updated, e.ok) {
            let snapshot_id: i64 = row.try_get("snapshot_id")?;
            alerts::raise(
                &mut tx,
                &tenant,
                alerts::kinds::ROLLBACK_FAILED,
                &format!(
                    "rollback {rollback_id} of {} to snapshot {} failed: {reason}",
                    e.table, snapshot_id
                ),
                None,
                None,
            )
            .await?;
        }
        tx.commit().await?;
        tracing::info!(%rollback_id, ok = e.ok, %tenant, "rollback finished");
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        tracing::error!(subject = %delivery.subject, error = %format!("{error:#}"), "could not record a rollback result");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dead_letters_read_their_headers_or_subject() {
        let d = Delivery {
            subject: "dlq.ingest.run.requested.acme".into(),
            headers: vec![
                (h::ERROR.into(), "source unreachable".into()),
                (h::DELIVERIES.into(), "5".into()),
                (h::STREAM_SEQUENCE.into(), "42".into()),
            ],
            ..Delivery::default()
        };
        let info = read_dead_letter(&d).unwrap();
        assert_eq!(info.consumer, "ingest");
        assert_eq!(info.subject, "run.requested.acme");
        assert_eq!(info.deliveries, 5);
        assert_eq!(info.stream_sequence, 42);
        assert!(
            read_dead_letter(&Delivery {
                subject: "run.requested.acme".into(),
                ..Delivery::default()
            })
            .is_err()
        );
    }

    #[test]
    fn run_ids_come_from_field_two() {
        let e = ev::BatchStaged {
            run_id: "0193e5a0-0000-7000-8000-000000000001".into(),
            ..Default::default()
        };
        let r = RunRef::decode(e.encode_to_vec().as_slice()).unwrap();
        assert_eq!(r.run_id, e.run_id);
    }
}

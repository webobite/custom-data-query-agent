//! The outbox pattern, so a change and the event that announces it are never
//! split.
//!
//! A service writes its change and an outbox row in one Postgres transaction
//! ([`enqueue`]). A [`Relay`] task reads unsent rows and publishes them to NATS
//! JetStream with the row id as the `Nats-Msg-Id` header, then marks them
//! sent. If the process stops after publishing but before marking, the row is
//! sent again, and JetStream drops the repeat inside its duplicate window.
//! Consumers record each event id in `processed_events`
//! ([`try_mark_processed`]), so a repeat that arrives later changes nothing.
//!
//! Each service keeps its own `outbox` and `processed_events` tables in its
//! own schema. The DDL is in [`OUTBOX_DDL_DOC`] and in each service's first
//! migration.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod consumer;
pub mod events;
pub mod nats;
mod relay;

pub use relay::{Relay, RelaySettings};

use sqlx::{Postgres, Transaction};
use uuid::Uuid;

/// The tables every service's first migration creates. Kept here as the
/// reference copy; sqlx migrations must be plain files, so each service
/// repeats it.
pub const OUTBOX_DDL_DOC: &str = r#"
CREATE TABLE outbox (
    id           uuid PRIMARY KEY,
    subject      text NOT NULL,
    payload      bytea NOT NULL,
    trace_id     text,
    created_at   timestamptz NOT NULL DEFAULT now(),
    published_at timestamptz,
    attempts     integer NOT NULL DEFAULT 0,
    last_error   text
);
CREATE INDEX outbox_unpublished ON outbox (created_at) WHERE published_at IS NULL;

CREATE TABLE processed_events (
    consumer     text NOT NULL,
    event_id     uuid NOT NULL,
    processed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (consumer, event_id)
);
"#;

/// Adds an event to the outbox inside the caller's transaction. The event id
/// becomes the outbox row id and the `Nats-Msg-Id` header.
pub async fn enqueue(
    tx: &mut Transaction<'_, Postgres>,
    event_id: Uuid,
    subject: &str,
    payload: &[u8],
    trace_id: Option<&str>,
) -> sqlx::Result<()> {
    sqlx::query("INSERT INTO outbox (id, subject, payload, trace_id) VALUES ($1, $2, $3, $4)")
        .bind(event_id)
        .bind(subject)
        .bind(payload)
        .bind(trace_id)
        .execute(&mut **tx)
        .await?;
    Ok(())
}

/// Records that `consumer` handled `event_id`, inside the caller's
/// transaction. Returns `false` when it was already handled, in which case the
/// caller should skip the work and acknowledge the message.
pub async fn try_mark_processed(
    tx: &mut Transaction<'_, Postgres>,
    consumer: &str,
    event_id: Uuid,
) -> sqlx::Result<bool> {
    let inserted = sqlx::query(
        "INSERT INTO processed_events (consumer, event_id) VALUES ($1, $2) ON CONFLICT DO NOTHING",
    )
    .bind(consumer)
    .bind(event_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    Ok(inserted == 1)
}

/// Returns `true` when `consumer` already handled `event_id`. A quick check
/// before doing expensive work; the authoritative check is
/// [`try_mark_processed`] inside the transaction that commits the work.
pub async fn already_processed(
    pool: &sqlx::PgPool,
    consumer: &str,
    event_id: Uuid,
) -> sqlx::Result<bool> {
    let found: Option<i32> =
        sqlx::query_scalar("SELECT 1 FROM processed_events WHERE consumer = $1 AND event_id = $2")
            .bind(consumer)
            .bind(event_id)
            .fetch_optional(pool)
            .await?;
    Ok(found.is_some())
}

/// Subject stages used between services.
pub mod stages {
    pub const RUN_REQUESTED: &str = "run.requested";
    pub const RUN_FAILED: &str = "run.failed";
    pub const BATCH_STAGED: &str = "batch.staged";
    pub const BATCH_PASSED: &str = "batch.passed";
    pub const BATCH_COMMITTED: &str = "batch.committed";
    /// Asks the lake writer to put a table back to an earlier snapshot.
    pub const TABLE_ROLLBACK: &str = "table.rollback";
    /// The lake writer's answer to a rollback.
    pub const TABLE_ROLLED_BACK: &str = "table.rolled_back";
    /// A batch passed but rejected many rows (Phase 4).
    pub const CHECKS_DEGRADED: &str = "checks.degraded";
    /// The repair agents propose a fix that passed its trial run.
    pub const FIX_PROPOSED: &str = "fix.proposed";
    /// A fix was approved; the catalog applies it as a new pipeline version.
    pub const FIX_APPROVED: &str = "fix.approved";
    /// What the catalog did with an approved fix.
    pub const FIX_APPLIED: &str = "fix.applied";
}

/// The tenant at the end of an event subject (`<stage>.<tenant>`).
pub fn tenant_of_subject(subject: &str) -> Option<&str> {
    let tenant = subject.rsplit('.').next()?;
    cdq_common::tenancy::is_valid_tenant_id(tenant).then_some(tenant)
}

/// Builds a subject such as `run.requested.<tenant>`.
pub fn subject(stage: &str, tenant_id: &str) -> String {
    format!("{stage}.{tenant_id}")
}

#[cfg(test)]
mod tests {
    #[test]
    fn subject_names_stage_and_tenant() {
        assert_eq!(
            super::subject("run.requested", "acme"),
            "run.requested.acme"
        );
        assert_eq!(super::tenant_of_subject("batch.staged.acme"), Some("acme"));
        assert_eq!(
            super::tenant_of_subject("dlq.ingest.run.requested.acme"),
            Some("acme")
        );
        assert_eq!(super::tenant_of_subject("batch.staged.Bad!"), None);
    }
}

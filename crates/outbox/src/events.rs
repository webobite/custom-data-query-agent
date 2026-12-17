//! Helpers for building and sending pipeline events.

use cdq_contracts::events::v1 as ev;
use chrono::Utc;
use prost::Message;
use sqlx::{Postgres, Transaction};

use crate::consumer::event_id_for;

/// Version of every event shape. Phase 2 only added fields, which older
/// readers skip, so the version is unchanged.
pub const EVENT_VERSION: u32 = 1;

/// Builds an envelope for the event of `stage` in `run_id`, with the stable
/// id from [`event_id_for`].
pub fn envelope(tenant_id: &str, trace_id: &str, run_id: &str, stage: &str) -> ev::Envelope {
    let now = Utc::now();
    ev::Envelope {
        event_id: event_id_for(run_id, stage).to_string(),
        schema_version: EVENT_VERSION,
        tenant_id: tenant_id.to_string(),
        trace_id: trace_id.to_string(),
        occurred_at: Some(prost_types::Timestamp {
            seconds: now.timestamp(),
            nanos: i32::try_from(now.timestamp_subsec_nanos()).unwrap_or(0),
        }),
    }
}

/// Adds `event` to the outbox as `<stage>.<tenant>`, using the envelope's id.
pub async fn enqueue_event<M: Message>(
    tx: &mut Transaction<'_, Postgres>,
    envelope: &ev::Envelope,
    stage: &str,
    event: &M,
) -> anyhow::Result<()> {
    let id = uuid::Uuid::parse_str(&envelope.event_id)?;
    let trace = (!envelope.trace_id.is_empty()).then_some(envelope.trace_id.as_str());
    crate::enqueue(
        tx,
        id,
        &crate::subject(stage, &envelope.tenant_id),
        &event.encode_to_vec(),
        trace,
    )
    .await?;
    Ok(())
}

/// Checks an incoming envelope and returns its id and tenant.
pub fn read_envelope(
    envelope: Option<&ev::Envelope>,
) -> anyhow::Result<(uuid::Uuid, String, String)> {
    let env = envelope.ok_or_else(|| anyhow::anyhow!("event has no envelope"))?;
    let id = uuid::Uuid::parse_str(&env.event_id)
        .map_err(|_| anyhow::anyhow!("event id is not a uuid"))?;
    anyhow::ensure!(
        cdq_common::tenancy::is_valid_tenant_id(&env.tenant_id),
        "event has an invalid tenant id"
    );
    Ok((id, env.tenant_id.clone(), env.trace_id.clone()))
}

/// Builds a `RunFailed` event and adds it to the outbox.
#[allow(clippy::too_many_arguments)]
pub async fn enqueue_run_failed(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    trace_id: &str,
    run_id: &str,
    pipeline_id: &str,
    stage: &str,
    reason: &str,
    rows_read: i64,
    rows_rejected: i64,
    retryable: bool,
) -> anyhow::Result<()> {
    // One failure event per run, whichever stage fails it.
    let envelope = envelope(tenant_id, trace_id, run_id, "failed");
    let event = ev::RunFailed {
        envelope: Some(envelope.clone()),
        run_id: run_id.to_string(),
        pipeline_id: pipeline_id.to_string(),
        stage: stage.to_string(),
        reason: reason.chars().take(500).collect(),
        rows_read,
        rows_rejected,
        retryable,
    };
    enqueue_event(tx, &envelope, crate::stages::RUN_FAILED, &event).await
}

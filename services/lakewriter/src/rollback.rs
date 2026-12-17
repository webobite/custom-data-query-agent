//! Table rollbacks: hears `table.rollback.<tenant>`, puts the table back to
//! the requested snapshot in one DuckLake commit and announces
//! `table.rolled_back.<tenant>` with how it went.
//!
//! The catalog checks, before asking, that the snapshot was made by one of
//! the tenant's own runs of that table. The rollback only ever touches the
//! tenant's own schema in the lake.

use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler};
use cdq_outbox::events::{enqueue_event, envelope, read_envelope};
use cdq_outbox::stages;
use prost::Message;
use sqlx::PgPool;

use crate::lake::{self, LakeConfig, RollbackRefused};

/// Durable consumer name for rollbacks.
pub const CONSUMER: &str = "lakewriter-rollbacks";

pub struct RollbackHandler {
    pool: PgPool,
    lake: LakeConfig,
}

impl RollbackHandler {
    pub fn new(pool: PgPool, lake: LakeConfig) -> Self {
        Self { pool, lake }
    }

    async fn finish(
        &self,
        event_id: uuid::Uuid,
        tenant: &str,
        trace: &str,
        event: &ev::RollbackRequested,
        outcome: Result<lake::RollbackResult, String>,
    ) -> anyhow::Result<()> {
        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, CONSUMER, event_id).await? {
            return Ok(());
        }
        let env = envelope(tenant, trace, &event.rollback_id, "rolled_back");
        let (ok, new_snapshot_id, rows, reason) = match &outcome {
            Ok(r) => (true, r.snapshot_id, r.rows, String::new()),
            Err(reason) => (false, 0, 0, reason.clone()),
        };
        let out = ev::RollbackFinished {
            envelope: Some(env.clone()),
            rollback_id: event.rollback_id.clone(),
            table: event.table.clone(),
            ok,
            new_snapshot_id,
            rows,
            reason,
        };
        enqueue_event(&mut tx, &env, stages::TABLE_ROLLED_BACK, &out).await?;
        tx.commit().await?;
        metrics::counter!("cdq_rollbacks_total", "outcome" => if ok { "done" } else { "failed" })
            .increment(1);
        tracing::info!(rollback_id = %event.rollback_id, table = %event.table, ok, new_snapshot_id, "rollback finished");
        Ok(())
    }
}

#[async_trait::async_trait]
impl Handler for RollbackHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::RollbackRequested::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        if cdq_outbox::already_processed(&self.pool, CONSUMER, event_id).await? {
            return Ok(());
        }
        if !cdq_common::pipeline::is_valid_ident(&event.table)
            || uuid::Uuid::parse_str(&event.rollback_id).is_err()
        {
            return self
                .finish(
                    event_id,
                    &tenant,
                    &trace,
                    &event,
                    Err("the rollback request is not valid".into()),
                )
                .await;
        }
        let lake = self.lake.clone();
        let (t, table, snapshot, id) = (
            tenant.clone(),
            event.table.clone(),
            event.snapshot_id,
            event.rollback_id.clone(),
        );
        let result =
            tokio::task::spawn_blocking(move || lake::rollback(&lake, &t, &table, snapshot, &id))
                .await?;
        match result {
            Ok(done) => {
                self.finish(event_id, &tenant, &trace, &event, Ok(done))
                    .await
            }
            // A snapshot or table that is not there will not appear on a
            // retry: report it now.
            Err(err) if err.downcast_ref::<RollbackRefused>().is_some() => {
                self.finish(event_id, &tenant, &trace, &event, Err(err.to_string()))
                    .await
            }
            Err(err) => Err(err),
        }
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        let event = ev::RollbackRequested::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        tracing::error!(rollback_id = %event.rollback_id, error = %format!("{error:#}"), "rollback failed every try");
        self.finish(
            event_id,
            &tenant,
            &trace,
            &event,
            Err(format!(
                "the lake could not be changed after {} tries",
                delivery.attempt
            )),
        )
        .await
    }
}

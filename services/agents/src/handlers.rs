//! The events the agents hear: failed runs, finished trials, degraded
//! checks and applied fixes. Each handler is safe to run twice for the same
//! event: the incident's stored state decides what happens.

use std::sync::Arc;

use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler};
use cdq_outbox::events::read_envelope;
use prost::Message;

use crate::engine::{Engine, TrialMatch, tool_error};
use crate::logic::worth_an_incident;

pub const FAILURES: &str = "agents-failures";
pub const COMMITS: &str = "agents-commits";
pub const DEGRADED: &str = "agents-degraded";
pub const APPLIED: &str = "agents-applied";

/// `run.failed.>`: a trial that failed, or a run that needs an incident.
pub struct RunFailedHandler(pub Arc<Engine>);

#[async_trait::async_trait]
impl Handler for RunFailedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::RunFailed::decode(delivery.payload.as_ref())?;
        let (_, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        let engine = &self.0;
        if !engine.serves(&tenant) {
            return Ok(());
        }
        if engine.trial_finished(&tenant, &event.run_id).await? == TrialMatch::Handled {
            return Ok(());
        }
        let run = match engine.tools_run(&event.run_id).await {
            Ok(run) => run,
            Err(crate::tools::ToolError::NotFound) => return Ok(()),
            Err(e) => return Err(tool_error(e)),
        };
        if run.kind == "trial" {
            if engine.started(&run) {
                // Ours, but the incident has not recorded it yet: try again.
                anyhow::bail!("trial {} is not linked to an incident yet", event.run_id);
            }
            return Ok(());
        }
        if !worth_an_incident(event.retryable, &event.reason) {
            return Ok(());
        }
        engine
            .open(
                &tenant,
                &trace,
                "run.failed",
                &event.run_id,
                &event.pipeline_id,
            )
            .await?;
        Ok(())
    }

    async fn give_up(&self, _: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        tracing::error!(%error, "gave up on a failed-run event");
        Ok(())
    }
}

/// `batch.committed.>`: only trial commits matter here.
pub struct CommittedHandler(pub Arc<Engine>);

#[async_trait::async_trait]
impl Handler for CommittedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::BatchCommitted::decode(delivery.payload.as_ref())?;
        if !event.trial {
            return Ok(());
        }
        let (_, tenant, _) = read_envelope(event.envelope.as_ref())?;
        let engine = &self.0;
        if !engine.serves(&tenant) {
            return Ok(());
        }
        if engine.trial_finished(&tenant, &event.run_id).await? == TrialMatch::Handled {
            return Ok(());
        }
        match engine.tools_run(&event.run_id).await {
            Ok(run) if engine.started(&run) => {
                anyhow::bail!("trial {} is not linked to an incident yet", event.run_id)
            }
            Ok(_) | Err(crate::tools::ToolError::NotFound) => Ok(()),
            Err(e) => Err(tool_error(e)),
        }
    }

    async fn give_up(&self, _: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        tracing::error!(%error, "gave up on a trial commit event");
        Ok(())
    }
}

/// `checks.degraded.>`: a committed run that rejected a large share of rows.
pub struct DegradedHandler(pub Arc<Engine>);

#[async_trait::async_trait]
impl Handler for DegradedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::ChecksDegraded::decode(delivery.payload.as_ref())?;
        let (_, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        self.0
            .open(
                &tenant,
                &trace,
                "checks.degraded",
                &event.run_id,
                &event.pipeline_id,
            )
            .await?;
        Ok(())
    }

    async fn give_up(&self, _: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        tracing::error!(%error, "gave up on a degraded-checks event");
        Ok(())
    }
}

/// `fix.applied.>`: what the catalog did with an approved fix.
pub struct AppliedHandler(pub Arc<Engine>);

#[async_trait::async_trait]
impl Handler for AppliedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::FixApplied::decode(delivery.payload.as_ref())?;
        let (_, tenant, _) = read_envelope(event.envelope.as_ref())?;
        self.0.fix_applied(&tenant, &event).await
    }

    async fn give_up(&self, _: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        tracing::error!(%error, "gave up on a fix-applied event");
        Ok(())
    }
}

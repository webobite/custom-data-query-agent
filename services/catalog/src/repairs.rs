//! Phase 4: trial runs, pipeline config versions and approved fixes.
//!
//! A repair agent never changes a pipeline itself. It asks for a trial run:
//! the pipeline read again with a proposed config change, checked as usual
//! and written into a private copy of the table at the last good run's
//! snapshot. A trial never moves the cursor, raises no alerts and is never
//! retried. Once a person approves a fix (`fix.approved`), the catalog
//! applies it here as a new pipeline config version, records the version
//! and, when asked, starts a `repair` run; it announces the outcome with
//! `fix.applied`. A fix proposed against an older version than the
//! pipeline's current one is refused, since the pipeline changed under it.

use cdq_common::pipeline::{Contract, parse_column_map};
use cdq_contracts::catalog::v1 as pb;
use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler};
use cdq_outbox::events::{enqueue_event, envelope, read_envelope};
use cdq_outbox::stages;
use chrono::{DateTime, Utc};
use prost::Message;
use sqlx::{PgPool, Postgres, Row, Transaction};
use tonic::Status;
use uuid::Uuid;

use crate::runs::{ConfigChange, RunOptions, TrialOptions, start_run};
use crate::util::{db_error, timestamp};

/// Consumer name for approved fixes.
pub const FIXES: &str = "catalog-fixes";
/// Largest config change accepted, in bytes of JSON.
const MAX_CHANGE_BYTES: usize = 80 * 1024;

/// Checks a proposed config change the same way a new pipeline's config is
/// checked. A missing `max_reject_fraction` keeps `current_max`.
pub fn validate_change(
    change: &ev::PipelineConfigChange,
    current_max: f64,
    primary_key: &[String],
) -> Result<ConfigChange, String> {
    let size = change.columns_json.len() + change.checks_json.len() + change.column_map_json.len();
    if size > MAX_CHANGE_BYTES {
        return Err("the config change is too large".into());
    }
    let max = change.max_reject_fraction.unwrap_or(current_max);
    let contract =
        Contract::from_parts(&change.columns_json, &change.checks_json, max, primary_key)?;
    let map = parse_column_map(&change.column_map_json)?;
    Ok(ConfigChange {
        columns: serde_json::to_value(&contract.columns).map_err(|e| e.to_string())?,
        checks: serde_json::to_value(&contract.checks).map_err(|e| e.to_string())?,
        max_reject_fraction: max,
        column_map: serde_json::to_value(&map).map_err(|e| e.to_string())?,
    })
}

/// Records version `version` of a pipeline's config.
#[allow(clippy::too_many_arguments)]
pub async fn record_version(
    tx: &mut Transaction<'_, Postgres>,
    tenant: &str,
    pipeline_id: Uuid,
    version: i32,
    config: &serde_json::Value,
    changed_by: &str,
    reason: &str,
    incident_id: Option<Uuid>,
) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO pipeline_versions (pipeline_id, tenant_id, version, config, changed_by, \
         reason, incident_id) VALUES ($1,$2,$3,$4,$5,$6,$7) ON CONFLICT DO NOTHING",
    )
    .bind(pipeline_id)
    .bind(tenant)
    .bind(version)
    .bind(config)
    .bind(changed_by.chars().take(200).collect::<String>())
    .bind(reason.chars().take(500).collect::<String>())
    .bind(incident_id)
    .execute(&mut **tx)
    .await?;
    Ok(())
}

/// Starts a trial of `change` for failed (or degraded) run `base_run_id`.
pub async fn request_trial(
    pool: &PgPool,
    tenant: &str,
    requested_by: &str,
    trace_id: Option<&str>,
    pipeline_id: Uuid,
    base_run_id: Uuid,
    change: &ev::PipelineConfigChange,
) -> Result<pb::Run, Status> {
    let mut tx = pool.begin().await.map_err(db_error)?;
    let pipeline = sqlx::query(
        "SELECT primary_key, max_reject_fraction FROM pipelines WHERE id = $1 AND tenant_id = $2",
    )
    .bind(pipeline_id)
    .bind(tenant)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    .ok_or_else(|| Status::not_found("pipeline not found"))?;
    let primary_key: Vec<String> = pipeline.try_get("primary_key").map_err(db_error)?;
    let current_max: f64 = pipeline.try_get("max_reject_fraction").map_err(db_error)?;
    let change = validate_change(change, current_max, &primary_key)
        .map_err(|e| Status::invalid_argument(format!("the proposed config is not valid: {e}")))?;

    let base = sqlx::query(
        "SELECT status, kind, cursor_start, backfill_from, backfill_to FROM runs \
         WHERE id = $1 AND tenant_id = $2 AND pipeline_id = $3",
    )
    .bind(base_run_id)
    .bind(tenant)
    .bind(pipeline_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    .ok_or_else(|| Status::not_found("that run is not one of this pipeline's runs"))?;
    let status: String = base.try_get("status").map_err(db_error)?;
    let kind: String = base.try_get("kind").map_err(db_error)?;
    if kind == "trial" {
        return Err(Status::failed_precondition(
            "a trial cannot be the base of another trial",
        ));
    }
    if status != "failed" && status != "committed" {
        return Err(Status::failed_precondition(
            "only a failed or committed run can be repaired",
        ));
    }
    let running: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM runs WHERE tenant_id = $1 AND pipeline_id = $2 AND kind = 'trial' \
         AND status NOT IN ('committed', 'failed')",
    )
    .bind(tenant)
    .bind(pipeline_id)
    .fetch_one(&mut *tx)
    .await
    .map_err(db_error)?;
    if running >= 3 {
        return Err(Status::resource_exhausted(
            "three trials of this pipeline are already running",
        ));
    }
    // The copy starts from the pipeline's last good live run.
    let base_snapshot: Option<i64> = sqlx::query_scalar(
        "SELECT snapshot_id FROM runs WHERE tenant_id = $1 AND pipeline_id = $2 \
         AND status = 'committed' AND kind <> 'trial' AND snapshot_id IS NOT NULL \
         AND snapshot_id > 0 ORDER BY finished_at DESC NULLS LAST LIMIT 1",
    )
    .bind(tenant)
    .bind(pipeline_id)
    .fetch_optional(&mut *tx)
    .await
    .map_err(db_error)?
    .flatten();
    let options = RunOptions {
        kind: "trial",
        attempt: 1,
        backfill_from: base.try_get("backfill_from").map_err(db_error)?,
        backfill_to: base.try_get("backfill_to").map_err(db_error)?,
        trial: Some(TrialOptions {
            change,
            cursor_start: base.try_get("cursor_start").map_err(db_error)?,
            base_snapshot: base_snapshot.unwrap_or(0),
        }),
        ..RunOptions::default()
    };
    let run = start_run(
        &mut tx,
        tenant,
        pipeline_id,
        requested_by,
        trace_id,
        &options,
    )
    .await?;
    tx.commit().await.map_err(db_error)?;
    metrics::counter!("cdq_trials_started_total").increment(1);
    Ok(run)
}

/// Every config version of a pipeline, newest first.
pub async fn list_versions(
    pool: &PgPool,
    tenant: &str,
    pipeline_id: Uuid,
) -> Result<Vec<pb::PipelineVersion>, Status> {
    let rows = sqlx::query(
        "SELECT version, config, changed_by, reason, incident_id, created_at \
         FROM pipeline_versions WHERE tenant_id = $1 AND pipeline_id = $2 \
         ORDER BY version DESC LIMIT 200",
    )
    .bind(tenant)
    .bind(pipeline_id)
    .fetch_all(pool)
    .await
    .map_err(db_error)?;
    rows.iter()
        .map(|r| {
            let config: serde_json::Value = r.try_get("config")?;
            let incident: Option<Uuid> = r.try_get("incident_id")?;
            let at: DateTime<Utc> = r.try_get("created_at")?;
            Ok(pb::PipelineVersion {
                version: r.try_get("version")?,
                config_json: config.to_string(),
                changed_by: r.try_get("changed_by")?,
                reason: r.try_get("reason")?,
                incident_id: incident.map(|i| i.to_string()),
                created_at: Some(timestamp(at)),
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(db_error)
}

/// What applying an approved fix came to.
#[derive(Debug, Clone, PartialEq)]
pub struct FixOutcome {
    pub ok: bool,
    pub new_version: i32,
    pub run_id: Option<Uuid>,
    pub reason: String,
}

/// Applies an approved fix inside `tx`: a new config version, and a repair
/// run when asked. Refuses a fix made against an older version.
pub async fn apply_fix(
    tx: &mut Transaction<'_, Postgres>,
    tenant: &str,
    trace: &str,
    event: &ev::FixApproved,
) -> anyhow::Result<FixOutcome> {
    let refuse = |reason: String| FixOutcome {
        ok: false,
        new_version: 0,
        run_id: None,
        reason,
    };
    let Ok(pipeline_id) = Uuid::parse_str(&event.pipeline_id) else {
        return Ok(refuse("the fix names no valid pipeline".into()));
    };
    let incident_id = Uuid::parse_str(&event.incident_id).ok();
    let Some(row) = sqlx::query(
        "SELECT version, primary_key, max_reject_fraction FROM pipelines \
         WHERE id = $1 AND tenant_id = $2 FOR UPDATE",
    )
    .bind(pipeline_id)
    .bind(tenant)
    .fetch_optional(&mut **tx)
    .await?
    else {
        return Ok(refuse("the pipeline no longer exists".into()));
    };
    let version: i32 = row.try_get("version")?;
    if version != event.base_version {
        return Ok(refuse(format!(
            "the pipeline is at version {version} now, not the version {} the fix was made for; \
             nothing was changed",
            event.base_version
        )));
    }
    let primary_key: Vec<String> = row.try_get("primary_key")?;
    let current_max: f64 = row.try_get("max_reject_fraction")?;
    let Some(change) = event.change.as_ref() else {
        return Ok(refuse("the fix carries no config change".into()));
    };
    let change = match validate_change(change, current_max, &primary_key) {
        Ok(c) => c,
        Err(e) => return Ok(refuse(format!("the proposed config is not valid: {e}"))),
    };
    let new_version = version + 1;
    sqlx::query(
        "UPDATE pipelines SET columns = $3, checks = $4, max_reject_fraction = $5, \
         column_map = $6, version = $7 WHERE id = $1 AND tenant_id = $2",
    )
    .bind(pipeline_id)
    .bind(tenant)
    .bind(&change.columns)
    .bind(&change.checks)
    .bind(change.max_reject_fraction)
    .bind(&change.column_map)
    .bind(new_version)
    .execute(&mut **tx)
    .await?;
    let changed_by = if event.approved_by.is_empty() {
        "agents (auto-apply)"
    } else {
        event.approved_by.as_str()
    };
    record_version(
        tx,
        tenant,
        pipeline_id,
        new_version,
        &change.to_json(),
        changed_by,
        &format!("{}: {}", event.fix_kind, event.summary),
        incident_id,
    )
    .await?;
    let run_id = if event.rerun {
        let trace = (!trace.is_empty()).then_some(trace);
        match start_run(
            tx,
            tenant,
            pipeline_id,
            &format!("repair ({changed_by})"),
            trace,
            &RunOptions::repair(),
        )
        .await
        {
            Ok(run) => Uuid::parse_str(&run.id).ok(),
            Err(status) => anyhow::bail!("could not start the repair run: {}", status.message()),
        }
    } else {
        None
    };
    Ok(FixOutcome {
        ok: true,
        new_version,
        run_id,
        reason: String::new(),
    })
}

/// Handles `fix.approved.<tenant>`.
pub struct FixApprovedHandler {
    pool: PgPool,
}

impl FixApprovedHandler {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[async_trait::async_trait]
impl Handler for FixApprovedHandler {
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()> {
        let event = ev::FixApproved::decode(delivery.payload.as_ref())?;
        let (event_id, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        let mut tx = self.pool.begin().await?;
        if !cdq_outbox::try_mark_processed(&mut tx, FIXES, event_id).await? {
            return Ok(());
        }
        let incident_id = Uuid::parse_str(&event.incident_id)?;
        let seen: Option<bool> =
            sqlx::query_scalar("SELECT ok FROM applied_fixes WHERE incident_id = $1")
                .bind(incident_id)
                .fetch_optional(&mut *tx)
                .await?;
        if seen.is_some() {
            tx.commit().await?;
            return Ok(());
        }
        let outcome = apply_fix(&mut tx, &tenant, &trace, &event).await?;
        sqlx::query(
            "INSERT INTO applied_fixes (incident_id, tenant_id, pipeline_id, ok, new_version, \
             run_id, reason) VALUES ($1,$2,$3,$4,$5,$6,$7)",
        )
        .bind(incident_id)
        .bind(&tenant)
        .bind(Uuid::parse_str(&event.pipeline_id).unwrap_or(Uuid::nil()))
        .bind(outcome.ok)
        .bind(outcome.ok.then_some(outcome.new_version))
        .bind(outcome.run_id)
        .bind(&outcome.reason)
        .execute(&mut *tx)
        .await?;
        let env = envelope(&tenant, &trace, &event.incident_id, "applied");
        let out = ev::FixApplied {
            envelope: Some(env.clone()),
            incident_id: event.incident_id.clone(),
            pipeline_id: event.pipeline_id.clone(),
            ok: outcome.ok,
            new_version: outcome.new_version,
            run_id: outcome.run_id.map(|r| r.to_string()).unwrap_or_default(),
            reason: outcome.reason.clone(),
        };
        enqueue_event(&mut tx, &env, stages::FIX_APPLIED, &out).await?;
        tx.commit().await?;
        if outcome.ok {
            tracing::info!(
                incident = %event.incident_id,
                pipeline = %event.pipeline_id,
                version = outcome.new_version,
                "approved fix applied"
            );
        } else {
            tracing::warn!(incident = %event.incident_id, reason = %outcome.reason, "approved fix not applied");
        }
        Ok(())
    }

    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()> {
        let event = ev::FixApproved::decode(delivery.payload.as_ref())?;
        let (_, tenant, trace) = read_envelope(event.envelope.as_ref())?;
        let mut tx = self.pool.begin().await?;
        let env = envelope(&tenant, &trace, &event.incident_id, "applied");
        let out = ev::FixApplied {
            envelope: Some(env.clone()),
            incident_id: event.incident_id.clone(),
            pipeline_id: event.pipeline_id.clone(),
            ok: false,
            new_version: 0,
            run_id: String::new(),
            reason: format!("the catalog could not apply the fix: {error}")
                .chars()
                .take(400)
                .collect(),
        };
        enqueue_event(&mut tx, &env, stages::FIX_APPLIED, &out).await?;
        tx.commit().await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn changes_are_validated() {
        let ok = ev::PipelineConfigChange {
            columns_json: r#"{"id":"bigint","hours":"double"}"#.into(),
            checks_json: r#"[{"check":"not_null","column":"id"}]"#.into(),
            max_reject_fraction: None,
            column_map_json: r#"{"hours_worked":"hours"}"#.into(),
        };
        let c = validate_change(&ok, 0.05, &["id".into()]).unwrap();
        assert_eq!(c.max_reject_fraction, 0.05);
        assert_eq!(c.column_map["hours_worked"], "hours");
        let bad = ev::PipelineConfigChange {
            column_map_json: r#"{"a":"Not Valid"}"#.into(),
            ..ok.clone()
        };
        assert!(validate_change(&bad, 0.0, &["id".into()]).is_err());
        let bad = ev::PipelineConfigChange {
            max_reject_fraction: Some(2.0),
            ..ok
        };
        assert!(validate_change(&bad, 0.0, &["id".into()]).is_err());
    }
}

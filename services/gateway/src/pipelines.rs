//! Request and response shapes for the `/v1` pipeline routes.

use cdq_contracts::catalog::v1 as pb;
use serde::Deserialize;
use serde_json::{Value, json};

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    File,
    S3,
    Postgres,
    Rest,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreateSource {
    pub name: String,
    pub kind: SourceKind,
    #[serde(default)]
    pub settings: serde_json::Map<String, Value>,
}

impl CreateSource {
    pub fn into_proto(self) -> pb::CreateSourceRequest {
        pb::CreateSourceRequest {
            name: self.name,
            kind: match self.kind {
                SourceKind::File => pb::SourceKind::File,
                SourceKind::S3 => pb::SourceKind::S3,
                SourceKind::Postgres => pb::SourceKind::Postgres,
                SourceKind::Rest => pb::SourceKind::Rest,
            } as i32,
            settings_json: Value::Object(self.settings).to_string(),
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WriteMode {
    Append,
    Merge,
    Replace,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CreatePipeline {
    pub name: String,
    pub source_id: String,
    pub target_table: String,
    pub write_mode: WriteMode,
    #[serde(default)]
    pub primary_key: Vec<String>,
    pub cursor_column: Option<String>,
    /// Cron expression in UTC. The catalog starts due runs by itself every
    /// `SCHEDULER_INTERVAL_SECS`; `/v1/schedules/run-due` also starts them.
    pub schedule: Option<String>,
    /// Column name to type: string, bigint, double, boolean, date, timestamp.
    #[serde(default)]
    pub columns: serde_json::Map<String, Value>,
    /// Checks, for example `{"check": "not_null", "column": "id"}`.
    #[serde(default)]
    pub checks: Vec<Value>,
    /// Share of rows (0 to 1) that may be rejected before the batch fails.
    pub max_reject_fraction: Option<f64>,
    /// Automatic retries after the source stayed unreachable (0 to 10,
    /// default 0), and the first wait in seconds (default 300, doubled each
    /// time).
    pub max_retries: Option<i32>,
    pub retry_delay_secs: Option<i32>,
    /// Phase 4: source column to table column, renamed before the checks,
    /// for example `{"Hours Worked": "hours"}`.
    #[serde(default)]
    pub column_map: serde_json::Map<String, Value>,
}

/// The optional body of `POST /v1/pipelines/{id}/runs`.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRun {
    /// Reload a range of cursor values (inclusive) without moving the
    /// pipeline's stored cursor. With no range, reloads everything.
    #[serde(default)]
    pub backfill: bool,
    pub from: Option<String>,
    pub to: Option<String>,
}

/// The body of `POST /v1/tables/{table}/rollback`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartRollback {
    pub snapshot_id: i64,
}

impl CreatePipeline {
    pub fn into_proto(self) -> pb::CreatePipelineRequest {
        pb::CreatePipelineRequest {
            name: self.name,
            source_id: self.source_id,
            target_table: self.target_table,
            write_mode: match self.write_mode {
                WriteMode::Append => pb::WriteMode::Append,
                WriteMode::Merge => pb::WriteMode::Merge,
                WriteMode::Replace => pb::WriteMode::Replace,
            } as i32,
            primary_key: self.primary_key,
            cursor_column: self.cursor_column,
            schedule: self.schedule,
            columns_json: Value::Object(self.columns).to_string(),
            checks_json: Value::Array(self.checks).to_string(),
            max_reject_fraction: self.max_reject_fraction,
            max_retries: self.max_retries,
            retry_delay_secs: self.retry_delay_secs,
            column_map_json: (!self.column_map.is_empty())
                .then(|| Value::Object(self.column_map).to_string()),
        }
    }
}

fn time(ts: Option<&prost_types::Timestamp>) -> Value {
    ts.and_then(|t| {
        chrono::DateTime::from_timestamp(t.seconds, u32::try_from(t.nanos).unwrap_or(0))
    })
    .map_or(Value::Null, |t| Value::String(t.to_rfc3339()))
}

fn kind_name(kind: i32) -> &'static str {
    match pb::SourceKind::try_from(kind).unwrap_or_default() {
        pb::SourceKind::File => "file",
        pb::SourceKind::S3 => "s3",
        pb::SourceKind::Postgres => "postgres",
        pb::SourceKind::Rest => "rest",
        pb::SourceKind::Unspecified => "unspecified",
    }
}

fn mode_name(mode: i32) -> &'static str {
    match pb::WriteMode::try_from(mode).unwrap_or_default() {
        pb::WriteMode::Append => "append",
        pb::WriteMode::Merge => "merge",
        pb::WriteMode::Replace => "replace",
        pb::WriteMode::Unspecified => "unspecified",
    }
}

fn status_name(status: i32) -> &'static str {
    match pb::RunStatus::try_from(status).unwrap_or_default() {
        pb::RunStatus::Requested => "requested",
        pb::RunStatus::Staged => "staged",
        pb::RunStatus::Checked => "checked",
        pb::RunStatus::Committed => "committed",
        pb::RunStatus::Failed => "failed",
        pb::RunStatus::Unspecified => "unspecified",
    }
}

pub fn source_json(s: &pb::Source) -> Value {
    json!({
        "id": s.id,
        "name": s.name,
        "kind": kind_name(s.kind),
        "settings": serde_json::from_str::<Value>(&s.settings_json).unwrap_or(Value::Null),
        "created_at": time(s.created_at.as_ref()),
    })
}

pub fn pipeline_json(p: &pb::Pipeline) -> Value {
    json!({
        "id": p.id,
        "name": p.name,
        "source_id": p.source_id,
        "target_table": p.target_table,
        "write_mode": mode_name(p.write_mode),
        "primary_key": p.primary_key,
        "cursor_column": p.cursor_column,
        "schedule": p.schedule,
        "columns": serde_json::from_str::<Value>(&p.columns_json).unwrap_or(Value::Null),
        "checks": serde_json::from_str::<Value>(&p.checks_json).unwrap_or(Value::Null),
        "max_reject_fraction": p.max_reject_fraction,
        "max_retries": p.max_retries,
        "retry_delay_secs": p.retry_delay_secs,
        "cursor_value": p.cursor_value,
        "next_run_at": time(p.next_run_at.as_ref()),
        "last_run": p.last_run.as_ref().map(run_json),
        "version": p.version,
        "created_at": time(p.created_at.as_ref()),
        "column_map": serde_json::from_str::<Value>(&p.column_map_json).unwrap_or(json!({})),
    })
}

pub fn run_json(r: &pb::Run) -> Value {
    json!({
        "id": r.id,
        "pipeline_id": r.pipeline_id,
        "status": status_name(r.status),
        "requested_by": r.requested_by,
        "requested_at": time(r.requested_at.as_ref()),
        "finished_at": time(r.finished_at.as_ref()),
        "rows_read": r.rows_read,
        "rows_loaded": r.rows_loaded,
        "rows_rejected": r.rows_rejected,
        "error": r.error,
        "snapshot_id": r.snapshot_id,
        "kind": r.kind,
        "attempt": r.attempt,
        "retry_of": r.retry_of,
        "retry_at": time(r.retry_at.as_ref()),
        "failed_stage": r.failed_stage,
        "cursor_start": r.cursor_start,
        "cursor_end": r.cursor_end,
        "backfill_from": r.backfill_from,
        "backfill_to": r.backfill_to,
        "pipeline_version": r.pipeline_version,
        "trial_base_snapshot": r.trial_base_snapshot,
        "table_rows": r.table_rows,
    })
}

fn rollback_status(status: i32) -> &'static str {
    match pb::RollbackStatus::try_from(status).unwrap_or_default() {
        pb::RollbackStatus::Requested => "requested",
        pb::RollbackStatus::Done => "done",
        pb::RollbackStatus::Failed => "failed",
        pb::RollbackStatus::Unspecified => "unspecified",
    }
}

pub fn rollback_json(r: &pb::Rollback) -> Value {
    json!({
        "id": r.id,
        "table": r.table,
        "snapshot_id": r.snapshot_id,
        "status": rollback_status(r.status),
        "requested_by": r.requested_by,
        "requested_at": time(r.requested_at.as_ref()),
        "finished_at": time(r.finished_at.as_ref()),
        "new_snapshot_id": r.new_snapshot_id,
        "rows": r.rows,
        "error": r.error,
    })
}

pub fn dead_letter_json(d: &pb::DeadLetter) -> Value {
    json!({
        "id": d.id,
        "subject": d.subject,
        "consumer": d.consumer,
        "run_id": d.run_id,
        "deliveries": d.deliveries,
        "error": d.error,
        "dead_at": time(d.dead_at.as_ref()),
    })
}

pub fn alert_json(a: &pb::Alert) -> Value {
    json!({
        "id": a.id,
        "kind": a.kind,
        "message": a.message,
        "run_id": a.run_id,
        "pipeline_id": a.pipeline_id,
        "created_at": time(a.created_at.as_ref()),
        "sent_at": time(a.sent_at.as_ref()),
    })
}

pub fn reject_json(r: &cdq_contracts::quality::v1::Reject) -> Value {
    json!({
        "run_id": r.run_id,
        "table": r.table,
        "source_row": r.source_row,
        "failed_checks": r.failed_checks,
        "row": serde_json::from_str::<Value>(&r.row_json).unwrap_or(Value::Null),
        "rejected_at": time(r.rejected_at.as_ref()),
    })
}

/// A config change as JSON (Phase 4): the whole proposed config. A missing
/// `max_reject_fraction` keeps the pipeline's.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigChange {
    #[serde(default)]
    pub columns: serde_json::Map<String, Value>,
    #[serde(default)]
    pub checks: Vec<Value>,
    pub max_reject_fraction: Option<f64>,
    #[serde(default)]
    pub column_map: serde_json::Map<String, Value>,
}

impl ConfigChange {
    pub fn into_proto(self) -> cdq_contracts::events::v1::PipelineConfigChange {
        cdq_contracts::events::v1::PipelineConfigChange {
            columns_json: Value::Object(self.columns).to_string(),
            checks_json: Value::Array(self.checks).to_string(),
            max_reject_fraction: self.max_reject_fraction,
            column_map_json: Value::Object(self.column_map).to_string(),
        }
    }
}

/// The body of `POST /v1/pipelines/{id}/trials`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StartTrial {
    /// The failed (or degraded) run to try again with the change.
    pub base_run_id: String,
    pub change: ConfigChange,
}

pub fn batch_result_json(b: &cdq_contracts::quality::v1::BatchResult) -> Value {
    let checks: Vec<Value> = b
        .checks
        .iter()
        .map(|c| json!({ "check": c.check, "failed_rows": c.failed_rows }))
        .collect();
    json!({
        "run_id": b.run_id,
        "table": b.table,
        "rows_read": b.rows_read,
        "rows_passed": b.rows_passed,
        "rows_rejected": b.rows_rejected,
        "passed": b.passed,
        "reason": b.reason,
        "checks": checks,
        "columns_seen": b.columns_seen,
        "checked_at": time(b.checked_at.as_ref()),
    })
}

pub fn version_json(v: &pb::PipelineVersion) -> Value {
    json!({
        "version": v.version,
        "config": serde_json::from_str::<Value>(&v.config_json).unwrap_or(Value::Null),
        "changed_by": v.changed_by,
        "reason": v.reason,
        "incident_id": v.incident_id,
        "created_at": time(v.created_at.as_ref()),
    })
}

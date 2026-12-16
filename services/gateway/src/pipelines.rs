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
    /// Cron expression in UTC; due runs start when `/v1/schedules/run-due`
    /// is called.
    pub schedule: Option<String>,
    /// Column name to type: string, bigint, double, boolean, date, timestamp.
    #[serde(default)]
    pub columns: serde_json::Map<String, Value>,
    /// Checks, for example `{"check": "not_null", "column": "id"}`.
    #[serde(default)]
    pub checks: Vec<Value>,
    /// Share of rows (0 to 1) that may be rejected before the batch fails.
    pub max_reject_fraction: Option<f64>,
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
        "version": p.version,
        "created_at": time(p.created_at.as_ref()),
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

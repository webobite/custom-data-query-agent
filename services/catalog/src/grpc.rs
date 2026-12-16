//! gRPC handlers for the catalog. The tenant always comes from the signed
//! internal token, never from a request field.

use std::str::FromStr;

use cdq_common::Scope;
use cdq_common::internal_auth::caller;
use cdq_common::pipeline::Contract;
use cdq_contracts::catalog::v1 as pb;
use cdq_contracts::events::v1 as ev;
use chrono::{DateTime, Utc};
use prost::Message;
use sqlx::{PgPool, Postgres, Row, Transaction};
use tonic::{Request, Response, Status};
use uuid::Uuid;

/// The subject stage for a requested run: `run.requested.<tenant>`.
pub const RUN_REQUESTED: &str = "run.requested";
/// Version of the `RunRequested` event shape.
pub const RUN_REQUESTED_VERSION: u32 = 1;
const MAX_SETTINGS_BYTES: usize = 16 * 1024;

pub struct CatalogGrpc {
    pool: PgPool,
}

impl CatalogGrpc {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[tonic::async_trait]
impl pb::catalog_service_server::CatalogService for CatalogGrpc {
    async fn create_source(
        &self,
        request: Request<pb::CreateSourceRequest>,
    ) -> Result<Response<pb::Source>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let r = request.into_inner();
        let name = check_name("name", &r.name)?;
        let kind = match pb::SourceKind::try_from(r.kind) {
            Ok(pb::SourceKind::File) => "file",
            Ok(pb::SourceKind::S3) => "s3",
            Ok(pb::SourceKind::Postgres) => "postgres",
            Ok(pb::SourceKind::Rest) => "rest",
            _ => {
                return Err(Status::invalid_argument(
                    "kind must be file, s3, postgres or rest",
                ));
            }
        };
        let settings_json = if r.settings_json.trim().is_empty() {
            "{}".to_string()
        } else {
            r.settings_json
        };
        if settings_json.len() > MAX_SETTINGS_BYTES {
            return Err(Status::invalid_argument("settings are too large"));
        }
        let settings: serde_json::Value = serde_json::from_str(&settings_json)
            .map_err(|_| Status::invalid_argument("settings must be a JSON object"))?;
        if !settings.is_object() {
            return Err(Status::invalid_argument("settings must be a JSON object"));
        }
        let id = Uuid::now_v7();
        let row = sqlx::query(
            "INSERT INTO sources (id, tenant_id, name, kind, settings) VALUES ($1, $2, $3, $4, $5) \
             RETURNING created_at",
        )
        .bind(id)
        .bind(&who.tenant_id)
        .bind(&name)
        .bind(kind)
        .bind(&settings)
        .fetch_one(&self.pool)
        .await
        .map_err(db_error)?;
        Ok(Response::new(pb::Source {
            id: id.to_string(),
            name,
            kind: r.kind,
            settings_json: settings.to_string(),
            created_at: Some(timestamp(row.try_get("created_at").map_err(db_error)?)),
        }))
    }

    async fn create_pipeline(
        &self,
        request: Request<pb::CreatePipelineRequest>,
    ) -> Result<Response<pb::Pipeline>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let r = request.into_inner();
        let name = check_name("name", &r.name)?;
        let source_id = parse_id("source_id", &r.source_id)?;
        let target = check_ident("target_table", &r.target_table)?;
        let write_mode = match pb::WriteMode::try_from(r.write_mode) {
            Ok(pb::WriteMode::Append) => "append",
            Ok(pb::WriteMode::Merge) => "merge",
            Ok(pb::WriteMode::Replace) => "replace",
            _ => {
                return Err(Status::invalid_argument(
                    "write_mode must be append, merge or replace",
                ));
            }
        };
        let primary_key = r
            .primary_key
            .iter()
            .map(|c| check_ident("primary_key", c))
            .collect::<Result<Vec<_>, _>>()?;
        if write_mode == "merge" && primary_key.is_empty() {
            return Err(Status::invalid_argument(
                "a merge pipeline needs a primary key",
            ));
        }
        let cursor = r
            .cursor_column
            .as_deref()
            .map(|c| check_ident("cursor_column", c))
            .transpose()?;
        let schedule = r
            .schedule
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(s) = &schedule {
            check_schedule(s)?;
        }
        let max_reject_fraction = r.max_reject_fraction.unwrap_or(0.0);
        if r.columns_json.len() > MAX_SETTINGS_BYTES || r.checks_json.len() > 4 * MAX_SETTINGS_BYTES
        {
            return Err(Status::invalid_argument("columns or checks are too large"));
        }
        let contract = Contract::from_parts(
            &r.columns_json,
            &r.checks_json,
            max_reject_fraction,
            &primary_key,
        )
        .map_err(Status::invalid_argument)?;
        let columns_value = serde_json::to_value(&contract.columns)
            .map_err(|_| Status::internal("could not store columns"))?;
        let checks_value = serde_json::to_value(&contract.checks)
            .map_err(|_| Status::internal("could not store checks"))?;

        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let source_exists = sqlx::query("SELECT 1 FROM sources WHERE id = $1 AND tenant_id = $2")
            .bind(source_id)
            .bind(&who.tenant_id)
            .fetch_optional(&mut *tx)
            .await
            .map_err(db_error)?
            .is_some();
        if !source_exists {
            return Err(Status::not_found("source not found"));
        }
        let id = Uuid::now_v7();
        let row = sqlx::query(
            "INSERT INTO pipelines (id, tenant_id, name, source_id, target_table, write_mode, \
             primary_key, cursor_column, schedule, columns, checks, max_reject_fraction) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12) \
             RETURNING version, created_at",
        )
        .bind(id)
        .bind(&who.tenant_id)
        .bind(&name)
        .bind(source_id)
        .bind(&target)
        .bind(write_mode)
        .bind(&primary_key)
        .bind(&cursor)
        .bind(&schedule)
        .bind(&columns_value)
        .bind(&checks_value)
        .bind(max_reject_fraction)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(Response::new(pb::Pipeline {
            id: id.to_string(),
            name,
            source_id: source_id.to_string(),
            target_table: target,
            write_mode: r.write_mode,
            primary_key,
            cursor_column: cursor,
            schedule,
            version: row.try_get("version").map_err(db_error)?,
            created_at: Some(timestamp(row.try_get("created_at").map_err(db_error)?)),
            columns_json: columns_value.to_string(),
            checks_json: checks_value.to_string(),
            max_reject_fraction,
        }))
    }

    async fn request_run(
        &self,
        request: Request<pb::RequestRunRequest>,
    ) -> Result<Response<pb::Run>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Run)?;
        let trace_id = request
            .metadata()
            .get("x-request-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let r = request.into_inner();
        let pipeline_id = parse_id("pipeline_id", &r.pipeline_id)?;
        let requested_by = if r.requested_by.trim().is_empty() {
            who.subject.clone()
        } else {
            r.requested_by.chars().take(200).collect()
        };

        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let run = start_run(
            &mut tx,
            &who.tenant_id,
            pipeline_id,
            &requested_by,
            trace_id.as_deref(),
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        tracing::info!(run_id = %run.id, %pipeline_id, tenant = %who.tenant_id, "run requested");
        Ok(Response::new(run))
    }

    async fn get_run(
        &self,
        request: Request<pb::GetRunRequest>,
    ) -> Result<Response<pb::Run>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let run_id = parse_id("run_id", &request.get_ref().run_id)?;
        let row = sqlx::query(
            "SELECT id, pipeline_id, status, requested_by, requested_at, finished_at, rows_read, \
             rows_loaded, rows_rejected, error, snapshot_id FROM runs WHERE id = $1 AND tenant_id = $2",
        )
        .bind(run_id)
        .bind(&who.tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::not_found("run not found"))?;
        let status: String = row.try_get("status").map_err(db_error)?;
        let status = match status.as_str() {
            "requested" => pb::RunStatus::Requested,
            "staged" => pb::RunStatus::Staged,
            "checked" => pb::RunStatus::Checked,
            "committed" => pb::RunStatus::Committed,
            "failed" => pb::RunStatus::Failed,
            _ => pb::RunStatus::Unspecified,
        };
        let finished: Option<DateTime<Utc>> = row.try_get("finished_at").map_err(db_error)?;
        Ok(Response::new(pb::Run {
            id: row.try_get::<Uuid, _>("id").map_err(db_error)?.to_string(),
            pipeline_id: row
                .try_get::<Uuid, _>("pipeline_id")
                .map_err(db_error)?
                .to_string(),
            status: status as i32,
            requested_by: row.try_get("requested_by").map_err(db_error)?,
            requested_at: Some(timestamp(row.try_get("requested_at").map_err(db_error)?)),
            finished_at: finished.map(timestamp),
            rows_read: row.try_get("rows_read").map_err(db_error)?,
            rows_loaded: row.try_get("rows_loaded").map_err(db_error)?,
            rows_rejected: row.try_get("rows_rejected").map_err(db_error)?,
            error: row.try_get("error").map_err(db_error)?,
            snapshot_id: row.try_get("snapshot_id").map_err(db_error)?,
        }))
    }

    async fn start_due_runs(
        &self,
        request: Request<pb::StartDueRunsRequest>,
    ) -> Result<Response<pb::StartDueRunsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Run)?;
        let requested_by = {
            let r = request.get_ref().requested_by.trim();
            if r.is_empty() {
                format!("schedule ({})", who.subject)
            } else {
                format!("schedule ({})", r.chars().take(180).collect::<String>())
            }
        };
        let now = Utc::now();
        let rows = sqlx::query(
            "SELECT id, schedule, last_scheduled_for, created_at FROM pipelines \
             WHERE tenant_id = $1 AND schedule IS NOT NULL ORDER BY created_at",
        )
        .bind(&who.tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;

        let mut started = Vec::new();
        for row in rows {
            let id: Uuid = row.try_get("id").map_err(db_error)?;
            let schedule: String = row.try_get("schedule").map_err(db_error)?;
            let last: Option<DateTime<Utc>> =
                row.try_get("last_scheduled_for").map_err(db_error)?;
            let created: DateTime<Utc> = row.try_get("created_at").map_err(db_error)?;
            let Some(due) = due_time(&schedule, last.unwrap_or(created), now) else {
                continue;
            };
            let mut tx = self.pool.begin().await.map_err(db_error)?;
            // Only the caller that moves last_scheduled_for starts the run,
            // so two pings for the same time start one run.
            let claimed = sqlx::query(
                "UPDATE pipelines SET last_scheduled_for = $3 WHERE id = $1 AND tenant_id = $2 \
                 AND (last_scheduled_for IS NULL OR last_scheduled_for < $3)",
            )
            .bind(id)
            .bind(&who.tenant_id)
            .bind(due)
            .execute(&mut *tx)
            .await
            .map_err(db_error)?
            .rows_affected();
            if claimed == 0 {
                continue;
            }
            let run = start_run(&mut tx, &who.tenant_id, id, &requested_by, None).await?;
            tx.commit().await.map_err(db_error)?;
            tracing::info!(run_id = %run.id, pipeline_id = %id, %due, "scheduled run started");
            started.push(run);
        }
        Ok(Response::new(pb::StartDueRunsResponse { started }))
    }
}

/// Records a run as requested and announces it, inside `tx`. The event
/// carries the pipeline's spec, so the pipeline services never call back.
async fn start_run(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    pipeline_id: Uuid,
    requested_by: &str,
    trace_id: Option<&str>,
) -> Result<pb::Run, Status> {
    let row = sqlx::query(
        "SELECT p.version, p.name, p.target_table, p.write_mode, p.primary_key, p.columns, \
         p.checks, p.max_reject_fraction, s.kind, s.settings \
         FROM pipelines p JOIN sources s ON s.id = p.source_id \
         WHERE p.id = $1 AND p.tenant_id = $2",
    )
    .bind(pipeline_id)
    .bind(tenant_id)
    .fetch_optional(&mut **tx)
    .await
    .map_err(db_error)?
    .ok_or_else(|| Status::not_found("pipeline not found"))?;
    let version: i32 = row.try_get("version").map_err(db_error)?;
    let columns: serde_json::Value = row.try_get("columns").map_err(db_error)?;
    let checks: serde_json::Value = row.try_get("checks").map_err(db_error)?;
    let settings: serde_json::Value = row.try_get("settings").map_err(db_error)?;
    let spec = ev::PipelineSpec {
        pipeline_name: row.try_get("name").map_err(db_error)?,
        source_kind: row.try_get("kind").map_err(db_error)?,
        source_settings_json: settings.to_string(),
        target_table: row.try_get("target_table").map_err(db_error)?,
        write_mode: row.try_get("write_mode").map_err(db_error)?,
        primary_key: row.try_get("primary_key").map_err(db_error)?,
        columns_json: columns.to_string(),
        checks_json: checks.to_string(),
        max_reject_fraction: row.try_get("max_reject_fraction").map_err(db_error)?,
    };

    let run_id = Uuid::now_v7();
    let requested_at: DateTime<Utc> = sqlx::query_scalar(
        "INSERT INTO runs (id, tenant_id, pipeline_id, pipeline_version, status, requested_by) \
         VALUES ($1, $2, $3, $4, 'requested', $5) RETURNING requested_at",
    )
    .bind(run_id)
    .bind(tenant_id)
    .bind(pipeline_id)
    .bind(version)
    .bind(requested_by)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;

    // The run row and the event that announces it commit together.
    let event_id = Uuid::now_v7();
    let event = ev::RunRequested {
        envelope: Some(ev::Envelope {
            event_id: event_id.to_string(),
            schema_version: RUN_REQUESTED_VERSION,
            tenant_id: tenant_id.to_string(),
            trace_id: trace_id.unwrap_or_default().to_string(),
            occurred_at: Some(timestamp(requested_at)),
        }),
        run_id: run_id.to_string(),
        pipeline_id: pipeline_id.to_string(),
        pipeline_version: version,
        requested_by: requested_by.to_string(),
        spec: Some(spec),
    };
    cdq_outbox::enqueue(
        tx,
        event_id,
        &cdq_outbox::subject(RUN_REQUESTED, tenant_id),
        &event.encode_to_vec(),
        trace_id,
    )
    .await
    .map_err(db_error)?;

    Ok(pb::Run {
        id: run_id.to_string(),
        pipeline_id: pipeline_id.to_string(),
        status: pb::RunStatus::Requested as i32,
        requested_by: requested_by.to_string(),
        requested_at: Some(timestamp(requested_at)),
        finished_at: None,
        rows_read: 0,
        rows_loaded: 0,
        rows_rejected: 0,
        error: None,
        snapshot_id: None,
    })
}

/// Checks a cron expression (five fields, or six with seconds first; UTC).
#[allow(clippy::result_large_err)]
fn check_schedule(schedule: &str) -> Result<(), Status> {
    if schedule.len() > 100 {
        return Err(Status::invalid_argument("schedule is too long"));
    }
    croner::Cron::from_str(schedule).map(drop).map_err(|e| {
        Status::invalid_argument(format!("schedule is not a valid cron expression: {e}"))
    })
}

/// The latest time `schedule` fired after `since` and at or before `now`, if
/// any. Missed times are not made up one by one: a pipeline that missed
/// three nights runs once.
pub(crate) fn due_time(
    schedule: &str,
    since: DateTime<Utc>,
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let cron = croner::Cron::from_str(schedule).ok()?;
    let latest = cron.find_previous_occurrence(&now, true).ok()?;
    (latest > since).then_some(latest)
}

fn timestamp(t: DateTime<Utc>) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: t.timestamp(),
        nanos: i32::try_from(t.timestamp_subsec_nanos()).unwrap_or(0),
    }
}

#[allow(clippy::result_large_err)]
fn parse_id(field: &str, value: &str) -> Result<Uuid, Status> {
    Uuid::parse_str(value.trim())
        .map_err(|_| Status::invalid_argument(format!("{field} is not a valid id")))
}

/// Names: 1 to 100 characters of letters, digits, spaces, dashes, dots and underscores.
#[allow(clippy::result_large_err)]
fn check_name(field: &str, value: &str) -> Result<String, Status> {
    let v = value.trim();
    let ok = !v.is_empty()
        && v.chars().count() <= 100
        && v.chars()
            .all(|c| c.is_alphanumeric() || matches!(c, ' ' | '-' | '_' | '.'));
    if ok {
        Ok(v.to_string())
    } else {
        Err(Status::invalid_argument(format!(
            "{field} must be 1 to 100 letters, digits, spaces, dashes, dots or underscores"
        )))
    }
}

/// Table and column names: a lower-case SQL identifier of at most 63 bytes.
#[allow(clippy::result_large_err)]
fn check_ident(field: &str, value: &str) -> Result<String, Status> {
    let v = value.trim();
    let mut bytes = v.bytes();
    let ok = v.len() <= 63
        && bytes
            .next()
            .is_some_and(|b| b.is_ascii_lowercase() || b == b'_')
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_');
    if ok {
        Ok(v.to_string())
    } else {
        Err(Status::invalid_argument(format!(
            "{field} must be a lower-case name of letters, digits and underscores"
        )))
    }
}

fn db_error(err: sqlx::Error) -> Status {
    if let sqlx::Error::Database(db) = &err {
        if db.is_unique_violation() {
            return Status::already_exists("a record with that name already exists");
        }
        if db.is_foreign_key_violation() {
            return Status::not_found("a referenced record was not found");
        }
    }
    tracing::error!(error = %err, "database error");
    Status::internal("database error")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn identifiers() {
        assert!(check_ident("t", "employees").is_ok());
        assert!(check_ident("t", "_x1").is_ok());
        assert!(check_ident("t", "1x").is_err());
        assert!(check_ident("t", "Employees").is_err());
        assert!(check_ident("t", "a;drop").is_err());
        assert!(check_ident("t", "").is_err());
    }

    #[test]
    fn schedules() {
        use chrono::TimeZone;
        assert!(check_schedule("0 2 * * *").is_ok());
        assert!(check_schedule("*/5 * * * * *").is_ok());
        assert!(check_schedule("not a cron").is_err());
        let at = |h, m| Utc.with_ymd_and_hms(2026, 12, 16, h, m, 0).unwrap();
        // Daily at 02:00: due once 02:00 has passed since the last run.
        assert_eq!(due_time("0 2 * * *", at(1, 0), at(2, 30)), Some(at(2, 0)));
        assert_eq!(due_time("0 2 * * *", at(2, 0), at(2, 30)), None);
        assert_eq!(due_time("0 2 * * *", at(1, 0), at(1, 59)), None);
        // Missed several times: one run, for the latest time.
        assert_eq!(due_time("0 * * * *", at(1, 0), at(5, 30)), Some(at(5, 0)));
    }

    #[test]
    fn names() {
        assert!(check_name("n", "Daily employees load").is_ok());
        assert!(check_name("n", "  ").is_err());
        assert!(check_name("n", "a/b").is_err());
    }
}

//! gRPC handlers for the catalog. The tenant always comes from the signed
//! internal token, never from a request field.

use cdq_common::Scope;
use cdq_common::internal_auth::caller;
use cdq_contracts::catalog::v1 as pb;
use cdq_contracts::events::v1 as ev;
use chrono::{DateTime, Utc};
use prost::Message;
use sqlx::{PgPool, Row};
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
        if schedule.as_ref().is_some_and(|s| s.len() > 100) {
            return Err(Status::invalid_argument("schedule is too long"));
        }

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
             primary_key, cursor_column, schedule) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) \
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
        let version: i32 =
            sqlx::query_scalar("SELECT version FROM pipelines WHERE id = $1 AND tenant_id = $2")
                .bind(pipeline_id)
                .bind(&who.tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or_else(|| Status::not_found("pipeline not found"))?;

        let run_id = Uuid::now_v7();
        let requested_at: DateTime<Utc> = sqlx::query_scalar(
            "INSERT INTO runs (id, tenant_id, pipeline_id, pipeline_version, status, requested_by) \
             VALUES ($1, $2, $3, $4, 'requested', $5) RETURNING requested_at",
        )
        .bind(run_id)
        .bind(&who.tenant_id)
        .bind(pipeline_id)
        .bind(version)
        .bind(&requested_by)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;

        // The run row and the event that announces it commit together.
        let event_id = Uuid::now_v7();
        let event = ev::RunRequested {
            envelope: Some(ev::Envelope {
                event_id: event_id.to_string(),
                schema_version: RUN_REQUESTED_VERSION,
                tenant_id: who.tenant_id.clone(),
                trace_id: trace_id.clone().unwrap_or_default(),
                occurred_at: Some(timestamp(requested_at)),
            }),
            run_id: run_id.to_string(),
            pipeline_id: pipeline_id.to_string(),
            pipeline_version: version,
            requested_by: requested_by.clone(),
        };
        cdq_outbox::enqueue(
            &mut tx,
            event_id,
            &cdq_outbox::subject(RUN_REQUESTED, &who.tenant_id),
            &event.encode_to_vec(),
            trace_id.as_deref(),
        )
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        tracing::info!(%run_id, %pipeline_id, tenant = %who.tenant_id, "run requested");

        Ok(Response::new(pb::Run {
            id: run_id.to_string(),
            pipeline_id: pipeline_id.to_string(),
            status: pb::RunStatus::Requested as i32,
            requested_by,
            requested_at: Some(timestamp(requested_at)),
            finished_at: None,
            rows_read: 0,
            rows_loaded: 0,
            rows_rejected: 0,
            error: None,
        }))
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
             rows_loaded, rows_rejected, error FROM runs WHERE id = $1 AND tenant_id = $2",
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
        }))
    }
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
    fn names() {
        assert!(check_name("n", "Daily employees load").is_ok());
        assert!(check_name("n", "  ").is_err());
        assert!(check_name("n", "a/b").is_err());
    }
}

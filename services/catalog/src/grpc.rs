//! gRPC handlers for the catalog. The tenant always comes from the signed
//! internal token, never from a request field.

use std::collections::HashMap;

use cdq_common::Scope;
use cdq_common::internal_auth::caller;
use cdq_common::pipeline::Contract;
use cdq_contracts::catalog::v1 as pb;
use cdq_contracts::events::v1 as ev;
use chrono::{DateTime, Utc};
use prost::Message;
use sqlx::{PgPool, Row};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::runs::{
    PIPELINE_COLUMNS, RUN_COLUMNS, RunOptions, pipeline_from_row, retry_run, run_from_row,
    start_run,
};
use crate::util::{
    check_ident, check_name, check_schedule, db_error, page_limit, parse_id, requested_by,
    timestamp,
};

/// Version of the `RollbackRequested` event shape.
pub const ROLLBACK_REQUESTED_VERSION: u32 = 1;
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
            .map(str::trim)
            .filter(|c| !c.is_empty())
            .map(|c| check_ident("cursor_column", c))
            .transpose()?;
        let schedule = r
            .schedule
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        if let Some(s) = &schedule {
            check_schedule(s)?;
        }
        let max_retries = r.max_retries.unwrap_or(0);
        if !(0..=10).contains(&max_retries) {
            return Err(Status::invalid_argument("max_retries must be 0 to 10"));
        }
        let retry_delay_secs = r.retry_delay_secs.unwrap_or(300);
        if !(10..=86_400).contains(&retry_delay_secs) {
            return Err(Status::invalid_argument(
                "retry_delay_secs must be 10 to 86400",
            ));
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
        let column_map = cdq_common::pipeline::parse_column_map(
            r.column_map_json.as_deref().unwrap_or_default(),
        )
        .map_err(Status::invalid_argument)?;
        let column_map_value = serde_json::to_value(&column_map)
            .map_err(|_| Status::internal("could not store the column map"))?;

        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let source_kind: String =
            sqlx::query_scalar("SELECT kind FROM sources WHERE id = $1 AND tenant_id = $2")
                .bind(source_id)
                .bind(&who.tenant_id)
                .fetch_optional(&mut *tx)
                .await
                .map_err(db_error)?
                .ok_or_else(|| Status::not_found("source not found"))?;
        if cursor.is_some() && matches!(source_kind.as_str(), "file" | "s3") {
            return Err(Status::invalid_argument(
                "a file or S3 source is read whole each run; cursor_column is for postgres and rest sources",
            ));
        }
        let id = Uuid::now_v7();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO pipelines (id, tenant_id, name, source_id, target_table, write_mode, \
             primary_key, cursor_column, schedule, columns, checks, max_reject_fraction, \
             max_retries, retry_delay_secs, column_map) \
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15) \
             RETURNING {PIPELINE_COLUMNS}"
        )))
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
        .bind(max_retries)
        .bind(retry_delay_secs)
        .bind(&column_map_value)
        .fetch_one(&mut *tx)
        .await
        .map_err(db_error)?;
        let pipeline = pipeline_from_row(&row, None).map_err(db_error)?;
        crate::repairs::record_version(
            &mut tx,
            &who.tenant_id,
            id,
            1,
            &serde_json::json!({
                "columns": columns_value,
                "checks": checks_value,
                "max_reject_fraction": max_reject_fraction,
                "column_map": column_map_value,
            }),
            &who.subject,
            "created",
            None,
        )
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        Ok(Response::new(pipeline))
    }

    async fn request_run(
        &self,
        request: Request<pb::RequestRunRequest>,
    ) -> Result<Response<pb::Run>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Run)?;
        let trace_id = trace_of(&request);
        let r = request.into_inner();
        let pipeline_id = parse_id("pipeline_id", &r.pipeline_id)?;
        let requested_by = requested_by(&r.requested_by, &who.subject);
        let options = if r.backfill {
            let bound =
                |b: Option<String>| b.map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
            RunOptions::backfill(bound(r.backfill_from), bound(r.backfill_to))
        } else if r.backfill_from.is_some() || r.backfill_to.is_some() {
            return Err(Status::invalid_argument(
                "backfill_from and backfill_to need backfill set",
            ));
        } else {
            RunOptions::manual()
        };

        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let run = start_run(
            &mut tx,
            &who.tenant_id,
            pipeline_id,
            &requested_by,
            trace_id.as_deref(),
            &options,
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        tracing::info!(run_id = %run.id, %pipeline_id, tenant = %who.tenant_id, kind = %run.kind, "run requested");
        Ok(Response::new(run))
    }

    async fn get_run(
        &self,
        request: Request<pb::GetRunRequest>,
    ) -> Result<Response<pb::Run>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let run_id = parse_id("run_id", &request.get_ref().run_id)?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE id = $1 AND tenant_id = $2"
        )))
        .bind(run_id)
        .bind(&who.tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::not_found("run not found"))?;
        Ok(Response::new(run_from_row(&row).map_err(db_error)?))
    }

    async fn start_due_runs(
        &self,
        request: Request<pb::StartDueRunsRequest>,
    ) -> Result<Response<pb::StartDueRunsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Run)?;
        let requested_by = format!(
            "schedule ({})",
            requested_by(&request.get_ref().requested_by, &who.subject)
                .chars()
                .take(180)
                .collect::<String>()
        );
        let started =
            crate::runs::start_due_runs(&self.pool, Some(&who.tenant_id), &requested_by).await?;
        Ok(Response::new(pb::StartDueRunsResponse { started }))
    }

    async fn list_runs(
        &self,
        request: Request<pb::ListRunsRequest>,
    ) -> Result<Response<pb::ListRunsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let r = request.into_inner();
        let pipeline_id = r
            .pipeline_id
            .as_deref()
            .filter(|p| !p.trim().is_empty())
            .map(|p| parse_id("pipeline_id", p))
            .transpose()?;
        let status = r
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| {
                if matches!(
                    s,
                    "requested" | "staged" | "checked" | "committed" | "failed"
                ) {
                    Ok(s.to_string())
                } else {
                    Err(Status::invalid_argument(
                        "status must be requested, staged, checked, committed or failed",
                    ))
                }
            })
            .transpose()?;
        let after = r
            .page_token
            .as_deref()
            .filter(|t| !t.is_empty())
            .map(parse_page_token)
            .transpose()?;
        let limit = page_limit(r.limit);
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE tenant_id = $1 \
             AND ($2::uuid IS NULL OR pipeline_id = $2) \
             AND ($3::text IS NULL OR status = $3) \
             AND ($4::timestamptz IS NULL OR (requested_at, id) < ($4, $5)) \
             ORDER BY requested_at DESC, id DESC LIMIT $6"
        )))
        .bind(&who.tenant_id)
        .bind(pipeline_id)
        .bind(&status)
        .bind(after.map(|(t, _)| t))
        .bind(after.map(|(_, id)| id))
        .bind(limit + 1)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        let more = rows.len() as i64 > limit;
        let mut runs = Vec::with_capacity(rows.len());
        let mut last = None;
        for row in rows.iter().take(usize::try_from(limit).unwrap_or(50)) {
            runs.push(run_from_row(row).map_err(db_error)?);
            let at: DateTime<Utc> = row.try_get("requested_at").map_err(db_error)?;
            let id: Uuid = row.try_get("id").map_err(db_error)?;
            last = Some((at, id));
        }
        let next_page_token = if more {
            last.map(|(at, id)| page_token(at, id))
        } else {
            None
        };
        Ok(Response::new(pb::ListRunsResponse {
            runs,
            next_page_token,
        }))
    }

    async fn retry_run(
        &self,
        request: Request<pb::RetryRunRequest>,
    ) -> Result<Response<pb::Run>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Run)?;
        let trace_id = trace_of(&request);
        let r = request.into_inner();
        let run_id = parse_id("run_id", &r.run_id)?;
        let requested_by = requested_by(&r.requested_by, &who.subject);
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        let run = retry_run(
            &mut tx,
            &who.tenant_id,
            run_id,
            &requested_by,
            trace_id.as_deref(),
            false,
        )
        .await?
        .ok_or_else(|| Status::not_found("run not found"))?;
        tx.commit().await.map_err(db_error)?;
        tracing::info!(run_id = %run.id, retry_of = %run_id, tenant = %who.tenant_id, "retry requested");
        Ok(Response::new(run))
    }

    async fn list_pipelines(
        &self,
        request: Request<pb::ListPipelinesRequest>,
    ) -> Result<Response<pb::ListPipelinesResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let rows = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {PIPELINE_COLUMNS} FROM pipelines WHERE tenant_id = $1 ORDER BY name LIMIT 1000"
        )))
        .bind(&who.tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        let last_runs = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT DISTINCT ON (pipeline_id) {RUN_COLUMNS} FROM runs WHERE tenant_id = $1 \
             ORDER BY pipeline_id, requested_at DESC, id DESC"
        )))
        .bind(&who.tenant_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        let mut by_pipeline = HashMap::new();
        for row in &last_runs {
            let run = run_from_row(row).map_err(db_error)?;
            by_pipeline.insert(run.pipeline_id.clone(), run);
        }
        let mut pipelines = Vec::with_capacity(rows.len());
        for row in &rows {
            let id: Uuid = row.try_get("id").map_err(db_error)?;
            let last = by_pipeline.remove(&id.to_string());
            pipelines.push(pipeline_from_row(row, last).map_err(db_error)?);
        }
        Ok(Response::new(pb::ListPipelinesResponse { pipelines }))
    }

    async fn get_pipeline(
        &self,
        request: Request<pb::GetPipelineRequest>,
    ) -> Result<Response<pb::Pipeline>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let id = parse_id("pipeline_id", &request.get_ref().pipeline_id)?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {PIPELINE_COLUMNS} FROM pipelines WHERE id = $1 AND tenant_id = $2"
        )))
        .bind(id)
        .bind(&who.tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::not_found("pipeline not found"))?;
        let last = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {RUN_COLUMNS} FROM runs WHERE pipeline_id = $1 AND tenant_id = $2 \
             ORDER BY requested_at DESC, id DESC LIMIT 1"
        )))
        .bind(id)
        .bind(&who.tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .map(|r| run_from_row(&r))
        .transpose()
        .map_err(db_error)?;
        Ok(Response::new(
            pipeline_from_row(&row, last).map_err(db_error)?,
        ))
    }

    async fn request_rollback(
        &self,
        request: Request<pb::RequestRollbackRequest>,
    ) -> Result<Response<pb::Rollback>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let trace_id = trace_of(&request);
        let r = request.into_inner();
        let table = check_ident("table", &r.table)?;
        if r.snapshot_id <= 0 {
            return Err(Status::invalid_argument(
                "snapshot_id must be a snapshot id",
            ));
        }
        let requested_by = requested_by(&r.requested_by, &who.subject);
        let mut tx = self.pool.begin().await.map_err(db_error)?;
        // Only snapshots this tenant's own runs (or rollbacks) made for this
        // table, so a rollback can never reach another tenant's data.
        let known = sqlx::query(
            "SELECT 1 FROM runs r JOIN pipelines p ON p.id = r.pipeline_id \
             WHERE r.tenant_id = $1 AND p.target_table = $2 AND r.snapshot_id = $3 \
             AND r.status = 'committed' \
             UNION ALL \
             SELECT 1 FROM rollbacks WHERE tenant_id = $1 AND table_name = $2 \
             AND new_snapshot_id = $3 AND status = 'done' LIMIT 1",
        )
        .bind(&who.tenant_id)
        .bind(&table)
        .bind(r.snapshot_id)
        .fetch_optional(&mut *tx)
        .await
        .map_err(db_error)?
        .is_some();
        if !known {
            return Err(Status::not_found(
                "no committed run of this table made that snapshot",
            ));
        }
        let id = Uuid::now_v7();
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "INSERT INTO rollbacks (id, tenant_id, table_name, snapshot_id, requested_by) \
             VALUES ($1, $2, $3, $4, $5) RETURNING {ROLLBACK_COLUMNS}"
        )))
        .bind(id)
        .bind(&who.tenant_id)
        .bind(&table)
        .bind(r.snapshot_id)
        .bind(&requested_by)
        .fetch_one(&mut *tx)
        .await
        .map_err(|e| match &e {
            sqlx::Error::Database(db) if db.is_unique_violation() => {
                Status::already_exists("a rollback of this table is already running")
            }
            _ => db_error(e),
        })?;
        let rollback = rollback_from_row(&row).map_err(db_error)?;
        let event_id = Uuid::now_v7();
        let event = ev::RollbackRequested {
            envelope: Some(ev::Envelope {
                event_id: event_id.to_string(),
                schema_version: ROLLBACK_REQUESTED_VERSION,
                tenant_id: who.tenant_id.clone(),
                trace_id: trace_id.clone().unwrap_or_default(),
                occurred_at: rollback.requested_at,
            }),
            rollback_id: id.to_string(),
            table: table.clone(),
            snapshot_id: r.snapshot_id,
            requested_by,
        };
        cdq_outbox::enqueue(
            &mut tx,
            event_id,
            &cdq_outbox::subject(cdq_outbox::stages::TABLE_ROLLBACK, &who.tenant_id),
            &event.encode_to_vec(),
            trace_id.as_deref(),
        )
        .await
        .map_err(db_error)?;
        tx.commit().await.map_err(db_error)?;
        tracing::info!(rollback_id = %id, %table, snapshot_id = r.snapshot_id, tenant = %who.tenant_id, "rollback requested");
        Ok(Response::new(rollback))
    }

    async fn get_rollback(
        &self,
        request: Request<pb::GetRollbackRequest>,
    ) -> Result<Response<pb::Rollback>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let id = parse_id("rollback_id", &request.get_ref().rollback_id)?;
        let row = sqlx::query(sqlx::AssertSqlSafe(format!(
            "SELECT {ROLLBACK_COLUMNS} FROM rollbacks WHERE id = $1 AND tenant_id = $2"
        )))
        .bind(id)
        .bind(&who.tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::not_found("rollback not found"))?;
        Ok(Response::new(rollback_from_row(&row).map_err(db_error)?))
    }

    async fn list_dead_letters(
        &self,
        request: Request<pb::ListDeadLettersRequest>,
    ) -> Result<Response<pb::ListDeadLettersResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let rows = sqlx::query(
            "SELECT id, subject, consumer, run_id, deliveries, error, dead_at FROM dead_letters \
             WHERE tenant_id = $1 ORDER BY dead_at DESC, id DESC LIMIT $2",
        )
        .bind(&who.tenant_id)
        .bind(page_limit(request.get_ref().limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        let mut dead_letters = Vec::with_capacity(rows.len());
        for row in &rows {
            let run_id: Option<Uuid> = row.try_get("run_id").map_err(db_error)?;
            let deliveries: i32 = row.try_get("deliveries").map_err(db_error)?;
            dead_letters.push(pb::DeadLetter {
                id: row.try_get::<Uuid, _>("id").map_err(db_error)?.to_string(),
                subject: row.try_get("subject").map_err(db_error)?,
                consumer: row.try_get("consumer").map_err(db_error)?,
                run_id: run_id.map(|r| r.to_string()),
                deliveries: u32::try_from(deliveries).unwrap_or(0),
                error: row.try_get("error").map_err(db_error)?,
                dead_at: Some(timestamp(row.try_get("dead_at").map_err(db_error)?)),
            });
        }
        Ok(Response::new(pb::ListDeadLettersResponse { dead_letters }))
    }

    async fn list_alerts(
        &self,
        request: Request<pb::ListAlertsRequest>,
    ) -> Result<Response<pb::ListAlertsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let rows = sqlx::query(
            "SELECT id, kind, message, run_id, pipeline_id, created_at, sent_at FROM alerts \
             WHERE tenant_id = $1 ORDER BY created_at DESC, id DESC LIMIT $2",
        )
        .bind(&who.tenant_id)
        .bind(page_limit(request.get_ref().limit))
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;
        let mut alerts = Vec::with_capacity(rows.len());
        for row in &rows {
            let run_id: Option<Uuid> = row.try_get("run_id").map_err(db_error)?;
            let pipeline_id: Option<Uuid> = row.try_get("pipeline_id").map_err(db_error)?;
            let sent: Option<DateTime<Utc>> = row.try_get("sent_at").map_err(db_error)?;
            alerts.push(pb::Alert {
                id: row.try_get::<Uuid, _>("id").map_err(db_error)?.to_string(),
                kind: row.try_get("kind").map_err(db_error)?,
                message: row.try_get("message").map_err(db_error)?,
                run_id: run_id.map(|r| r.to_string()),
                pipeline_id: pipeline_id.map(|r| r.to_string()),
                created_at: Some(timestamp(row.try_get("created_at").map_err(db_error)?)),
                sent_at: sent.map(timestamp),
            });
        }
        Ok(Response::new(pb::ListAlertsResponse { alerts }))
    }

    async fn request_trial(
        &self,
        request: Request<pb::RequestTrialRequest>,
    ) -> Result<Response<pb::Run>, Status> {
        let who = caller(&request)?;
        // The repair agents' own scope; an admin may start one too.
        if !(who.has(Scope::Repair) || who.has(Scope::Admin)) {
            return Err(Status::permission_denied("missing scope"));
        }
        let trace_id = trace_of(&request);
        let r = request.into_inner();
        let pipeline_id = parse_id("pipeline_id", &r.pipeline_id)?;
        let base_run_id = parse_id("base_run_id", &r.base_run_id)?;
        let change = r
            .change
            .ok_or_else(|| Status::invalid_argument("change is required"))?;
        let requested_by = format!(
            "trial ({})",
            requested_by(&r.requested_by, &who.subject)
                .chars()
                .take(180)
                .collect::<String>()
        );
        let run = crate::repairs::request_trial(
            &self.pool,
            &who.tenant_id,
            &requested_by,
            trace_id.as_deref(),
            pipeline_id,
            base_run_id,
            &change,
        )
        .await?;
        Ok(Response::new(run))
    }

    async fn list_pipeline_versions(
        &self,
        request: Request<pb::ListPipelineVersionsRequest>,
    ) -> Result<Response<pb::ListPipelineVersionsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let pipeline_id = parse_id("pipeline_id", &request.get_ref().pipeline_id)?;
        let versions =
            crate::repairs::list_versions(&self.pool, &who.tenant_id, pipeline_id).await?;
        Ok(Response::new(pb::ListPipelineVersionsResponse { versions }))
    }
}

const ROLLBACK_COLUMNS: &str = "id, table_name, snapshot_id, status, requested_by, requested_at, \
     finished_at, new_snapshot_id, rows, error";

fn rollback_from_row(row: &sqlx::postgres::PgRow) -> Result<pb::Rollback, sqlx::Error> {
    let status: String = row.try_get("status")?;
    let status = match status.as_str() {
        "requested" => pb::RollbackStatus::Requested,
        "done" => pb::RollbackStatus::Done,
        "failed" => pb::RollbackStatus::Failed,
        _ => pb::RollbackStatus::Unspecified,
    };
    let finished: Option<DateTime<Utc>> = row.try_get("finished_at")?;
    Ok(pb::Rollback {
        id: row.try_get::<Uuid, _>("id")?.to_string(),
        table: row.try_get("table_name")?,
        snapshot_id: row.try_get("snapshot_id")?,
        status: status as i32,
        requested_by: row.try_get("requested_by")?,
        requested_at: Some(timestamp(row.try_get("requested_at")?)),
        finished_at: finished.map(timestamp),
        new_snapshot_id: row.try_get("new_snapshot_id")?,
        rows: row.try_get("rows")?,
        error: row.try_get("error")?,
    })
}

/// The request id the gateway set, used as the trace id of the events a
/// request starts.
fn trace_of<T>(request: &Request<T>) -> Option<String> {
    request
        .metadata()
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .filter(|v| v.len() <= 100)
        .map(str::to_owned)
}

/// A page token: the last run's request time (microseconds) and id.
fn page_token(at: DateTime<Utc>, id: Uuid) -> String {
    format!("{}_{}", at.timestamp_micros(), id.simple())
}

#[allow(clippy::result_large_err)]
fn parse_page_token(token: &str) -> Result<(DateTime<Utc>, Uuid), Status> {
    let bad = || Status::invalid_argument("page_token is not valid");
    let (micros, id) = token.split_once('_').ok_or_else(bad)?;
    let at = micros
        .parse::<i64>()
        .ok()
        .and_then(DateTime::<Utc>::from_timestamp_micros)
        .ok_or_else(bad)?;
    let id = Uuid::parse_str(id).map_err(|_| bad())?;
    Ok((at, id))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn page_tokens_round_trip() {
        let at = DateTime::<Utc>::from_timestamp_micros(1_765_000_000_123_456).unwrap();
        let id = Uuid::now_v7();
        assert_eq!(parse_page_token(&page_token(at, id)).unwrap(), (at, id));
        assert!(parse_page_token("nope").is_err());
        assert!(parse_page_token("12_notauuid").is_err());
    }
}

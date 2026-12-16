//! gRPC handlers for quality. The tenant always comes from the signed
//! internal token, never from a request field.

use cdq_common::Scope;
use cdq_common::internal_auth::caller;
use cdq_common::pipeline::is_valid_ident;
use cdq_contracts::quality::v1 as pb;
use chrono::{DateTime, Utc};
use sqlx::{PgPool, Row};
use tonic::{Request, Response, Status};
use uuid::Uuid;

pub struct QualityGrpc {
    pool: PgPool,
}

impl QualityGrpc {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[tonic::async_trait]
impl pb::quality_service_server::QualityService for QualityGrpc {
    async fn list_rejects(
        &self,
        request: Request<pb::ListRejectsRequest>,
    ) -> Result<Response<pb::ListRejectsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let r = request.into_inner();
        if !is_valid_ident(&r.table) {
            return Err(Status::invalid_argument(
                "table must be a lower-case table name",
            ));
        }
        let limit = i64::from(if r.limit == 0 { 100 } else { r.limit.min(1000) });

        // The run to report on: the one asked for, or the table's latest
        // batch with rejects.
        let run_id: Option<Uuid> = match r.run_id.as_deref().map(str::trim) {
            Some(id) if !id.is_empty() => Some(
                Uuid::parse_str(id)
                    .map_err(|_| Status::invalid_argument("run_id is not a valid id"))?,
            ),
            _ => None,
        };
        let rows = sqlx::query(
            "SELECT run_id, table_name, source_row, failed_checks, row_data, rejected_at \
             FROM rejects WHERE tenant_id = $1 AND table_name = $2 \
             AND ($3::uuid IS NULL OR run_id = $3) \
             ORDER BY rejected_at DESC, run_id, source_row LIMIT $4",
        )
        .bind(&who.tenant_id)
        .bind(&r.table)
        .bind(run_id)
        .bind(limit)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?;

        let mut rejects = Vec::with_capacity(rows.len());
        for row in &rows {
            let at: DateTime<Utc> = row.try_get("rejected_at").map_err(db_error)?;
            let data: serde_json::Value = row.try_get("row_data").map_err(db_error)?;
            rejects.push(pb::Reject {
                run_id: row
                    .try_get::<Uuid, _>("run_id")
                    .map_err(db_error)?
                    .to_string(),
                table: row.try_get("table_name").map_err(db_error)?,
                source_row: row.try_get("source_row").map_err(db_error)?,
                failed_checks: row.try_get("failed_checks").map_err(db_error)?,
                row_json: data.to_string(),
                rejected_at: Some(prost_types::Timestamp {
                    seconds: at.timestamp(),
                    nanos: i32::try_from(at.timestamp_subsec_nanos()).unwrap_or(0),
                }),
            });
        }

        let report_run = run_id.or_else(|| {
            rejects
                .first()
                .and_then(|r| Uuid::parse_str(&r.run_id).ok())
        });
        let total_for_run: i64 = match report_run {
            Some(id) => sqlx::query_scalar(
                "SELECT rows_rejected FROM batch_results WHERE run_id = $1 AND tenant_id = $2",
            )
            .bind(id)
            .bind(&who.tenant_id)
            .fetch_optional(&self.pool)
            .await
            .map_err(db_error)?
            .unwrap_or(0),
            None => 0,
        };
        Ok(Response::new(pb::ListRejectsResponse {
            rejects,
            total_for_run,
        }))
    }

    async fn get_batch_result(
        &self,
        request: Request<pb::GetBatchResultRequest>,
    ) -> Result<Response<pb::BatchResult>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let run_id = Uuid::parse_str(request.get_ref().run_id.trim())
            .map_err(|_| Status::invalid_argument("run_id is not a valid id"))?;
        let row = sqlx::query(
            "SELECT table_name, rows_read, rows_passed, rows_rejected, passed, reason, \
             columns_seen, checked_at FROM batch_results WHERE run_id = $1 AND tenant_id = $2",
        )
        .bind(run_id)
        .bind(&who.tenant_id)
        .fetch_optional(&self.pool)
        .await
        .map_err(db_error)?
        .ok_or_else(|| Status::not_found("no checks were recorded for that run"))?;
        let checks = sqlx::query(
            "SELECT check_name, failed_rows FROM check_results WHERE run_id = $1 \
             ORDER BY check_name",
        )
        .bind(run_id)
        .fetch_all(&self.pool)
        .await
        .map_err(db_error)?
        .iter()
        .map(|r| {
            Ok(pb::CheckCount {
                check: r.try_get("check_name")?,
                failed_rows: r.try_get("failed_rows")?,
            })
        })
        .collect::<Result<Vec<_>, sqlx::Error>>()
        .map_err(db_error)?;
        let at: DateTime<Utc> = row.try_get("checked_at").map_err(db_error)?;
        Ok(Response::new(pb::BatchResult {
            run_id: run_id.to_string(),
            table: row.try_get("table_name").map_err(db_error)?,
            rows_read: row.try_get("rows_read").map_err(db_error)?,
            rows_passed: row.try_get("rows_passed").map_err(db_error)?,
            rows_rejected: row.try_get("rows_rejected").map_err(db_error)?,
            passed: row.try_get("passed").map_err(db_error)?,
            reason: row.try_get("reason").map_err(db_error)?,
            checks,
            columns_seen: row.try_get("columns_seen").map_err(db_error)?,
            checked_at: Some(prost_types::Timestamp {
                seconds: at.timestamp(),
                nanos: i32::try_from(at.timestamp_subsec_nanos()).unwrap_or(0),
            }),
        }))
    }
}

fn db_error(err: sqlx::Error) -> Status {
    tracing::error!(error = %err, "database error");
    Status::internal("database error")
}

//! HTTP routes.
//!
//! `/`, `/health`, `/query` and `/schema` behave as the Python server's did,
//! so the current CLI and tests work unchanged. `/v1/...` is the new API.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Json;
use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use cdq_common::{AuthContext, Scope};
use cdq_contracts::catalog::v1 as catalog_pb;
use cdq_contracts::quality::v1 as quality_pb;
use cdq_contracts::query::v1 as query_pb;
use http::HeaderMap;
use serde_json::{Map, Value, json};

use crate::AppState;
use crate::error::{ApiError, FieldError};
use crate::limits::read_body;
use crate::model::{AskRequest, QueryRequest, parse_json};
use crate::pipelines::{
    CreatePipeline, CreateSource, StartRollback, StartRun, alert_json, dead_letter_json,
    pipeline_json, reject_json, rollback_json, run_json, source_json,
};

type ApiResult = Result<Response, ApiError>;

pub async fn root() -> Json<Value> {
    Json(json!({ "message": "Custom Data Query Server is running." }))
}

/// The gateway's own identity for calls it makes for itself.
fn gateway_ctx(state: &AppState) -> AuthContext {
    AuthContext {
        tenant_id: state.settings.tenancy.default_tenant.clone(),
        subject: "gateway".into(),
        scopes: vec![Scope::Read],
    }
}

async fn query_status(state: &AppState) -> Option<query_pb::StatusResponse> {
    let request = state
        .internal(
            query_pb::StatusRequest {},
            &gateway_ctx(state),
            "query",
            None,
        )
        .ok()?;
    let mut client = state.query.clone();
    client
        .status(request)
        .await
        .ok()
        .map(tonic::Response::into_inner)
}

/// Liveness, with the same shape as the Python server: the record count when
/// data is loaded, 503 when it is not.
pub async fn health(State(state): State<Arc<AppState>>) -> Response {
    match query_status(&state).await {
        Some(s) if s.ready => Json(json!({ "status": "ok", "records": s.records })).into_response(),
        _ => (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({ "status": "unhealthy" })),
        )
            .into_response(),
    }
}

/// Readiness: data loaded, and the database reachable when one is set.
pub async fn ready(State(state): State<Arc<AppState>>) -> Response {
    let query_ready = query_status(&state).await.is_some_and(|s| s.ready);
    let db_ready = match &state.pool {
        Some(pool) => sqlx::query("SELECT 1").execute(pool).await.is_ok(),
        None => true,
    };
    let body = json!({
        "status": if query_ready && db_ready { "ready" } else { "not ready" },
        "query": query_ready,
        "database": if state.pool.is_some() { json!(db_ready) } else { Value::Null },
        "catalog": state.catalog.is_some(),
    });
    let code = if query_ready && db_ready {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    (code, Json(body)).into_response()
}

pub(crate) async fn authorize(
    state: &AppState,
    headers: &HeaderMap,
    scope: Scope,
) -> Result<AuthContext, ApiError> {
    let ctx = state.auth.authenticate(headers).await?;
    if ctx.has(scope) {
        Ok(ctx)
    } else {
        Err(ApiError::Forbidden)
    }
}

pub(crate) fn request_id(headers: &HeaderMap) -> Option<String> {
    headers
        .get("x-request-id")
        .and_then(|v| v.to_str().ok())
        .map(str::to_owned)
}

/// Lets the parity tests make the server fail mid-request, to check that
/// errors never leak internals. Only with `CDQ_ENABLE_TEST_FAULTS=true`.
fn maybe_fault(state: &AppState, headers: &HeaderMap) {
    if state.settings.test_faults
        && headers
            .get("x-cdq-test-fault")
            .is_some_and(|v| v.as_bytes() == b"panic")
    {
        panic!("test fault requested");
    }
}

pub async fn query(State(state): State<Arc<AppState>>, request: Request) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Read).await?;
    let body = read_body(body).await?;
    let req = parse_json::<QueryRequest>(&body)
        .and_then(QueryRequest::into_proto)
        .map_err(ApiError::Validation)?;
    maybe_fault(&state, &parts.headers);

    let (limit, offset) = (req.limit, req.offset);
    let grpc = state.internal(req, &ctx, "query", request_id(&parts.headers))?;
    let mut client = state.query.clone();
    let response = client.run_query(grpc).await?.into_inner();

    let data: Value = serde_json::from_slice(&response.rows_json).map_err(|err| {
        tracing::error!(error = %err, "query service sent invalid rows");
        ApiError::Internal
    })?;
    let returned = data.as_array().map_or(0, Vec::len) as u64;
    tracing::info!(total = response.total_matches, returned, "query answered");
    Ok(Json(json!({
        "data": data,
        "metadata": {
            "total_matches": response.total_matches,
            "returned": returned,
            "limit": limit,
            "offset": offset,
            "has_more": u64::from(offset) + returned < response.total_matches,
        }
    }))
    .into_response())
}

pub async fn schema(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    maybe_fault(&state, &headers);
    let grpc = state.internal(
        query_pb::DescribeTableRequest {},
        &ctx,
        "query",
        request_id(&headers),
    )?;
    let mut client = state.query.clone();
    let d = client.describe_table(grpc).await?.into_inner();

    let mut values = Map::new();
    for column in ["department", "status", "role"] {
        let list = d
            .values
            .get(column)
            .map(|l| l.values.clone())
            .unwrap_or_default();
        values.insert(column.into(), json!(list));
    }
    let mut info = Map::new();
    info.insert("columns".into(), json!(d.columns));
    info.insert("records".into(), json!(d.records));
    info.insert("values".into(), Value::Object(values));
    if let (Some(min), Some(max)) = (&d.join_date_min, &d.join_date_max) {
        info.insert("join_date_range".into(), json!({ "min": min, "max": max }));
    }
    if let (Some(min), Some(max)) = (d.project_hours_min, d.project_hours_max) {
        // Always floats, as the Python server sent them.
        let float = |x: f64| serde_json::Number::from_f64(x).map_or(Value::Null, Value::Number);
        info.insert(
            "project_hours_range".into(),
            json!({ "min": float(min), "max": float(max) }),
        );
    }
    Ok(Json(Value::Object(info)).into_response())
}

pub(crate) fn catalog(
    state: &AppState,
) -> Result<
    cdq_contracts::catalog::v1::catalog_service_client::CatalogServiceClient<
        tonic::transport::Channel,
    >,
    ApiError,
> {
    state.catalog.clone().ok_or(ApiError::Unavailable(
        "Pipelines are not configured on this server",
    ))
}

pub(crate) fn client_ip(
    headers: &HeaderMap,
    connect: Option<&ConnectInfo<SocketAddr>>,
    trust: bool,
) -> Option<String> {
    if trust
        && let Some(ip) = headers
            .get("x-forwarded-for")
            .and_then(|v| v.to_str().ok())
            .and_then(|v| v.split(',').next())
    {
        return Some(ip.trim().to_string());
    }
    connect.map(|c| c.0.ip().to_string())
}

pub async fn create_source(State(state): State<Arc<AppState>>, request: Request) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Admin).await?;
    let body = read_body(body).await?;
    let req = parse_json::<CreateSource>(&body).map_err(ApiError::Validation)?;
    let grpc = state.internal(
        req.into_proto(),
        &ctx,
        "catalog",
        request_id(&parts.headers),
    )?;
    let source = catalog(&state)?.create_source(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state
        .audit(&ctx, "source.create", Some(&source.id), ip)
        .await;
    Ok((StatusCode::CREATED, Json(source_json(&source))).into_response())
}

pub async fn create_pipeline(State(state): State<Arc<AppState>>, request: Request) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Admin).await?;
    let body = read_body(body).await?;
    let req = parse_json::<CreatePipeline>(&body).map_err(ApiError::Validation)?;
    let grpc = state.internal(
        req.into_proto(),
        &ctx,
        "catalog",
        request_id(&parts.headers),
    )?;
    let pipeline = catalog(&state)?.create_pipeline(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state
        .audit(&ctx, "pipeline.create", Some(&pipeline.id), ip)
        .await;
    Ok((StatusCode::CREATED, Json(pipeline_json(&pipeline))).into_response())
}

pub(crate) fn check_id(id: &str, field: &str) -> Result<(), ApiError> {
    uuid::Uuid::parse_str(id).map(|_| ()).map_err(|_| {
        ApiError::Validation(vec![FieldError {
            loc: vec!["path".into(), field.into()],
            msg: "Input should be a valid UUID".into(),
            kind: "uuid_parsing",
        }])
    })
}

/// Starts a run. The optional body asks for a backfill:
/// `{"backfill": true, "from": "...", "to": "..."}`.
pub async fn request_run(
    State(state): State<Arc<AppState>>,
    Path(pipeline_id): Path<String>,
    request: Request,
) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Run).await?;
    check_id(&pipeline_id, "pipeline_id")?;
    let body = read_body(body).await?;
    let start = parse_json::<StartRun>(&body).map_err(ApiError::Validation)?;
    let req = catalog_pb::RequestRunRequest {
        pipeline_id,
        requested_by: ctx.subject.clone(),
        backfill: start.backfill,
        backfill_from: start.from,
        backfill_to: start.to,
    };
    let grpc = state.internal(req, &ctx, "catalog", request_id(&parts.headers))?;
    let run = catalog(&state)?.request_run(grpc).await?.into_inner();
    Ok((StatusCode::ACCEPTED, Json(run_json(&run))).into_response())
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RunsQuery {
    pipeline_id: Option<String>,
    status: Option<String>,
    limit: Option<u32>,
    page_token: Option<String>,
}

/// Run history, newest first. Pass `next_page_token` back as `page_token`
/// for the next page.
pub async fn list_runs(
    State(state): State<Arc<AppState>>,
    query: Result<Query<RunsQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    let Query(query) = query.map_err(|_| {
        query_error("Use pipeline_id, status, limit (1 to 200) and page_token only")
    })?;
    if let Some(id) = &query.pipeline_id {
        check_id(id, "pipeline_id")?;
    }
    let grpc = state.internal(
        catalog_pb::ListRunsRequest {
            pipeline_id: query.pipeline_id,
            status: query.status,
            limit: i32::try_from(query.limit.unwrap_or(50).clamp(1, 200)).unwrap_or(50),
            page_token: query.page_token,
        },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let out = catalog(&state)?.list_runs(grpc).await?.into_inner();
    let runs: Vec<Value> = out.runs.iter().map(run_json).collect();
    Ok(Json(json!({ "runs": runs, "next_page_token": out.next_page_token })).into_response())
}

/// Starts a new try of a failed run.
pub async fn retry_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Run).await?;
    check_id(&run_id, "run_id")?;
    let grpc = state.internal(
        catalog_pb::RetryRunRequest {
            run_id,
            requested_by: ctx.subject.clone(),
        },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let run = catalog(&state)?.retry_run(grpc).await?.into_inner();
    Ok((StatusCode::ACCEPTED, Json(run_json(&run))).into_response())
}

pub async fn list_pipelines(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    let grpc = state.internal(
        catalog_pb::ListPipelinesRequest {},
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let out = catalog(&state)?.list_pipelines(grpc).await?.into_inner();
    let pipelines: Vec<Value> = out.pipelines.iter().map(pipeline_json).collect();
    Ok(Json(json!({ "pipelines": pipelines })).into_response())
}

pub async fn get_pipeline(
    State(state): State<Arc<AppState>>,
    Path(pipeline_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    check_id(&pipeline_id, "pipeline_id")?;
    let grpc = state.internal(
        catalog_pb::GetPipelineRequest { pipeline_id },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let pipeline = catalog(&state)?.get_pipeline(grpc).await?.into_inner();
    Ok(Json(pipeline_json(&pipeline)).into_response())
}

/// Puts a table back to a snapshot one of its runs made. Answers at once;
/// follow `GET /v1/rollbacks/{id}` for the outcome.
pub async fn request_rollback(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    request: Request,
) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Admin).await?;
    check_table(&table)?;
    let body = read_body(body).await?;
    let req = parse_json::<StartRollback>(&body).map_err(ApiError::Validation)?;
    let grpc = state.internal(
        catalog_pb::RequestRollbackRequest {
            table: table.clone(),
            snapshot_id: req.snapshot_id,
            requested_by: ctx.subject.clone(),
        },
        &ctx,
        "catalog",
        request_id(&parts.headers),
    )?;
    let rollback = catalog(&state)?.request_rollback(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state
        .audit(
            &ctx,
            "table.rollback",
            Some(&format!("{table}@{}", req.snapshot_id)),
            ip,
        )
        .await;
    Ok((StatusCode::ACCEPTED, Json(rollback_json(&rollback))).into_response())
}

pub async fn get_rollback(
    State(state): State<Arc<AppState>>,
    Path(rollback_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    check_id(&rollback_id, "rollback_id")?;
    let grpc = state.internal(
        catalog_pb::GetRollbackRequest { rollback_id },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let rollback = catalog(&state)?.get_rollback(grpc).await?.into_inner();
    Ok(Json(rollback_json(&rollback)).into_response())
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitQuery {
    limit: Option<u32>,
}

fn limit_of(
    query: Result<Query<LimitQuery>, axum::extract::rejection::QueryRejection>,
) -> Result<i32, ApiError> {
    let Query(query) = query.map_err(|_| query_error("Use limit (1 to 200) only"))?;
    Ok(i32::try_from(query.limit.unwrap_or(50).clamp(1, 200)).unwrap_or(50))
}

/// Events that failed every delivery and were set aside.
pub async fn list_dead_letters(
    State(state): State<Arc<AppState>>,
    query: Result<Query<LimitQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Admin).await?;
    let limit = limit_of(query)?;
    let grpc = state.internal(
        catalog_pb::ListDeadLettersRequest { limit },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let out = catalog(&state)?.list_dead_letters(grpc).await?.into_inner();
    let items: Vec<Value> = out.dead_letters.iter().map(dead_letter_json).collect();
    Ok(Json(json!({ "dead_letters": items })).into_response())
}

pub async fn list_alerts(
    State(state): State<Arc<AppState>>,
    query: Result<Query<LimitQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Admin).await?;
    let limit = limit_of(query)?;
    let grpc = state.internal(
        catalog_pb::ListAlertsRequest { limit },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let out = catalog(&state)?.list_alerts(grpc).await?.into_inner();
    let items: Vec<Value> = out.alerts.iter().map(alert_json).collect();
    Ok(Json(json!({ "alerts": items })).into_response())
}

/// `POST /v1/ask`: answers a question with one checked SELECT, or runs SQL
/// an earlier answer returned. Every question is audited: who asked, from
/// where, the question, the SQL and whether it was answered or refused.
pub async fn ask(State(state): State<Arc<AppState>>, request: Request) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Read).await?;
    state
        .ask_limiter
        .check(&format!("{}\u{0}{}", ctx.tenant_id, ctx.subject))?;
    let body = read_body(body).await?;
    let req = parse_json::<AskRequest>(&body)
        .and_then(AskRequest::into_proto)
        .map_err(ApiError::Validation)?;
    let mut client = state.ask.clone().ok_or(ApiError::Unavailable(
        "Questions are not configured on this server; /v1/query still works",
    ))?;
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    let (question, sent_sql, limit, offset) =
        (req.question.clone(), req.sql.clone(), req.limit, req.offset);
    let grpc = state.internal(req, &ctx, "ask", request_id(&parts.headers))?;

    let answer = match client.ask(grpc).await {
        Ok(answer) => answer.into_inner(),
        Err(status) => {
            let (outcome, reason, sql, model) = if status.code() == tonic::Code::FailedPrecondition
            {
                let refusal = <cdq_contracts::ask::v1::AskRefusal as prost::Message>::decode(
                    status.details(),
                )
                .unwrap_or_default();
                ("refused", refusal.reason, Some(refusal.sql), refusal.model)
            } else {
                (
                    "failed",
                    format!("{:?}", status.code()),
                    sent_sql.clone(),
                    String::new(),
                )
            };
            state
                .audit_detail(
                    &ctx,
                    "ask",
                    None,
                    ip,
                    json!({
                        "question": question,
                        "sql": sql,
                        "outcome": outcome,
                        "reason": reason,
                        "model": (!model.is_empty()).then_some(model),
                    }),
                )
                .await;
            return Err(match status.code() {
                tonic::Code::FailedPrecondition => ApiError::Refused {
                    reason,
                    message: status.message().to_string(),
                },
                tonic::Code::Unavailable => ApiError::Unavailable(
                    "Questions cannot be answered right now; /v1/query still works",
                ),
                _ => ApiError::from(status),
            });
        }
    };

    let data: Value = serde_json::from_slice(&answer.rows_json).map_err(|err| {
        tracing::error!(error = %err, "ask service sent invalid rows");
        ApiError::Internal
    })?;
    let returned = data.as_array().map_or(0, Vec::len) as u64;
    state
        .audit_detail(
            &ctx,
            "ask",
            None,
            ip,
            json!({
                "question": question,
                "sql": answer.sql,
                "outcome": "answered",
                "rows": answer.total_rows,
                "masked_columns": answer.masked_columns,
                "model": (!answer.model.is_empty()).then_some(&answer.model),
            }),
        )
        .await;
    Ok(Json(json!({
        "question": question,
        "sql": answer.sql,
        "columns": answer.columns,
        "data": data,
        "metadata": {
            "total_matches": answer.total_rows,
            "returned": returned,
            "limit": limit,
            "offset": offset,
            "has_more": u64::from(offset) + returned < answer.total_rows,
            "capped": answer.capped,
        },
        "masked_columns": answer.masked_columns,
        "tables": answer.tables,
        "model": (!answer.model.is_empty()).then_some(answer.model),
        // The data is the loaded file until the lake serves this path.
        "snapshot_id": Value::Null,
    }))
    .into_response())
}

/// `GET /v1/audit`: the tenant's latest audit entries, newest first. Admin
/// scope; needs `DATABASE_URL`.
/// One audit entry: id, at, actor, action, target, source_ip, detail.
type AuditRow = (
    i64,
    chrono::DateTime<chrono::Utc>,
    String,
    String,
    Option<String>,
    Option<String>,
    Value,
);

pub async fn list_audit(
    State(state): State<Arc<AppState>>,
    query: Result<Query<LimitQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Admin).await?;
    let limit = limit_of(query)?;
    let pool = state.pool.as_ref().ok_or(ApiError::Unavailable(
        "The audit log needs a database on this server",
    ))?;
    let rows: Vec<AuditRow> = sqlx::query_as(
        "SELECT id, at, actor, action, target, source_ip, detail FROM audit_log \
             WHERE tenant_id = $1 ORDER BY at DESC, id DESC LIMIT $2",
    )
    .bind(&ctx.tenant_id)
    .bind(i64::from(limit))
    .fetch_all(pool)
    .await
    .map_err(|err| {
        tracing::error!(error = %err, "could not read the audit log");
        ApiError::Internal
    })?;
    let entries: Vec<Value> = rows
        .into_iter()
        .map(|(id, at, actor, action, target, source_ip, detail)| {
            json!({
                "id": id,
                "at": at.to_rfc3339(),
                "actor": actor,
                "action": action,
                "target": target,
                "source_ip": source_ip,
                "detail": detail,
            })
        })
        .collect();
    Ok(Json(json!({ "entries": entries })).into_response())
}

/// Prometheus metrics, only when `METRICS_TOKEN` is set and sent as a
/// bearer token. Otherwise the route does not exist.
pub async fn metrics(State(state): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    let Some(token) = &state.settings.metrics_token else {
        return not_found().await;
    };
    let sent = headers
        .get(http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .unwrap_or("");
    let same: bool = subtle_eq(sent.as_bytes(), token.as_bytes());
    if !same {
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "detail": "A valid metrics token is required" })),
        )
            .into_response();
    }
    (
        [(http::header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        cdq_common::telemetry::metrics_handle().render(),
    )
        .into_response()
}

/// Compares two byte strings in time that does not depend on where they
/// differ.
fn subtle_eq(a: &[u8], b: &[u8]) -> bool {
    use sha2::Digest;
    let (a, b) = (sha2::Sha256::digest(a), sha2::Sha256::digest(b));
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

pub(crate) fn query_error(msg: &str) -> ApiError {
    ApiError::Validation(vec![FieldError {
        loc: vec!["query".into()],
        msg: msg.into(),
        kind: "value_error",
    }])
}

fn check_table(table: &str) -> Result<(), ApiError> {
    if cdq_common::pipeline::is_valid_ident(table) {
        Ok(())
    } else {
        Err(ApiError::Validation(vec![FieldError {
            loc: vec!["path".into(), "table".into()],
            msg: "Table names are lower-case letters, digits and underscores".into(),
            kind: "value_error",
        }]))
    }
}

pub async fn get_run(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    check_id(&run_id, "run_id")?;
    let grpc = state.internal(
        catalog_pb::GetRunRequest { run_id },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let run = catalog(&state)?.get_run(grpc).await?.into_inner();
    Ok(Json(run_json(&run)).into_response())
}

#[derive(Debug, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RejectsQuery {
    run_id: Option<String>,
    limit: Option<u32>,
}

/// Rows a table's pipeline rejected, newest first, with the failed checks.
pub async fn list_rejects(
    State(state): State<Arc<AppState>>,
    Path(table): Path<String>,
    query: Result<Query<RejectsQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    let Query(query) = query.map_err(|_| query_error("Use run_id and limit (1 to 1000) only"))?;
    check_table(&table)?;
    if let Some(run_id) = &query.run_id {
        check_id(run_id, "run_id")?;
    }
    let mut client = state.quality.clone().ok_or(ApiError::Unavailable(
        "Data quality is not configured on this server",
    ))?;
    let grpc = state.internal(
        quality_pb::ListRejectsRequest {
            table,
            run_id: query.run_id,
            limit: query.limit.unwrap_or(100).clamp(1, 1000),
        },
        &ctx,
        "quality",
        request_id(&headers),
    )?;
    let out = client.list_rejects(grpc).await?.into_inner();
    let rejects: Vec<Value> = out.rejects.iter().map(reject_json).collect();
    Ok(Json(json!({ "rejects": rejects, "total_for_run": out.total_for_run })).into_response())
}

/// Starts every pipeline run whose schedule is due. Called by a timer such
/// as the GitHub Actions cron workflow. Safe to call often.
pub async fn run_due(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Run).await?;
    let grpc = state.internal(
        catalog_pb::StartDueRunsRequest {
            requested_by: ctx.subject.clone(),
        },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let out = catalog(&state)?.start_due_runs(grpc).await?.into_inner();
    let runs: Vec<Value> = out.started.iter().map(run_json).collect();
    Ok(Json(json!({ "started": runs })).into_response())
}

pub async fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "detail": "Not Found" })),
    )
        .into_response()
}

pub async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        Json(json!({ "detail": "Method Not Allowed" })),
    )
        .into_response()
}

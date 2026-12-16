//! Phase 4 routes: trial runs, config versions, repair incidents and their
//! approval, and the repair agents' settings.
//!
//! Scopes: reading incidents, checks and versions needs `read`; starting a
//! trial needs `repair` (the agents' own scope) or `admin`; approving or
//! rejecting a fix and changing the agents' settings need `admin`, so the
//! agents can never approve their own fixes.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use cdq_common::Scope;
use cdq_contracts::agents::v1 as agents_pb;
use cdq_contracts::catalog::v1 as catalog_pb;
use cdq_contracts::quality::v1 as quality_pb;
use http::HeaderMap;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::AppState;
use crate::error::ApiError;
use crate::limits::read_body;
use crate::model::parse_json;
use crate::pipelines::{StartTrial, batch_result_json, run_json, version_json};
use crate::routes::{authorize, catalog, check_id, client_ip, query_error, request_id};

type ApiResult = Result<Response, ApiError>;

fn agents(
    state: &AppState,
) -> Result<
    agents_pb::agents_service_client::AgentsServiceClient<tonic::transport::Channel>,
    ApiError,
> {
    state.agents.clone().ok_or(ApiError::Unavailable(
        "Repair agents are not configured on this server",
    ))
}

fn time(ts: Option<&prost_types::Timestamp>) -> Value {
    ts.and_then(|t| {
        chrono::DateTime::from_timestamp(t.seconds, u32::try_from(t.nanos).unwrap_or(0))
    })
    .map_or(Value::Null, |t| Value::String(t.to_rfc3339()))
}

/// `GET /v1/whoami`: the tenant, subject and scopes of the key presented.
/// The agents service calls it at start and refuses a key that could run
/// pipelines or approve fixes.
pub async fn whoami(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let ctx = state.auth.authenticate(&headers).await?;
    let scopes: Vec<&str> = ctx.scopes.iter().map(|s| s.as_str()).collect();
    Ok(Json(json!({
        "tenant": ctx.tenant_id,
        "subject": ctx.subject,
        "scopes": scopes,
    }))
    .into_response())
}

/// `GET /v1/runs/{id}/checks`: how a run's batch fared against its checks,
/// with the column names it arrived with.
pub async fn run_checks(
    State(state): State<Arc<AppState>>,
    Path(run_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    check_id(&run_id, "run_id")?;
    let mut client = state.quality.clone().ok_or(ApiError::Unavailable(
        "Data quality is not configured on this server",
    ))?;
    let grpc = state.internal(
        quality_pb::GetBatchResultRequest { run_id },
        &ctx,
        "quality",
        request_id(&headers),
    )?;
    let out = client.get_batch_result(grpc).await?.into_inner();
    Ok(Json(batch_result_json(&out)).into_response())
}

/// `POST /v1/pipelines/{id}/trials`: tries a config change on a copy.
pub async fn start_trial(
    State(state): State<Arc<AppState>>,
    Path(pipeline_id): Path<String>,
    request: Request,
) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = state.auth.authenticate(&parts.headers).await?;
    if !(ctx.has(Scope::Repair) || ctx.has(Scope::Admin)) {
        return Err(ApiError::Forbidden);
    }
    check_id(&pipeline_id, "pipeline_id")?;
    let body = read_body(body).await?;
    let req = parse_json::<StartTrial>(&body).map_err(ApiError::Validation)?;
    check_id(&req.base_run_id, "base_run_id")?;
    let grpc = state.internal(
        catalog_pb::RequestTrialRequest {
            pipeline_id: pipeline_id.clone(),
            base_run_id: req.base_run_id,
            change: Some(req.change.into_proto()),
            requested_by: ctx.subject.clone(),
        },
        &ctx,
        "catalog",
        request_id(&parts.headers),
    )?;
    let run = catalog(&state)?.request_trial(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state
        .audit_detail(
            &ctx,
            "trial.start",
            Some(&run.id),
            ip,
            json!({ "pipeline_id": pipeline_id }),
        )
        .await;
    Ok((StatusCode::ACCEPTED, Json(run_json(&run))).into_response())
}

/// `GET /v1/pipelines/{id}/versions`: every config version, newest first.
pub async fn list_versions(
    State(state): State<Arc<AppState>>,
    Path(pipeline_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    check_id(&pipeline_id, "pipeline_id")?;
    let grpc = state.internal(
        catalog_pb::ListPipelineVersionsRequest { pipeline_id },
        &ctx,
        "catalog",
        request_id(&headers),
    )?;
    let out = catalog(&state)?
        .list_pipeline_versions(grpc)
        .await?
        .into_inner();
    let versions: Vec<Value> = out.versions.iter().map(version_json).collect();
    Ok(Json(json!({ "versions": versions })).into_response())
}

pub fn incident_json(i: &agents_pb::Incident) -> Value {
    let evidence: Vec<Value> = i
        .evidence
        .iter()
        .map(|e| {
            json!({
                "seq": e.seq,
                "agent": e.agent,
                "claim": e.claim,
                "evidence_ids": e.evidence_ids,
                "tool_calls": e.tool_calls,
                "model": e.model,
                "prompt_version": e.prompt_version,
                "confidence": e.confidence,
                "created_at": time(e.created_at.as_ref()),
            })
        })
        .collect();
    let fix = i.fix.as_ref().map(|f| {
        json!({
            "kind": f.kind,
            "summary": f.summary,
            "change": serde_json::from_str::<Value>(&f.change_json).unwrap_or(Value::Null),
            "base_version": f.base_version,
            "trial_run_id": f.trial_run_id,
            "trial_state": f.trial_state,
            "trial_reason": f.trial_reason,
        })
    });
    json!({
        "id": i.id,
        "pipeline_id": i.pipeline_id,
        "run_id": i.run_id,
        "trigger": i.trigger,
        "state": i.state,
        "severity": i.severity,
        "cause": i.cause,
        "summary": i.summary,
        "handover_reason": i.handover_reason,
        "fix": fix,
        "evidence": evidence,
        "model_calls": i.model_calls,
        "trial_runs": i.trial_runs,
        "decided_by": i.decided_by,
        "applied_version": i.applied_version,
        "repair_run_id": i.repair_run_id,
        "created_at": time(i.created_at.as_ref()),
        "updated_at": time(i.updated_at.as_ref()),
    })
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IncidentsQuery {
    state: Option<String>,
    pipeline_id: Option<String>,
    limit: Option<u32>,
}

/// `GET /v1/incidents`: the tenant's repair incidents, newest first.
pub async fn list_incidents(
    State(state): State<Arc<AppState>>,
    query: Result<Query<IncidentsQuery>, axum::extract::rejection::QueryRejection>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    let Query(query) =
        query.map_err(|_| query_error("Use state, pipeline_id and limit (1 to 200) only"))?;
    if let Some(p) = &query.pipeline_id {
        check_id(p, "pipeline_id")?;
    }
    let grpc = state.internal(
        agents_pb::ListIncidentsRequest {
            state: query.state.unwrap_or_default(),
            pipeline_id: query.pipeline_id.unwrap_or_default(),
            limit: query.limit.unwrap_or(50).clamp(1, 200),
        },
        &ctx,
        "agents",
        request_id(&headers),
    )?;
    let out = agents(&state)?.list_incidents(grpc).await?.into_inner();
    let items: Vec<Value> = out.incidents.iter().map(incident_json).collect();
    Ok(Json(json!({ "incidents": items })).into_response())
}

/// `GET /v1/incidents/{id}`: one incident with its whole evidence ledger.
pub async fn get_incident(
    State(state): State<Arc<AppState>>,
    Path(incident_id): Path<String>,
    headers: HeaderMap,
) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Read).await?;
    check_id(&incident_id, "incident_id")?;
    let grpc = state.internal(
        agents_pb::GetIncidentRequest { incident_id },
        &ctx,
        "agents",
        request_id(&headers),
    )?;
    let out = agents(&state)?.get_incident(grpc).await?.into_inner();
    Ok(Json(incident_json(&out)).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Approve {
    /// Run the pipeline again once the fix is applied (default true).
    pub rerun: Option<bool>,
}

/// `POST /v1/incidents/{id}/approve`: applies the proposed fix. Admin only.
pub async fn approve_incident(
    State(state): State<Arc<AppState>>,
    Path(incident_id): Path<String>,
    request: Request,
) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Admin).await?;
    check_id(&incident_id, "incident_id")?;
    let body = read_body(body).await?;
    let req = parse_json::<Approve>(&body).map_err(ApiError::Validation)?;
    let grpc = state.internal(
        agents_pb::ApproveFixRequest {
            incident_id: incident_id.clone(),
            approved_by: ctx.subject.clone(),
            rerun: req.rerun.unwrap_or(true),
        },
        &ctx,
        "agents",
        request_id(&parts.headers),
    )?;
    let out = agents(&state)?.approve_fix(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state
        .audit(&ctx, "incident.approve", Some(&incident_id), ip)
        .await;
    Ok(Json(incident_json(&out)).into_response())
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Reject {
    #[serde(default)]
    pub reason: String,
}

/// `POST /v1/incidents/{id}/reject`: turns the proposed fix down. Admin only.
pub async fn reject_incident(
    State(state): State<Arc<AppState>>,
    Path(incident_id): Path<String>,
    request: Request,
) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Admin).await?;
    check_id(&incident_id, "incident_id")?;
    let body = read_body(body).await?;
    let req = parse_json::<Reject>(&body).map_err(ApiError::Validation)?;
    if req.reason.chars().count() > 500 {
        return Err(query_error("reason is at most 500 characters"));
    }
    let grpc = state.internal(
        agents_pb::RejectFixRequest {
            incident_id: incident_id.clone(),
            rejected_by: ctx.subject.clone(),
            reason: req.reason,
        },
        &ctx,
        "agents",
        request_id(&parts.headers),
    )?;
    let out = agents(&state)?.reject_fix(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state
        .audit(&ctx, "incident.reject", Some(&incident_id), ip)
        .await;
    Ok(Json(incident_json(&out)).into_response())
}

fn settings_json(s: &agents_pb::AgentSettings) -> Value {
    json!({
        "auto_apply": s.auto_apply,
        "max_model_calls_per_incident": s.max_model_calls_per_incident,
        "max_tokens_per_incident": s.max_tokens_per_incident,
        "max_trials_per_incident": s.max_trials_per_incident,
        "max_incidents_per_day": s.max_incidents_per_day,
        "max_trials_per_day": s.max_trials_per_day,
    })
}

/// `GET /v1/agents/settings`: the tenant's repair settings. Admin only.
pub async fn get_settings(State(state): State<Arc<AppState>>, headers: HeaderMap) -> ApiResult {
    let ctx = authorize(&state, &headers, Scope::Admin).await?;
    let grpc = state.internal(
        agents_pb::GetSettingsRequest {},
        &ctx,
        "agents",
        request_id(&headers),
    )?;
    let out = agents(&state)?.get_settings(grpc).await?.into_inner();
    Ok(Json(settings_json(&out)).into_response())
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PutSettings {
    #[serde(default)]
    pub auto_apply: Vec<String>,
    pub max_model_calls_per_incident: i32,
    pub max_tokens_per_incident: i32,
    pub max_trials_per_incident: i32,
    pub max_incidents_per_day: i32,
    pub max_trials_per_day: i32,
}

/// `PUT /v1/agents/settings`: changes the tenant's repair settings. Admin
/// only. The agents service checks the values.
pub async fn put_settings(State(state): State<Arc<AppState>>, request: Request) -> ApiResult {
    let (parts, body) = request.into_parts();
    let ctx = authorize(&state, &parts.headers, Scope::Admin).await?;
    let body = read_body(body).await?;
    let req = parse_json::<PutSettings>(&body).map_err(ApiError::Validation)?;
    let grpc = state.internal(
        agents_pb::UpdateSettingsRequest {
            settings: Some(agents_pb::AgentSettings {
                auto_apply: req.auto_apply,
                max_model_calls_per_incident: req.max_model_calls_per_incident,
                max_tokens_per_incident: req.max_tokens_per_incident,
                max_trials_per_incident: req.max_trials_per_incident,
                max_incidents_per_day: req.max_incidents_per_day,
                max_trials_per_day: req.max_trials_per_day,
            }),
            updated_by: ctx.subject.clone(),
        },
        &ctx,
        "agents",
        request_id(&parts.headers),
    )?;
    let out = agents(&state)?.update_settings(grpc).await?.into_inner();
    let ip = client_ip(
        &parts.headers,
        parts.extensions.get(),
        state.settings.trust_proxy_headers,
    );
    state.audit(&ctx, "agents.settings", None, ip).await;
    Ok(Json(settings_json(&out)).into_response())
}

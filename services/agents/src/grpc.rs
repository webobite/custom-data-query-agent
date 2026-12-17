//! The agents' gRPC service, called only by the gateway with a signed
//! internal token. Reading needs `read`; approving, rejecting and changing
//! settings need `admin`, which the agents' own key never has.

use std::sync::Arc;

use cdq_common::Scope;
use cdq_common::internal_auth::caller;
use cdq_contracts::agents::v1 as pb;
use chrono::{DateTime, Utc};
use tonic::{Request, Response, Status};
use uuid::Uuid;

use crate::engine::{Engine, EvidenceRow, IncidentRow, Limits, db_status};

pub struct AgentsGrpc {
    engine: Arc<Engine>,
}

impl AgentsGrpc {
    pub fn new(engine: Arc<Engine>) -> Self {
        Self { engine }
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

pub fn incident_proto(inc: &IncidentRow, evidence: &[EvidenceRow]) -> pb::Incident {
    let fix = inc.current().map(|c| pb::ProposedFix {
        kind: c.kind,
        summary: c.summary,
        change_json: serde_json::to_string(&c.change).unwrap_or_default(),
        base_version: inc.base_version.unwrap_or_default(),
        trial_run_id: inc.trial_run_id.map(|t| t.to_string()).unwrap_or_default(),
        trial_state: inc.trial_state.clone().unwrap_or_default(),
        trial_reason: inc.trial_reason.clone(),
    });
    pb::Incident {
        id: inc.id.to_string(),
        pipeline_id: inc.pipeline_id.to_string(),
        run_id: inc.run_id.to_string(),
        trigger: inc.trigger.clone(),
        state: inc.state.clone(),
        severity: inc.severity.clone(),
        cause: inc.cause.clone(),
        summary: inc.summary.clone(),
        handover_reason: inc.handover_reason.clone(),
        fix,
        evidence: evidence
            .iter()
            .map(|e| pb::Evidence {
                seq: e.seq,
                agent: e.agent.clone(),
                claim: e.claim.clone(),
                evidence_ids: e.evidence_ids.clone(),
                tool_calls: e.tool_calls.clone(),
                model: e.model.clone(),
                prompt_version: e.prompt_version.clone(),
                confidence: e.confidence,
                created_at: Some(timestamp(e.created_at)),
            })
            .collect(),
        model_calls: inc.model_calls,
        trial_runs: inc.trial_runs,
        decided_by: inc.decided_by.clone(),
        applied_version: inc.applied_version.map(|v| v.to_string()),
        repair_run_id: inc.repair_run_id.map(|r| r.to_string()),
        created_at: Some(timestamp(inc.created_at)),
        updated_at: Some(timestamp(inc.updated_at)),
    }
}

fn settings_proto(l: &Limits) -> pb::AgentSettings {
    pb::AgentSettings {
        auto_apply: l.auto_apply.clone(),
        max_model_calls_per_incident: l.max_model_calls_per_incident,
        max_tokens_per_incident: l.max_tokens_per_incident,
        max_trials_per_incident: l.max_trials_per_incident,
        max_incidents_per_day: l.max_incidents_per_day,
        max_trials_per_day: l.max_trials_per_day,
    }
}

const STATES: [&str; 9] = [
    "open",
    "triaged",
    "investigated",
    "trial_running",
    "awaiting_approval",
    "approved",
    "applied",
    "handed_over",
    "rejected",
];

impl AgentsGrpc {
    async fn one(&self, tenant: &str, id: Uuid) -> Result<pb::Incident, Status> {
        let (inc, evidence) = self
            .engine
            .incident(tenant, id)
            .await
            .map_err(db_status)?
            .ok_or_else(|| Status::not_found("incident not found"))?;
        Ok(incident_proto(&inc, &evidence))
    }
}

#[tonic::async_trait]
impl pb::agents_service_server::AgentsService for AgentsGrpc {
    async fn list_incidents(
        &self,
        request: Request<pb::ListIncidentsRequest>,
    ) -> Result<Response<pb::ListIncidentsResponse>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let req = request.into_inner();
        let state = req.state.trim();
        if !state.is_empty() && !STATES.contains(&state) {
            return Err(Status::invalid_argument(format!(
                "state must be one of {}",
                STATES.join(", ")
            )));
        }
        let pipeline = if req.pipeline_id.trim().is_empty() {
            None
        } else {
            Some(parse_id("pipeline_id", &req.pipeline_id)?)
        };
        let limit = i64::from(req.limit.clamp(1, 200));
        let rows: Vec<IncidentRow> = sqlx::query_as(
            "SELECT * FROM incidents WHERE tenant_id = $1 AND ($2 = '' OR state = $2) \
             AND ($3::uuid IS NULL OR pipeline_id = $3) ORDER BY created_at DESC LIMIT $4",
        )
        .bind(&who.tenant_id)
        .bind(state)
        .bind(pipeline)
        .bind(limit)
        .fetch_all(self.engine.pool())
        .await
        .map_err(db_status)?;
        Ok(Response::new(pb::ListIncidentsResponse {
            incidents: rows.iter().map(|i| incident_proto(i, &[])).collect(),
        }))
    }

    async fn get_incident(
        &self,
        request: Request<pb::GetIncidentRequest>,
    ) -> Result<Response<pb::Incident>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Read)?;
        let id = parse_id("incident_id", &request.get_ref().incident_id)?;
        Ok(Response::new(self.one(&who.tenant_id, id).await?))
    }

    async fn approve_fix(
        &self,
        request: Request<pb::ApproveFixRequest>,
    ) -> Result<Response<pb::Incident>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let req = request.into_inner();
        let id = parse_id("incident_id", &req.incident_id)?;
        let by = if req.approved_by.trim().is_empty() {
            who.subject.clone()
        } else {
            req.approved_by
        };
        if by.starts_with("auto:") {
            return Err(Status::invalid_argument(
                "approved_by cannot start with auto:",
            ));
        }
        self.engine
            .approve(&who.tenant_id, id, &by, req.rerun)
            .await?;
        Ok(Response::new(self.one(&who.tenant_id, id).await?))
    }

    async fn reject_fix(
        &self,
        request: Request<pb::RejectFixRequest>,
    ) -> Result<Response<pb::Incident>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let req = request.into_inner();
        let id = parse_id("incident_id", &req.incident_id)?;
        let by = if req.rejected_by.trim().is_empty() {
            who.subject.clone()
        } else {
            req.rejected_by
        };
        self.engine
            .reject(&who.tenant_id, id, &by, &req.reason)
            .await?;
        Ok(Response::new(self.one(&who.tenant_id, id).await?))
    }

    async fn get_settings(
        &self,
        request: Request<pb::GetSettingsRequest>,
    ) -> Result<Response<pb::AgentSettings>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let limits = self
            .engine
            .limits(&who.tenant_id)
            .await
            .map_err(db_status)?;
        Ok(Response::new(settings_proto(&limits)))
    }

    async fn update_settings(
        &self,
        request: Request<pb::UpdateSettingsRequest>,
    ) -> Result<Response<pb::AgentSettings>, Status> {
        let who = caller(&request)?;
        who.require(Scope::Admin)?;
        let req = request.into_inner();
        let s = req
            .settings
            .ok_or_else(|| Status::invalid_argument("settings are required"))?;
        let mut auto_apply = s.auto_apply;
        auto_apply.sort();
        auto_apply.dedup();
        let limits = Limits {
            auto_apply,
            max_model_calls_per_incident: s.max_model_calls_per_incident,
            max_tokens_per_incident: s.max_tokens_per_incident,
            max_trials_per_incident: s.max_trials_per_incident,
            max_incidents_per_day: s.max_incidents_per_day,
            max_trials_per_day: s.max_trials_per_day,
        };
        limits.validate().map_err(Status::invalid_argument)?;
        let by = if req.updated_by.trim().is_empty() {
            who.subject.clone()
        } else {
            req.updated_by
        };
        self.engine
            .save_limits(&who.tenant_id, &limits, &by)
            .await
            .map_err(db_status)?;
        Ok(Response::new(settings_proto(&limits)))
    }
}

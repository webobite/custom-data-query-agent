//! The evidence ledger: one row per claim an agent makes, append-only.
//!
//! Each row holds the claim, the ids of what backs it, the gateway calls
//! behind it, the model and prompt version, and a confidence. A claim with
//! no evidence ids is refused here and again by the table's own check; the
//! table's triggers refuse every update and delete.

use sqlx::{Executor, Postgres};
use uuid::Uuid;

use crate::logic::Claim;

/// The version of the agents' rules, for entries no model helped with.
pub const RULES_VERSION: &str = "rules-v1";
/// The model label for entries no model helped with.
pub const NO_MODEL: &str = "rules";

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("a claim needs at least one evidence id")]
    NoEvidence,
    #[error("a claim needs words")]
    Empty,
    #[error(transparent)]
    Db(#[from] sqlx::Error),
}

/// One entry to append.
pub struct Entry<'a> {
    pub agent: &'a str,
    pub claim: &'a Claim,
    pub tool_calls: &'a [String],
    pub model: &'a str,
    pub prompt_version: &'a str,
}

/// Appends an entry and returns its sequence number.
pub async fn append<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    incident_id: Uuid,
    tenant_id: &str,
    entry: Entry<'_>,
) -> Result<i64, LedgerError> {
    let evidence: Vec<String> = entry
        .claim
        .evidence
        .iter()
        .map(|e| e.trim())
        .filter(|e| !e.is_empty())
        .map(|e| crate::logic::short(e, 300))
        .collect();
    if evidence.is_empty() {
        return Err(LedgerError::NoEvidence);
    }
    let claim = crate::logic::short(entry.claim.claim.trim(), 1900);
    if claim.is_empty() {
        return Err(LedgerError::Empty);
    }
    let seq: i64 = sqlx::query_scalar(
        "INSERT INTO evidence (incident_id, tenant_id, agent, claim, evidence_ids, tool_calls, \
         model, prompt_version, confidence) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9) RETURNING seq",
    )
    .bind(incident_id)
    .bind(tenant_id)
    .bind(entry.agent)
    .bind(claim)
    .bind(&evidence)
    .bind(entry.tool_calls)
    .bind(entry.model)
    .bind(entry.prompt_version)
    .bind(entry.claim.confidence.clamp(0.0, 1.0))
    .fetch_one(executor)
    .await?;
    Ok(seq)
}

/// The evidence ids of the newest entry by `agent` for an incident.
pub async fn last_evidence<'e, E: Executor<'e, Database = Postgres>>(
    executor: E,
    incident_id: Uuid,
    agent: &str,
) -> sqlx::Result<Vec<String>> {
    let ids: Option<Vec<String>> = sqlx::query_scalar(
        "SELECT evidence_ids FROM evidence WHERE incident_id = $1 AND agent = $2 \
         ORDER BY seq DESC LIMIT 1",
    )
    .bind(incident_id)
    .bind(agent)
    .fetch_optional(executor)
    .await?;
    Ok(ids.unwrap_or_default())
}

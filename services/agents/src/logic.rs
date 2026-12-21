//! What each agent concludes, as plain functions over what it read.
//!
//! None of this touches the network or the database, so every rule here is
//! tested on its own. The engine gathers the facts through the gateway,
//! calls these functions and writes each conclusion to the evidence ledger.
//!
//! Source data is never parsed for meaning: the investigator reads run
//! records, check counts and column names, never row values. Sample rows are
//! only passed on, quoted, as evidence (and to a model when one is set, which
//! may only pick among the candidate fixes built here).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// A run, as `GET /v1/runs/{id}` returns it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct RunInfo {
    pub id: String,
    pub pipeline_id: String,
    pub status: String,
    pub kind: String,
    pub requested_by: String,
    pub error: Option<String>,
    pub failed_stage: Option<String>,
    pub rows_read: i64,
    pub rows_loaded: i64,
    pub rows_rejected: i64,
    pub snapshot_id: Option<i64>,
    pub table_rows: Option<i64>,
    pub trial_base_snapshot: Option<i64>,
    pub pipeline_version: i32,
}

/// A pipeline, as `GET /v1/pipelines/{id}` returns it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct PipelineInfo {
    pub id: String,
    pub target_table: String,
    pub write_mode: String,
    pub primary_key: Vec<String>,
    pub columns: BTreeMap<String, String>,
    pub checks: Vec<Value>,
    pub max_reject_fraction: f64,
    pub column_map: BTreeMap<String, String>,
    pub version: i32,
}

/// One check and how many rows failed it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct CheckCount {
    pub check: String,
    pub failed_rows: i64,
}

/// How a run's batch fared, as `GET /v1/runs/{id}/checks` returns it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct BatchInfo {
    pub run_id: String,
    pub rows_read: i64,
    pub rows_passed: i64,
    pub rows_rejected: i64,
    pub passed: bool,
    pub reason: Option<String>,
    pub checks: Vec<CheckCount>,
    pub columns_seen: Vec<String>,
}

/// A rejected row, kept only as quoted evidence.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Sample {
    pub source_row: i64,
    pub failed_checks: Vec<String>,
    pub row: serde_json::Map<String, Value>,
}

/// Everything the agents read about one incident.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct Facts {
    pub trigger: String,
    pub trace_id: String,
    pub run: RunInfo,
    pub pipeline: PipelineInfo,
    pub batch: Option<BatchInfo>,
    pub last_good: Option<RunInfo>,
    pub last_good_batch: Option<BatchInfo>,
    pub samples: Vec<Sample>,
}

impl Facts {
    fn reject_fraction(&self) -> f64 {
        let (read, rejected) = match &self.batch {
            Some(b) => (b.rows_read, b.rows_rejected),
            None => (self.run.rows_read, self.run.rows_rejected),
        };
        if read <= 0 {
            0.0
        } else {
            rejected as f64 / read as f64
        }
    }

    fn run_ref(&self) -> String {
        format!("run:{}", self.run.id)
    }

    fn error_text(&self) -> String {
        self.run.error.clone().unwrap_or_default()
    }
}

/// A conclusion with what backs it, ready for the ledger.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Claim {
    pub claim: String,
    pub evidence: Vec<String>,
    pub confidence: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Triage {
    pub severity: String,
    pub summary: String,
    pub claim: Claim,
}

/// The triage agent: what failed and how badly. It changes nothing.
pub fn triage(f: &Facts) -> Triage {
    let fraction = f.reject_fraction();
    let failed = f.trigger == "run.failed";
    let severity = if failed && f.run.rows_loaded == 0 {
        "high"
    } else if fraction >= 0.25 {
        "medium"
    } else {
        "low"
    };
    let stage = f
        .run
        .failed_stage
        .clone()
        .unwrap_or_else(|| "quality".into());
    let summary = if failed {
        format!(
            "Run of table {} failed at {stage}: {}",
            f.pipeline.target_table,
            short(&f.error_text(), 300)
        )
    } else {
        format!(
            "Run of table {} committed but rejected {:.1}% of its rows",
            f.pipeline.target_table,
            fraction * 100.0
        )
    };
    let mut evidence = vec![f.run_ref()];
    if f.batch.is_some() {
        evidence.push(format!("check:{}", f.run.id));
    }
    if !f.trace_id.is_empty() {
        evidence.push(format!("log:{}", f.trace_id));
    }
    Triage {
        severity: severity.into(),
        summary: summary.clone(),
        claim: Claim {
            claim: format!("Severity {severity}. {summary}"),
            evidence,
            confidence: 0.9,
        },
    }
}

/// What the investigator found to be the cause.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "cause", rename_all = "snake_case")]
pub enum Cause {
    /// Source columns that look like renamed table columns: new name to the
    /// table column it should fill.
    RenamedColumn {
        renames: BTreeMap<String, String>,
    },
    /// A column whose values no longer fit its type.
    TypeChange {
        column: String,
        table_type: String,
        failed_rows: i64,
    },
    BadFile,
    ExpiredCredential,
    /// A small share of rows failed checks and pushed the run over its
    /// largest reject share.
    TooStrictCheck {
        observed: f64,
    },
    Unknown,
}

impl Cause {
    pub fn name(&self) -> &'static str {
        match self {
            Self::RenamedColumn { .. } => "renamed_column",
            Self::TypeChange { .. } => "type_change",
            Self::BadFile => "bad_file",
            Self::ExpiredCredential => "expired_credential",
            Self::TooStrictCheck { .. } => "too_strict_check",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    pub cause: Cause,
    pub claim: Claim,
    /// What a person should do when no fix applies.
    pub handover: String,
}

/// The largest reject share a threshold fix may set.
pub const MAX_THRESHOLD: f64 = 0.05;

const CREDENTIAL_WORDS: [&str; 10] = [
    "credential",
    "unauthori",
    "401",
    "403",
    "forbidden",
    "password authentication",
    "access denied",
    "expired",
    "invalid token",
    "cdq_secret_",
];

fn mentions_credentials(error: &str) -> bool {
    let e = error.to_lowercase();
    CREDENTIAL_WORDS.iter().any(|w| e.contains(w))
}

/// True for a failure worth an incident. Failures the catalog retries by
/// itself (an unreachable source) are left to it, unless they read as a
/// credential problem, which no retry fixes.
pub fn worth_an_incident(retryable: bool, reason: &str) -> bool {
    !retryable || mentions_credentials(reason)
}

/// The investigator: finds the cause from the run, its checks, the columns
/// the batch arrived with and the last good run. It reads no secrets and no
/// other tenant's data (its gateway key is scoped to one tenant).
pub fn investigate(f: &Facts) -> Finding {
    let run = f.run_ref();
    let error = f.error_text();
    let stage = f.run.failed_stage.as_deref().unwrap_or("");
    let lower = error.to_lowercase();

    if f.trigger == "run.failed" && mentions_credentials(&error) && stage != "quality" {
        return Finding {
            cause: Cause::ExpiredCredential,
            claim: Claim {
                claim: format!(
                    "The source refused the ingest service's credentials: {}",
                    short(&error, 300)
                ),
                evidence: with_log(f, vec![run]),
                confidence: 0.85,
            },
            handover: "Renew the source's credential and update its CDQ_SECRET_ variable in \
                       the ingest service; the agents never read or change secrets."
                .into(),
        };
    }
    if f.trigger == "run.failed"
        && stage == "ingest"
        && (lower.contains("could not be read") || lower.contains("not valid"))
    {
        return Finding {
            cause: Cause::BadFile,
            claim: Claim {
                claim: format!(
                    "The source file could not be read as its format: {}",
                    short(&error, 300)
                ),
                evidence: with_log(f, vec![run]),
                confidence: 0.85,
            },
            handover: "Replace or repair the source file, then run the pipeline again; a \
                       config change cannot fix an unreadable file."
                .into(),
        };
    }

    if let Some(batch) = &f.batch {
        if let Some(finding) = renamed_columns(f, batch) {
            return finding;
        }
        if let Some(finding) = type_change(f, batch) {
            return finding;
        }
        if let Some(finding) = too_strict(f, batch) {
            return finding;
        }
    }

    Finding {
        cause: Cause::Unknown,
        claim: Claim {
            claim: format!(
                "No known cause matched this failure: {}",
                short(
                    if error.is_empty() {
                        "no error recorded"
                    } else {
                        &error
                    },
                    300
                )
            ),
            evidence: with_log(f, vec![run]),
            confidence: 0.5,
        },
        handover: "Look at the run's error and its rejected rows; the agents found no config \
                   fix for this."
            .into(),
    }
}

fn with_log(f: &Facts, mut evidence: Vec<String>) -> Vec<String> {
    if !f.trace_id.is_empty() {
        evidence.push(format!("log:{}", f.trace_id));
    }
    evidence
}

fn renamed_columns(f: &Facts, batch: &BatchInfo) -> Option<Finding> {
    let contract: BTreeSet<&str> = f.pipeline.columns.keys().map(String::as_str).collect();
    if contract.is_empty() {
        return None;
    }
    let seen: Vec<&str> = batch.columns_seen.iter().map(String::as_str).collect();
    // A batch that records no columns says nothing about renames.
    if seen.is_empty() {
        return None;
    }
    // What each seen column becomes after the current column map.
    let arrived: BTreeSet<&str> = seen
        .iter()
        .map(|c| f.pipeline.column_map.get(*c).map_or(*c, String::as_str))
        .collect();
    let missing: Vec<&str> = contract
        .iter()
        .copied()
        .filter(|c| !arrived.contains(c))
        .collect();
    if missing.is_empty() {
        return None;
    }
    let before: BTreeSet<&str> = f
        .last_good_batch
        .as_ref()
        .map(|b| b.columns_seen.iter().map(String::as_str).collect())
        .unwrap_or_default();
    let new: Vec<&str> = seen
        .iter()
        .copied()
        .filter(|c| {
            !contract.contains(c)
                && !f.pipeline.column_map.contains_key(*c)
                && !before.contains(c)
                && !c.starts_with("__")
        })
        .collect();

    let mut renames = BTreeMap::new();
    let mut used = BTreeSet::new();
    for old in &missing {
        let best = new
            .iter()
            .filter(|n| !used.contains(*n))
            .map(|n| (similarity(old, n), *n))
            .max_by(|a, b| a.0.total_cmp(&b.0));
        let only_pair = missing.len() == 1 && new.len() == 1;
        if let Some((score, name)) = best
            && (score >= 0.5 || only_pair)
        {
            used.insert(name);
            renames.insert(name.to_string(), old.to_string());
        }
    }
    let pairs: Vec<String> = renames
        .iter()
        .map(|(n, o)| format!("{o:?} now arrives as {n:?}"))
        .collect();
    let mut evidence = vec![
        f.run_ref(),
        format!("schema:{}", f.run.id),
        format!("check:{}", f.run.id),
    ];
    if let Some(good) = &f.last_good {
        evidence.push(format!("schema:{}", good.id));
        if let Some(snap) = good.snapshot_id {
            evidence.push(format!("snapshot:{snap}"));
        }
    }
    if renames.len() < missing.len() {
        let unmatched: Vec<&str> = missing
            .iter()
            .copied()
            .filter(|m| !renames.values().any(|v| v == m))
            .collect();
        return Some(Finding {
            cause: if renames.is_empty() {
                Cause::Unknown
            } else {
                Cause::RenamedColumn { renames }
            },
            claim: Claim {
                claim: format!(
                    "The batch is missing column(s) {} and no new column matches them{}",
                    unmatched.join(", "),
                    if pairs.is_empty() {
                        String::new()
                    } else {
                        format!("; {}", pairs.join("; "))
                    }
                ),
                evidence,
                confidence: 0.6,
            },
            handover: format!(
                "The source stopped sending column(s) {}; check the source or remove them \
                 from the pipeline's columns.",
                unmatched.join(", ")
            ),
        });
    }
    Some(Finding {
        cause: Cause::RenamedColumn { renames },
        claim: Claim {
            claim: format!(
                "The source renamed column(s): {}. The last good run had the old name(s).",
                pairs.join("; ")
            ),
            evidence,
            confidence: 0.8,
        },
        handover: "Check the source's renamed columns and update the pipeline's column map.".into(),
    })
}

fn type_change(f: &Facts, batch: &BatchInfo) -> Option<Finding> {
    if batch.rows_read <= 0 {
        return None;
    }
    let worst = batch
        .checks
        .iter()
        .filter_map(|c| {
            let column = c.check.strip_prefix("type(")?.strip_suffix(')')?;
            Some((column, c.failed_rows))
        })
        .max_by_key(|(_, n)| *n)?;
    let (column, failed) = worst;
    if (failed as f64) < 0.5 * batch.rows_read as f64 {
        return None;
    }
    let table_type = f.pipeline.columns.get(column)?.clone();
    let mut evidence = vec![f.run_ref(), format!("check:{}/type({column})", f.run.id)];
    for s in f
        .samples
        .iter()
        .filter(|s| {
            s.failed_checks
                .iter()
                .any(|c| c == &format!("type({column})"))
        })
        .take(3)
    {
        evidence.push(format!("sample:{}/{}", f.run.id, s.source_row));
    }
    if let Some(good) = &f.last_good {
        evidence.push(format!("run:{}", good.id));
    }
    Some(Finding {
        cause: Cause::TypeChange {
            column: column.to_string(),
            table_type: table_type.clone(),
            failed_rows: failed,
        },
        claim: Claim {
            claim: format!(
                "{failed} of {} rows have values in column {column:?} that are no longer \
                 {table_type}; the source changed the column's type.",
                batch.rows_read
            ),
            evidence,
            confidence: 0.8,
        },
        handover: format!(
            "Column {column:?} changed type at the source. Changing a table column's type \
             needs a person: migrate the table, or ask the source to send {table_type} again."
        ),
    })
}

fn too_strict(f: &Facts, batch: &BatchInfo) -> Option<Finding> {
    if batch.passed || f.trigger != "run.failed" {
        return None;
    }
    let observed = f.reject_fraction();
    let failing: Vec<&CheckCount> = batch.checks.iter().filter(|c| c.failed_rows > 0).collect();
    if failing.is_empty() || failing.iter().any(|c| c.check.starts_with("type(")) {
        return None;
    }
    if observed <= f.pipeline.max_reject_fraction || observed > MAX_THRESHOLD {
        return None;
    }
    let mut evidence = vec![f.run_ref()];
    evidence.extend(
        failing
            .iter()
            .map(|c| format!("check:{}/{}", f.run.id, c.check)),
    );
    Some(Finding {
        cause: Cause::TooStrictCheck { observed },
        claim: Claim {
            claim: format!(
                "Only {:.2}% of rows failed checks ({}), just over the pipeline's largest \
                 reject share of {:.2}%.",
                observed * 100.0,
                failing
                    .iter()
                    .map(|c| format!("{} {}", c.check, c.failed_rows))
                    .collect::<Vec<_>>()
                    .join(", "),
                f.pipeline.max_reject_fraction * 100.0
            ),
            evidence,
            confidence: 0.6,
        },
        handover: "A few rows fail checks. Look at the rejected rows, or raise the pipeline's \
                   largest reject share."
            .into(),
    })
}

/// A config change, in the shape `POST /v1/pipelines/{id}/trials` takes. It
/// is the whole new config: columns, checks and column map.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ConfigChange {
    pub columns: BTreeMap<String, String>,
    pub checks: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_reject_fraction: Option<f64>,
    pub column_map: BTreeMap<String, String>,
}

impl ConfigChange {
    fn from_pipeline(p: &PipelineInfo) -> Self {
        Self {
            columns: p.columns.clone(),
            checks: p.checks.clone(),
            max_reject_fraction: None,
            column_map: p.column_map.clone(),
        }
    }

    pub fn to_proto(&self) -> cdq_contracts::events::v1::PipelineConfigChange {
        cdq_contracts::events::v1::PipelineConfigChange {
            columns_json: serde_json::to_string(&self.columns).unwrap_or_default(),
            checks_json: serde_json::to_string(&self.checks).unwrap_or_default(),
            max_reject_fraction: self.max_reject_fraction,
            column_map_json: serde_json::to_string(&self.column_map).unwrap_or_default(),
        }
    }
}

/// A fix the fixer can propose. Fixes are config only: never SQL, code or
/// credentials.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Candidate {
    pub id: String,
    /// column_map, column_type or reject_threshold.
    pub kind: String,
    pub summary: String,
    pub change: ConfigChange,
}

/// The kinds of fix a tenant may let apply without a person.
pub const AUTO_APPLY_KINDS: [&str; 2] = ["column_map", "reject_threshold"];

/// The fixer: config changes that may fix the cause, best first.
pub fn candidates(finding: &Finding, p: &PipelineInfo) -> Vec<Candidate> {
    match &finding.cause {
        Cause::RenamedColumn { renames } => {
            let mut change = ConfigChange::from_pipeline(p);
            for (new, old) in renames {
                change.column_map.insert(new.clone(), old.clone());
            }
            let pairs: Vec<String> = renames.iter().map(|(n, o)| format!("{n} -> {o}")).collect();
            vec![Candidate {
                id: "map-1".into(),
                kind: "column_map".into(),
                summary: format!("Map renamed source column(s) {}", pairs.join(", ")),
                change,
            }]
        }
        Cause::TypeChange {
            column, table_type, ..
        } => {
            let wider = match table_type.as_str() {
                "bigint" => Some("double"),
                "date" => Some("timestamp"),
                _ => None,
            };
            let Some(wider) = wider else {
                return Vec::new();
            };
            let mut change = ConfigChange::from_pipeline(p);
            change.columns.insert(column.clone(), wider.into());
            vec![Candidate {
                id: "type-1".into(),
                kind: "column_type".into(),
                summary: format!("Read column {column} as {wider} instead of {table_type}"),
                change,
            }]
        }
        Cause::TooStrictCheck { observed } => {
            // Half again the observed share, rounded up to a tenth of a percent.
            let raised = ((observed * 1.5 * 1000.0) - 1e-9).ceil() / 1000.0;
            let raised = raised.min(MAX_THRESHOLD);
            if raised <= p.max_reject_fraction || raised < *observed {
                return Vec::new();
            }
            let mut change = ConfigChange::from_pipeline(p);
            change.max_reject_fraction = Some(raised);
            vec![Candidate {
                id: "threshold-1".into(),
                kind: "reject_threshold".into(),
                summary: format!(
                    "Raise the largest reject share from {:.2}% to {:.2}%",
                    p.max_reject_fraction * 100.0,
                    raised * 100.0
                ),
                change,
            }]
        }
        Cause::BadFile | Cause::ExpiredCredential | Cause::Unknown => Vec::new(),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Review {
    pub passed: bool,
    pub reason: String,
    pub claim: Claim,
}

/// The reviewer: judges a finished trial against the run it repairs and the
/// last good run, and sends back a fix whose claims lack evidence.
pub fn review(
    f: &Facts,
    candidate: &Candidate,
    trial: &RunInfo,
    trial_batch: Option<&BatchInfo>,
    fixer_evidence: &[String],
) -> Review {
    let trial_ref = format!("run:{}", trial.id);
    let mut evidence = vec![trial_ref.clone(), f.run_ref()];
    if trial_batch.is_some() {
        evidence.push(format!("check:{}", trial.id));
    }
    if let Some(good) = &f.last_good {
        evidence.push(format!("run:{}", good.id));
    }
    if let Some(snap) = trial.trial_base_snapshot.filter(|s| *s > 0) {
        evidence.push(format!("snapshot:{snap}"));
    }
    let fail = |reason: String, evidence: Vec<String>| Review {
        passed: false,
        reason: reason.clone(),
        claim: Claim {
            claim: format!(
                "The fix \"{}\" did not hold up: {reason}",
                candidate.summary
            ),
            evidence,
            confidence: 0.9,
        },
    };

    if !fixer_evidence.iter().any(|e| e == &trial_ref) || fixer_evidence.len() < 2 {
        return fail(
            "the fixer's claim does not cite its trial run and the failure it fixes".into(),
            evidence,
        );
    }
    if trial.status != "committed" {
        let why = trial
            .error
            .clone()
            .unwrap_or_else(|| format!("the trial ended {}", trial.status));
        return fail(
            format!("its trial run failed: {}", short(&why, 300)),
            evidence,
        );
    }
    if trial.rows_loaded <= 0 {
        return fail("its trial run loaded no rows".into(), evidence);
    }
    let read = trial.rows_read.max(1) as f64;
    let rejected = trial.rows_rejected as f64 / read;
    let allowed = candidate
        .change
        .max_reject_fraction
        .unwrap_or(f.pipeline.max_reject_fraction);
    if rejected > allowed {
        return fail(
            format!(
                "its trial still rejected {:.1}% of rows, over the {:.1}% allowed",
                rejected * 100.0,
                allowed * 100.0
            ),
            evidence,
        );
    }
    if let Some(good) = &f.last_good
        && good.rows_loaded > 0
        && (trial.rows_loaded as f64) < 0.5 * good.rows_loaded as f64
    {
        return fail(
            format!(
                "its trial loaded {} rows, under half of the last good run's {}",
                trial.rows_loaded, good.rows_loaded
            ),
            evidence,
        );
    }
    Review {
        passed: true,
        reason: String::new(),
        claim: Claim {
            claim: format!(
                "The fix \"{}\" passed its trial on a copy: {} of {} rows loaded, {} rejected{}.",
                candidate.summary,
                trial.rows_loaded,
                trial.rows_read,
                trial.rows_rejected,
                f.last_good
                    .as_ref()
                    .map(|g| format!(", against {} in the last good run", g.rows_loaded))
                    .unwrap_or_default()
            ),
            evidence,
            confidence: 0.85,
        },
    }
}

/// How alike two column names are, from 0 to 1 (letter pairs in common,
/// ignoring case and punctuation).
pub fn similarity(a: &str, b: &str) -> f64 {
    let norm = |s: &str| -> String {
        s.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let (a, b) = (norm(a), norm(b));
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    if a.contains(&b) || b.contains(&a) {
        return 0.8;
    }
    let pairs = |s: &str| -> Vec<(char, char)> {
        let chars: Vec<char> = s.chars().collect();
        chars.windows(2).map(|w| (w[0], w[1])).collect()
    };
    let (pa, mut pb) = (pairs(&a), pairs(&b));
    if pa.is_empty() || pb.is_empty() {
        return 0.0;
    }
    let total = (pa.len() + pb.len()) as f64;
    let mut common = 0usize;
    for p in &pa {
        if let Some(i) = pb.iter().position(|q| q == p) {
            pb.swap_remove(i);
            common += 1;
        }
    }
    2.0 * common as f64 / total
}

/// Cuts `s` to at most `max` characters, without control characters.
pub fn short(s: &str, max: usize) -> String {
    let mut out: String = s.chars().filter(|c| !c.is_control()).take(max).collect();
    if s.chars().count() > max {
        out.push('…');
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pipeline() -> PipelineInfo {
        PipelineInfo {
            id: "p".into(),
            target_table: "timesheets".into(),
            write_mode: "append".into(),
            primary_key: vec!["id".into()],
            columns: [("id", "bigint"), ("hours", "bigint"), ("name", "string")]
                .into_iter()
                .map(|(a, b)| (a.to_string(), b.to_string()))
                .collect(),
            checks: vec![json!({"check": "not_null", "column": "id"})],
            max_reject_fraction: 0.01,
            column_map: BTreeMap::new(),
            version: 3,
        }
    }

    fn facts(batch: BatchInfo, error: &str, stage: &str) -> Facts {
        Facts {
            trigger: "run.failed".into(),
            trace_id: "t1".into(),
            run: RunInfo {
                id: "r1".into(),
                status: "failed".into(),
                error: Some(error.into()),
                failed_stage: Some(stage.into()),
                rows_read: batch.rows_read,
                rows_rejected: batch.rows_rejected,
                ..Default::default()
            },
            pipeline: pipeline(),
            batch: Some(batch),
            last_good: Some(RunInfo {
                id: "g1".into(),
                status: "committed".into(),
                rows_loaded: 10,
                snapshot_id: Some(4),
                ..Default::default()
            }),
            last_good_batch: Some(BatchInfo {
                columns_seen: vec!["id".into(), "hours".into(), "name".into()],
                ..Default::default()
            }),
            samples: Vec::new(),
        }
    }

    #[test]
    fn a_renamed_column_becomes_a_column_map() {
        let f = facts(
            BatchInfo {
                rows_read: 10,
                reason: Some("the file is missing columns the pipeline needs: hours".into()),
                columns_seen: vec!["id".into(), "hours_worked".into(), "name".into()],
                ..Default::default()
            },
            "the file is missing columns the pipeline needs: hours",
            "quality",
        );
        let finding = investigate(&f);
        assert_eq!(finding.cause.name(), "renamed_column");
        assert!(finding.claim.evidence.contains(&"schema:g1".to_string()));
        let c = candidates(&finding, &f.pipeline);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].change.column_map["hours_worked"], "hours");
        assert_eq!(c[0].change.columns, f.pipeline.columns);
    }

    #[test]
    fn a_type_change_is_found_from_the_checks() {
        let f = facts(
            BatchInfo {
                rows_read: 10,
                rows_rejected: 10,
                checks: vec![CheckCount {
                    check: "type(hours)".into(),
                    failed_rows: 10,
                }],
                columns_seen: vec!["id".into(), "hours".into(), "name".into()],
                ..Default::default()
            },
            "10 of 10 rows failed checks: type(hours) 10",
            "quality",
        );
        let finding = investigate(&f);
        assert_eq!(finding.cause.name(), "type_change");
        let c = candidates(&finding, &f.pipeline);
        assert_eq!(c[0].change.columns["hours"], "double");
    }

    #[test]
    fn credentials_and_bad_files_hand_over() {
        let f = facts(
            BatchInfo::default(),
            "source is not reachable right now: HTTP 401 Unauthorized",
            "ingest",
        );
        let finding = investigate(&f);
        assert_eq!(finding.cause, Cause::ExpiredCredential);
        assert!(candidates(&finding, &f.pipeline).is_empty());
        assert!(finding.handover.contains("CDQ_SECRET_"));

        let f = facts(
            BatchInfo::default(),
            "source could not be read: invalid utf-8",
            "ingest",
        );
        assert_eq!(investigate(&f).cause, Cause::BadFile);
        assert!(worth_an_incident(true, "HTTP 401 Unauthorized"));
        assert!(!worth_an_incident(true, "connection refused"));
    }

    #[test]
    fn small_reject_shares_raise_the_threshold_within_the_cap() {
        let f = facts(
            BatchInfo {
                rows_read: 100,
                rows_rejected: 2,
                checks: vec![CheckCount {
                    check: "not_null(id)".into(),
                    failed_rows: 2,
                }],
                ..Default::default()
            },
            "2 of 100 rows failed checks: not_null(id) 2",
            "quality",
        );
        let finding = investigate(&f);
        assert_eq!(finding.cause.name(), "too_strict_check");
        let c = candidates(&finding, &f.pipeline);
        assert_eq!(c[0].change.max_reject_fraction, Some(0.03));

        let mut big = f.clone();
        big.batch.as_mut().unwrap().rows_rejected = 30;
        big.batch.as_mut().unwrap().checks[0].failed_rows = 30;
        assert_eq!(investigate(&big).cause, Cause::Unknown);
    }

    #[test]
    fn the_reviewer_needs_evidence_and_a_passing_trial() {
        let f = facts(BatchInfo::default(), "x", "quality");
        let cand = Candidate {
            id: "map-1".into(),
            kind: "column_map".into(),
            summary: "map".into(),
            change: ConfigChange::from_pipeline(&f.pipeline),
        };
        let trial = RunInfo {
            id: "t9".into(),
            status: "committed".into(),
            rows_read: 10,
            rows_loaded: 10,
            ..Default::default()
        };
        let ev = vec!["run:t9".to_string(), "run:r1".to_string()];
        assert!(review(&f, &cand, &trial, None, &ev).passed);
        assert!(!review(&f, &cand, &trial, None, &["run:r1".to_string()]).passed);
        let failed = RunInfo {
            status: "failed".into(),
            error: Some("column hours is BIGINT in the table".into()),
            ..trial.clone()
        };
        assert!(!review(&f, &cand, &failed, None, &ev).passed);
        let thin = RunInfo {
            rows_loaded: 3,
            ..trial
        };
        assert!(!review(&f, &cand, &thin, None, &ev).passed);
    }

    #[test]
    fn names_are_compared_loosely() {
        assert!(similarity("hours", "hours_worked") >= 0.8);
        assert!(similarity("email", "e_mail") >= 0.5);
        assert!(similarity("hours", "country") < 0.5);
    }
}

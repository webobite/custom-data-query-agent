//! Starting runs (manual, scheduled, retries and backfills) and reading run
//! and pipeline records.

use std::str::FromStr;

use cdq_contracts::catalog::v1 as pb;
use cdq_contracts::events::v1 as ev;
use chrono::{DateTime, Utc};
use prost::Message;
use sqlx::postgres::PgRow;
use sqlx::{PgPool, Postgres, Row, Transaction};
use tonic::Status;
use uuid::Uuid;

use crate::util::{db_error, timestamp};

/// The subject stage for a requested run: `run.requested.<tenant>`.
pub const RUN_REQUESTED: &str = "run.requested";
/// Version of the `RunRequested` event shape. Phase 2 only added fields.
pub const RUN_REQUESTED_VERSION: u32 = 1;
/// Longest cursor or backfill bound the catalog accepts.
pub const MAX_CURSOR_LEN: usize = 200;

/// The run columns [`run_from_row`] reads.
pub const RUN_COLUMNS: &str = "id, pipeline_id, status, requested_by, requested_at, finished_at, \
     rows_read, rows_loaded, rows_rejected, error, snapshot_id, kind, retry_of, attempt, \
     failed_stage, cursor_start, cursor_end, backfill_from, backfill_to, retry_at, \
     pipeline_version, trial_base_snapshot, table_rows";

/// The pipeline columns [`pipeline_from_row`] reads.
pub const PIPELINE_COLUMNS: &str = "id, name, source_id, target_table, write_mode, primary_key, \
     cursor_column, schedule, version, created_at, columns, checks, max_reject_fraction, \
     max_retries, retry_delay_secs, cursor_value, column_map";

/// A pipeline config as a fix proposes it (Phase 4), already validated.
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigChange {
    pub columns: serde_json::Value,
    pub checks: serde_json::Value,
    pub max_reject_fraction: f64,
    pub column_map: serde_json::Value,
}

impl ConfigChange {
    /// The change as stored in `runs.config_override` and
    /// `pipeline_versions.config`.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "columns": self.columns,
            "checks": self.checks,
            "max_reject_fraction": self.max_reject_fraction,
            "column_map": self.column_map,
        })
    }
}

/// What a trial run tries (Phase 4).
#[derive(Debug, Clone)]
pub struct TrialOptions {
    pub change: ConfigChange,
    /// Where the run being repaired started reading.
    pub cursor_start: Option<String>,
    /// The last good run's snapshot of the table (0 for none).
    pub base_snapshot: i64,
}

/// What kind of run to start.
#[derive(Debug, Clone, Default)]
pub struct RunOptions {
    /// manual, scheduled, retry, backfill, trial or repair.
    pub kind: &'static str,
    pub retry_of: Option<Uuid>,
    pub attempt: i32,
    pub backfill_from: Option<String>,
    pub backfill_to: Option<String>,
    /// For a trial: the change to try and where to read from.
    pub trial: Option<TrialOptions>,
}

impl RunOptions {
    pub fn manual() -> Self {
        Self {
            kind: "manual",
            attempt: 1,
            ..Self::default()
        }
    }

    pub fn scheduled() -> Self {
        Self {
            kind: "scheduled",
            attempt: 1,
            ..Self::default()
        }
    }

    pub fn backfill(from: Option<String>, to: Option<String>) -> Self {
        Self {
            kind: "backfill",
            attempt: 1,
            backfill_from: from,
            backfill_to: to,
            ..Self::default()
        }
    }

    /// The first live run after an approved fix: it reads from the stored
    /// cursor, so it picks up what the failed run could not load.
    pub fn repair() -> Self {
        Self {
            kind: "repair",
            attempt: 1,
            ..Self::default()
        }
    }
}

/// Records a run as requested and announces it, inside `tx`. The event
/// carries the pipeline's spec, with the cursor to read from, so the
/// pipeline services never call back.
pub async fn start_run(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    pipeline_id: Uuid,
    requested_by: &str,
    trace_id: Option<&str>,
    options: &RunOptions,
) -> Result<pb::Run, Status> {
    let row = sqlx::query(
        "SELECT p.version, p.name, p.target_table, p.write_mode, p.primary_key, p.columns, \
         p.checks, p.max_reject_fraction, p.cursor_column, p.cursor_value, p.column_map, \
         s.kind, s.settings \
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
    let mut columns: serde_json::Value = row.try_get("columns").map_err(db_error)?;
    let mut checks: serde_json::Value = row.try_get("checks").map_err(db_error)?;
    let mut column_map: serde_json::Value = row.try_get("column_map").map_err(db_error)?;
    let mut max_reject_fraction: f64 = row.try_get("max_reject_fraction").map_err(db_error)?;
    let settings: serde_json::Value = row.try_get("settings").map_err(db_error)?;
    let cursor_column: Option<String> = row.try_get("cursor_column").map_err(db_error)?;
    let stored_cursor: Option<String> = row.try_get("cursor_value").map_err(db_error)?;

    let backfill = options.kind == "backfill";
    if backfill
        && cursor_column.is_none()
        && (options.backfill_from.is_some() || options.backfill_to.is_some())
    {
        return Err(Status::invalid_argument(
            "a backfill range needs a pipeline with a cursor column",
        ));
    }
    for bound in [&options.backfill_from, &options.backfill_to]
        .into_iter()
        .flatten()
    {
        if bound.len() > MAX_CURSOR_LEN || bound.chars().any(char::is_control) {
            return Err(Status::invalid_argument(
                "backfill bounds must be at most 200 characters of text",
            ));
        }
    }
    // An incremental run starts where the last committed run stopped; a
    // backfill reads its own range and leaves the stored cursor alone.
    let mut cursor_start = if backfill || cursor_column.is_none() {
        None
    } else {
        stored_cursor
    };
    // A trial reads what the run it repairs read, with the proposed config.
    let mut trial_base_snapshot = None;
    let mut config_override = None;
    if let Some(trial) = &options.trial {
        cursor_start = if cursor_column.is_none() {
            None
        } else {
            trial.cursor_start.clone()
        };
        columns = trial.change.columns.clone();
        checks = trial.change.checks.clone();
        column_map = trial.change.column_map.clone();
        max_reject_fraction = trial.change.max_reject_fraction;
        trial_base_snapshot = Some(trial.base_snapshot);
        config_override = Some(trial.change.to_json());
    }

    let spec = ev::PipelineSpec {
        pipeline_name: row.try_get("name").map_err(db_error)?,
        source_kind: row.try_get("kind").map_err(db_error)?,
        source_settings_json: settings.to_string(),
        target_table: row.try_get("target_table").map_err(db_error)?,
        write_mode: row.try_get("write_mode").map_err(db_error)?,
        primary_key: row.try_get("primary_key").map_err(db_error)?,
        columns_json: columns.to_string(),
        checks_json: checks.to_string(),
        max_reject_fraction,
        cursor_column: cursor_column.clone().unwrap_or_default(),
        cursor_after: cursor_start.clone().unwrap_or_default(),
        run_kind: options.kind.to_string(),
        backfill_from: options.backfill_from.clone().unwrap_or_default(),
        backfill_to: options.backfill_to.clone().unwrap_or_default(),
        column_map_json: column_map.to_string(),
        trial_base_snapshot: trial_base_snapshot.unwrap_or_default(),
    };

    let run_id = Uuid::now_v7();
    let inserted = sqlx::query(sqlx::AssertSqlSafe(format!(
        "INSERT INTO runs (id, tenant_id, pipeline_id, pipeline_version, status, requested_by, \
         kind, retry_of, attempt, cursor_start, backfill_from, backfill_to, config_override, \
         trial_base_snapshot) \
         VALUES ($1, $2, $3, $4, 'requested', $5, $6, $7, $8, $9, $10, $11, $12, $13) \
         RETURNING {RUN_COLUMNS}"
    )))
    .bind(run_id)
    .bind(tenant_id)
    .bind(pipeline_id)
    .bind(version)
    .bind(requested_by)
    .bind(options.kind)
    .bind(options.retry_of)
    .bind(options.attempt.max(1))
    .bind(&cursor_start)
    .bind(&options.backfill_from)
    .bind(&options.backfill_to)
    .bind(&config_override)
    .bind(trial_base_snapshot)
    .fetch_one(&mut **tx)
    .await
    .map_err(db_error)?;
    let run = run_from_row(&inserted).map_err(db_error)?;

    // The run row and the event that announces it commit together.
    let event_id = Uuid::now_v7();
    let event = ev::RunRequested {
        envelope: Some(ev::Envelope {
            event_id: event_id.to_string(),
            schema_version: RUN_REQUESTED_VERSION,
            tenant_id: tenant_id.to_string(),
            trace_id: trace_id.unwrap_or_default().to_string(),
            occurred_at: run.requested_at,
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
    metrics::counter!("cdq_runs_started_total", "kind" => options.kind).increment(1);
    Ok(run)
}

/// Starts a new try of failed run `run_id`, inside `tx`.
///
/// `automatic` is the catalog's own retry: it only goes ahead while the
/// run's `retry_at` is set and due, and clears it, so two schedulers start
/// one retry. Either way a run is retried once: retry the newest try.
pub async fn retry_run(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    run_id: Uuid,
    requested_by: &str,
    trace_id: Option<&str>,
    automatic: bool,
) -> Result<Option<pb::Run>, Status> {
    let claim = if automatic {
        "UPDATE runs SET retry_at = NULL WHERE id = $1 AND tenant_id = $2 \
         AND retry_at IS NOT NULL AND retry_at <= now() AND status = 'failed' \
         RETURNING pipeline_id, status, kind, attempt, backfill_from, backfill_to"
    } else {
        "UPDATE runs SET retry_at = NULL WHERE id = $1 AND tenant_id = $2 \
         RETURNING pipeline_id, status, kind, attempt, backfill_from, backfill_to"
    };
    let Some(row) = sqlx::query(claim)
        .bind(run_id)
        .bind(tenant_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
    else {
        return if automatic {
            Ok(None)
        } else {
            Err(Status::not_found("run not found"))
        };
    };
    let status: String = row.try_get("status").map_err(db_error)?;
    if status != "failed" {
        return Err(Status::failed_precondition(
            "only a failed run can be retried",
        ));
    }
    let retried = sqlx::query("SELECT 1 FROM runs WHERE retry_of = $1 AND tenant_id = $2")
        .bind(run_id)
        .bind(tenant_id)
        .fetch_optional(&mut **tx)
        .await
        .map_err(db_error)?
        .is_some();
    if retried {
        return if automatic {
            Ok(None)
        } else {
            Err(Status::failed_precondition(
                "this run was already retried; retry its newest try instead",
            ))
        };
    }
    let kind: String = row.try_get("kind").map_err(db_error)?;
    let attempt: i32 = row.try_get("attempt").map_err(db_error)?;
    let options = RunOptions {
        // A retried backfill reads the same range and still leaves the
        // stored cursor alone.
        kind: if kind == "backfill" {
            "backfill"
        } else {
            "retry"
        },
        retry_of: Some(run_id),
        attempt: attempt.saturating_add(1),
        backfill_from: row.try_get("backfill_from").map_err(db_error)?,
        backfill_to: row.try_get("backfill_to").map_err(db_error)?,
        trial: None,
    };
    let pipeline_id: Uuid = row.try_get("pipeline_id").map_err(db_error)?;
    start_run(tx, tenant_id, pipeline_id, requested_by, trace_id, &options)
        .await
        .map(Some)
}

/// Starts a run for every pipeline whose schedule is due, for one tenant or
/// (`None`) all of them. Each scheduled time starts at most one run, however
/// many callers ask at once.
pub async fn start_due_runs(
    pool: &PgPool,
    tenant_id: Option<&str>,
    requested_by: &str,
) -> Result<Vec<pb::Run>, Status> {
    let now = Utc::now();
    let rows = sqlx::query(
        "SELECT id, tenant_id, schedule, last_scheduled_for, created_at FROM pipelines \
         WHERE schedule IS NOT NULL AND ($1::text IS NULL OR tenant_id = $1) ORDER BY created_at",
    )
    .bind(tenant_id)
    .fetch_all(pool)
    .await
    .map_err(db_error)?;

    let mut started = Vec::new();
    for row in rows {
        let id: Uuid = row.try_get("id").map_err(db_error)?;
        let tenant: String = row.try_get("tenant_id").map_err(db_error)?;
        let schedule: String = row.try_get("schedule").map_err(db_error)?;
        let last: Option<DateTime<Utc>> = row.try_get("last_scheduled_for").map_err(db_error)?;
        let created: DateTime<Utc> = row.try_get("created_at").map_err(db_error)?;
        let Some(due) = due_time(&schedule, last.unwrap_or(created), now) else {
            continue;
        };
        let mut tx = pool.begin().await.map_err(db_error)?;
        // Only the caller that moves last_scheduled_for starts the run.
        let claimed = sqlx::query(
            "UPDATE pipelines SET last_scheduled_for = $3 WHERE id = $1 AND tenant_id = $2 \
             AND (last_scheduled_for IS NULL OR last_scheduled_for < $3)",
        )
        .bind(id)
        .bind(&tenant)
        .bind(due)
        .execute(&mut *tx)
        .await
        .map_err(db_error)?
        .rows_affected();
        if claimed == 0 {
            continue;
        }
        let run = start_run(
            &mut tx,
            &tenant,
            id,
            requested_by,
            None,
            &RunOptions::scheduled(),
        )
        .await?;
        tx.commit().await.map_err(db_error)?;
        tracing::info!(run_id = %run.id, pipeline_id = %id, %tenant, %due, "scheduled run started");
        started.push(run);
    }
    Ok(started)
}

/// Starts every retry whose time has come, across all tenants.
pub async fn start_due_retries(pool: &PgPool) -> Result<Vec<pb::Run>, Status> {
    let due = sqlx::query(
        "SELECT id, tenant_id FROM runs WHERE retry_at IS NOT NULL AND retry_at <= now() \
         ORDER BY retry_at LIMIT 100",
    )
    .fetch_all(pool)
    .await
    .map_err(db_error)?;
    let mut started = Vec::new();
    for row in due {
        let id: Uuid = row.try_get("id").map_err(db_error)?;
        let tenant: String = row.try_get("tenant_id").map_err(db_error)?;
        let mut tx = pool.begin().await.map_err(db_error)?;
        match retry_run(&mut tx, &tenant, id, "retry (automatic)", None, true).await {
            Ok(Some(run)) => {
                tx.commit().await.map_err(db_error)?;
                tracing::info!(run_id = %run.id, retry_of = %id, %tenant, attempt = run.attempt, "automatic retry started");
                started.push(run);
            }
            Ok(None) => {
                tx.commit().await.map_err(db_error)?;
            }
            Err(status) => {
                // For example the pipeline was removed: stop retrying it.
                drop(tx);
                tracing::warn!(run_id = %id, error = %status.message(), "automatic retry not started");
                sqlx::query("UPDATE runs SET retry_at = NULL WHERE id = $1")
                    .bind(id)
                    .execute(pool)
                    .await
                    .map_err(db_error)?;
            }
        }
    }
    Ok(started)
}

/// The latest time `schedule` fired after `since` and at or before `now`, if
/// any. Missed times are not made up one by one: a pipeline that missed
/// three nights runs once.
pub fn due_time(schedule: &str, since: DateTime<Utc>, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let cron = croner::Cron::from_str(schedule).ok()?;
    let latest = cron.find_previous_occurrence(&now, true).ok()?;
    (latest > since).then_some(latest)
}

/// The next time `schedule` fires after `now`.
pub fn next_time(schedule: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let cron = croner::Cron::from_str(schedule).ok()?;
    cron.find_next_occurrence(&now, false).ok()
}

/// The wait before automatic retry number `attempt` (1 for the first retry):
/// `delay_secs` doubled for each earlier retry, at most a day.
pub fn retry_wait(delay_secs: i32, attempt: i32) -> chrono::Duration {
    let doublings = u32::try_from(attempt.saturating_sub(1).clamp(0, 16)).unwrap_or(0);
    let secs = i64::from(delay_secs.max(1)).saturating_mul(1_i64 << doublings);
    chrono::Duration::seconds(secs.min(86_400))
}

pub fn run_status(status: &str) -> pb::RunStatus {
    match status {
        "requested" => pb::RunStatus::Requested,
        "staged" => pb::RunStatus::Staged,
        "checked" => pb::RunStatus::Checked,
        "committed" => pb::RunStatus::Committed,
        "failed" => pb::RunStatus::Failed,
        _ => pb::RunStatus::Unspecified,
    }
}

/// Reads a run selected with [`RUN_COLUMNS`].
pub fn run_from_row(row: &PgRow) -> Result<pb::Run, sqlx::Error> {
    let status: String = row.try_get("status")?;
    let finished: Option<DateTime<Utc>> = row.try_get("finished_at")?;
    let retry_of: Option<Uuid> = row.try_get("retry_of")?;
    let retry_at: Option<DateTime<Utc>> = row.try_get("retry_at")?;
    Ok(pb::Run {
        id: row.try_get::<Uuid, _>("id")?.to_string(),
        pipeline_id: row.try_get::<Uuid, _>("pipeline_id")?.to_string(),
        status: run_status(&status) as i32,
        requested_by: row.try_get("requested_by")?,
        requested_at: Some(timestamp(row.try_get("requested_at")?)),
        finished_at: finished.map(timestamp),
        rows_read: row.try_get("rows_read")?,
        rows_loaded: row.try_get("rows_loaded")?,
        rows_rejected: row.try_get("rows_rejected")?,
        error: row.try_get("error")?,
        snapshot_id: row.try_get("snapshot_id")?,
        kind: row.try_get("kind")?,
        retry_of: retry_of.map(|id| id.to_string()),
        attempt: row.try_get("attempt")?,
        failed_stage: row.try_get("failed_stage")?,
        cursor_start: row.try_get("cursor_start")?,
        cursor_end: row.try_get("cursor_end")?,
        backfill_from: row.try_get("backfill_from")?,
        backfill_to: row.try_get("backfill_to")?,
        retry_at: retry_at.map(timestamp),
        pipeline_version: row.try_get("pipeline_version")?,
        trial_base_snapshot: row.try_get("trial_base_snapshot")?,
        table_rows: row.try_get("table_rows")?,
    })
}

/// Reads a pipeline selected with [`PIPELINE_COLUMNS`], with its next
/// scheduled time and (if given) its last run.
pub fn pipeline_from_row(
    row: &PgRow,
    last_run: Option<pb::Run>,
) -> Result<pb::Pipeline, sqlx::Error> {
    let write_mode: String = row.try_get("write_mode")?;
    let write_mode = match write_mode.as_str() {
        "append" => pb::WriteMode::Append,
        "merge" => pb::WriteMode::Merge,
        "replace" => pb::WriteMode::Replace,
        _ => pb::WriteMode::Unspecified,
    };
    let schedule: Option<String> = row.try_get("schedule")?;
    let columns: serde_json::Value = row.try_get("columns")?;
    let checks: serde_json::Value = row.try_get("checks")?;
    let column_map: serde_json::Value = row.try_get("column_map")?;
    Ok(pb::Pipeline {
        id: row.try_get::<Uuid, _>("id")?.to_string(),
        name: row.try_get("name")?,
        source_id: row.try_get::<Uuid, _>("source_id")?.to_string(),
        target_table: row.try_get("target_table")?,
        write_mode: write_mode as i32,
        primary_key: row.try_get("primary_key")?,
        cursor_column: row.try_get("cursor_column")?,
        next_run_at: schedule
            .as_deref()
            .and_then(|s| next_time(s, Utc::now()))
            .map(timestamp),
        schedule,
        version: row.try_get("version")?,
        created_at: Some(timestamp(row.try_get("created_at")?)),
        columns_json: columns.to_string(),
        checks_json: checks.to_string(),
        max_reject_fraction: row.try_get("max_reject_fraction")?,
        max_retries: row.try_get("max_retries")?,
        retry_delay_secs: row.try_get("retry_delay_secs")?,
        cursor_value: row.try_get("cursor_value")?,
        last_run,
        column_map_json: column_map.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn schedules() {
        let at = |h, m| Utc.with_ymd_and_hms(2026, 12, 16, h, m, 0).unwrap();
        // Daily at 02:00: due once 02:00 has passed since the last run.
        assert_eq!(due_time("0 2 * * *", at(1, 0), at(2, 30)), Some(at(2, 0)));
        assert_eq!(due_time("0 2 * * *", at(2, 0), at(2, 30)), None);
        assert_eq!(due_time("0 2 * * *", at(1, 0), at(1, 59)), None);
        // Missed several times: one run, for the latest time.
        assert_eq!(due_time("0 * * * *", at(1, 0), at(5, 30)), Some(at(5, 0)));
        assert_eq!(
            next_time("0 2 * * *", at(2, 30)),
            Some(at(2, 0) + chrono::Duration::days(1))
        );
    }

    #[test]
    fn retry_waits_double() {
        assert_eq!(retry_wait(300, 1).num_seconds(), 300);
        assert_eq!(retry_wait(300, 2).num_seconds(), 600);
        assert_eq!(retry_wait(300, 3).num_seconds(), 1200);
        assert_eq!(retry_wait(3600, 10).num_seconds(), 86_400);
    }
}

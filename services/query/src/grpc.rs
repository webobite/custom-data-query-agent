//! gRPC handlers. Each request is checked again here, even though the
//! gateway already checked it, so the service is safe if reached another way.
//!
//! Phase 5 adds three things in front of the engine: each caller sees only
//! its own tenant's data, each tenant may run a bounded number of queries at
//! once on this copy, and answers are cached by tenant, request and data
//! version (see [`crate::cache`]).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use cdq_common::internal_auth::caller;
use cdq_common::{AuthContext, Scope};
use cdq_contracts::query::v1 as pb;
use chrono::NaiveDate;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};
use tonic::{Request, Response, Status};

use crate::Settings;
use crate::cache::{Key, ResultCache};
use crate::engine::{
    DateRange, Engine, MAX_HOURS, MAX_LIMIT, MAX_OFFSET, MAX_TEXT_LEN, MAX_TEXT_VALUES,
    NumberRange, Query, QueryError, SortField,
};

/// Per-tenant query slots on this copy of the service.
struct TenantSlots {
    per_tenant: usize,
    wait: Duration,
    slots: Mutex<HashMap<String, Arc<Semaphore>>>,
}

/// A query slot, held while the query runs. Keeps the in-flight gauge true.
#[derive(Debug)]
struct Slot {
    _permit: OwnedSemaphorePermit,
}

impl Drop for Slot {
    fn drop(&mut self) {
        metrics::gauge!("cdq_query_inflight").decrement(1.0);
    }
}

impl TenantSlots {
    fn new(per_tenant: usize, wait_ms: u64) -> Self {
        Self {
            per_tenant: per_tenant.max(1),
            wait: Duration::from_millis(wait_ms),
            slots: Mutex::new(HashMap::new()),
        }
    }

    async fn acquire(&self, tenant: &str) -> Result<Slot, Status> {
        let semaphore = {
            let mut slots = self
                .slots
                .lock()
                .map_err(|_| Status::internal("query failed"))?;
            if slots.len() > 10_000 {
                // Forget idle tenants; a busy one keeps its semaphore alive
                // through the permits it holds.
                slots.retain(|_, s| Arc::strong_count(s) > 1);
            }
            slots
                .entry(tenant.to_string())
                .or_insert_with(|| Arc::new(Semaphore::new(self.per_tenant)))
                .clone()
        };
        match tokio::time::timeout(self.wait, semaphore.acquire_owned()).await {
            Ok(Ok(permit)) => {
                metrics::gauge!("cdq_query_inflight").increment(1.0);
                Ok(Slot { _permit: permit })
            }
            _ => {
                metrics::counter!("cdq_query_tenant_queue_full_total").increment(1);
                tracing::warn!(tenant, "tenant has too many queries running");
                Err(Status::resource_exhausted(
                    "too many queries are running for this tenant; try again shortly",
                ))
            }
        }
    }
}

/// Counts and times one call by method and outcome (`ok`, `cached` or `error`).
fn observe(method: &'static str, started: Instant, outcome: &'static str) {
    metrics::counter!("cdq_query_requests_total", "method" => method, "outcome" => outcome)
        .increment(1);
    metrics::histogram!("cdq_query_seconds", "method" => method)
        .record(started.elapsed().as_secs_f64());
}

pub struct QueryGrpc {
    engine: Option<Arc<Engine>>,
    timeout: Duration,
    /// The only tenant whose data this copy serves.
    data_tenant: String,
    slots: TenantSlots,
    queries: ResultCache<pb::RunQueryResponse>,
    sql: ResultCache<pb::RunSqlResponse>,
}

impl QueryGrpc {
    pub fn new(engine: Option<Arc<Engine>>, settings: &Settings) -> Self {
        let ttl = Duration::from_secs(settings.cache_ttl_secs);
        // The two kinds of answer share the configured size.
        let half = settings.cache_max_bytes / 2;
        Self {
            engine,
            timeout: Duration::from_millis(settings.timeout_ms.max(1)),
            data_tenant: settings.data_tenant.clone(),
            slots: TenantSlots::new(settings.tenant_max_concurrent, settings.queue_wait_ms),
            queries: ResultCache::new(half, ttl),
            sql: ResultCache::new(half, ttl),
        }
    }

    #[allow(clippy::result_large_err)]
    fn engine(&self) -> Result<&Arc<Engine>, Status> {
        self.engine
            .as_ref()
            .ok_or_else(|| Status::unavailable("data is not available"))
    }

    /// The engine, for a caller whose tenant owns the data. Any other tenant
    /// is told there is nothing here, the same answer as for a missing table.
    #[allow(clippy::result_large_err)]
    fn engine_for(&self, ctx: &AuthContext) -> Result<&Arc<Engine>, Status> {
        if ctx.tenant_id != self.data_tenant {
            return Err(Status::not_found("no data for this tenant"));
        }
        self.engine()
    }
}

#[tonic::async_trait]
impl pb::query_service_server::QueryService for QueryGrpc {
    async fn run_query(
        &self,
        request: Request<pb::RunQueryRequest>,
    ) -> Result<Response<pb::RunQueryResponse>, Status> {
        let started = Instant::now();
        let ctx = caller(&request)?;
        ctx.require(Scope::Read)?;
        let engine = self.engine_for(&ctx)?.clone();
        let query = to_query(request.into_inner())?;
        // The checked query, not the raw request, so two spellings of the
        // same query share an entry.
        let key = Key::new(&[
            b"query",
            ctx.tenant_id.as_bytes(),
            engine.version().as_bytes(),
            format!("{query:?}").as_bytes(),
        ]);
        if let Some(hit) = self.queries.get(&key) {
            observe("run_query", started, "cached");
            return Ok(Response::new(hit));
        }
        let _slot = self.slots.acquire(&ctx.tenant_id).await?;
        let (rows, total) = match engine.run(query, self.timeout).await {
            Ok(answer) => answer,
            Err(e) => {
                observe("run_query", started, "error");
                return Err(status(e));
            }
        };
        let rows_json =
            serde_json::to_vec(&rows).map_err(|_| Status::internal("could not encode rows"))?;
        tracing::info!(total, returned = rows.len(), "query served");
        let response = pb::RunQueryResponse {
            rows_json,
            total_matches: total,
        };
        self.queries
            .put(key, response.clone(), response.rows_json.len() + 64);
        observe("run_query", started, "ok");
        Ok(Response::new(response))
    }

    async fn describe_table(
        &self,
        request: Request<pb::DescribeTableRequest>,
    ) -> Result<Response<pb::DescribeTableResponse>, Status> {
        let ctx = caller(&request)?;
        ctx.require(Scope::Read)?;
        let engine = self.engine_for(&ctx)?.clone();
        let d = tokio::task::spawn_blocking(move || engine.describe())
            .await
            .map_err(|_| Status::internal("describe failed"))?
            .map_err(|e| {
                tracing::error!(error = %e, "describe failed");
                Status::internal("describe failed")
            })?;
        let values: HashMap<String, pb::StringList> = d
            .values
            .into_iter()
            .map(|(k, v)| (k, pb::StringList { values: v }))
            .collect();
        Ok(Response::new(pb::DescribeTableResponse {
            columns: d.columns,
            records: d.records,
            values,
            join_date_min: d.join_date_range.as_ref().map(|r| r.0.clone()),
            join_date_max: d.join_date_range.map(|r| r.1),
            project_hours_min: d.project_hours_range.map(|r| r.0),
            project_hours_max: d.project_hours_range.map(|r| r.1),
        }))
    }

    async fn describe_sql_tables(
        &self,
        request: Request<pb::DescribeSqlTablesRequest>,
    ) -> Result<Response<pb::DescribeSqlTablesResponse>, Status> {
        let ctx = caller(&request)?;
        ctx.require(Scope::Read)?;
        let admin = ctx.has(Scope::Admin);
        let engine = self.engine_for(&ctx)?.clone();
        let (tables, max_rows) = tokio::task::spawn_blocking(move || engine.describe_sql(admin))
            .await
            .map_err(|_| Status::internal("describe failed"))?
            .map_err(status)?;
        let tables = tables
            .into_iter()
            .map(|t| pb::SqlTable {
                name: t.name,
                columns: t
                    .columns
                    .into_iter()
                    .map(|c| pb::SqlColumn {
                        name: c.name,
                        r#type: c.ty,
                        personal: c.personal,
                        masked: c.masked,
                    })
                    .collect(),
                value_hints: t
                    .value_hints
                    .into_iter()
                    .map(|(k, v)| (k, pb::StringList { values: v }))
                    .collect(),
                records: t.records,
            })
            .collect();
        Ok(Response::new(pb::DescribeSqlTablesResponse {
            tables,
            max_rows,
        }))
    }

    async fn run_sql(
        &self,
        request: Request<pb::RunSqlRequest>,
    ) -> Result<Response<pb::RunSqlResponse>, Status> {
        let started = Instant::now();
        let ctx = caller(&request)?;
        ctx.require(Scope::Read)?;
        let admin = ctx.has(Scope::Admin);
        let engine = self.engine_for(&ctx)?.clone();
        let r = request.into_inner();
        if r.limit == 0 || r.limit > MAX_LIMIT {
            return Err(Status::invalid_argument(format!(
                "limit must be between 1 and {MAX_LIMIT}"
            )));
        }
        if r.offset > MAX_OFFSET {
            return Err(Status::invalid_argument(format!(
                "offset must be at most {MAX_OFFSET}"
            )));
        }
        // Masking depends on the admin scope, so it is part of the key. The
        // SQL is keyed as sent; the guard checks it again on a miss, and a
        // refused statement is never cached.
        let key = Key::new(&[
            b"sql",
            ctx.tenant_id.as_bytes(),
            engine.version().as_bytes(),
            if admin { b"admin" } else { b"masked" },
            &r.limit.to_le_bytes(),
            &r.offset.to_le_bytes(),
            r.sql.as_bytes(),
        ]);
        if let Some(hit) = self.sql.get(&key) {
            observe("run_sql", started, "cached");
            return Ok(Response::new(hit));
        }
        let _slot = self.slots.acquire(&ctx.tenant_id).await?;
        let answer = match engine
            .run_sql(&r.sql, admin, r.limit, r.offset, self.timeout)
            .await
        {
            Ok(answer) => answer,
            Err(e) => {
                observe("run_sql", started, "error");
                return Err(status(e));
            }
        };
        let rows_json = serde_json::to_vec(&answer.rows)
            .map_err(|_| Status::internal("could not encode rows"))?;
        tracing::info!(
            total = answer.total,
            returned = answer.rows.len(),
            masked = !answer.masked.is_empty(),
            "checked SQL served"
        );
        let response = pb::RunSqlResponse {
            sql: answer.sql,
            columns: answer.columns,
            rows_json,
            total_rows: answer.total,
            capped: answer.capped,
            masked_columns: answer.masked,
            tables: answer.tables,
        };
        let bytes = response.rows_json.len() + response.sql.len() + 256;
        self.sql.put(key, response.clone(), bytes);
        observe("run_sql", started, "ok");
        Ok(Response::new(response))
    }

    async fn status(
        &self,
        request: Request<pb::StatusRequest>,
    ) -> Result<Response<pb::StatusResponse>, Status> {
        caller(&request)?;
        Ok(Response::new(match &self.engine {
            Some(e) => pb::StatusResponse {
                ready: true,
                records: e.records(),
            },
            None => pb::StatusResponse {
                ready: false,
                records: 0,
            },
        }))
    }
}

/// Maps an engine error to a status. A refusal carries its reason code in
/// the `cdq-refusal` metadata, so callers can tell refusals apart.
fn status(e: QueryError) -> Status {
    match e {
        QueryError::Invalid(m) => Status::invalid_argument(m),
        QueryError::Timeout => Status::deadline_exceeded("query timed out"),
        QueryError::Refused(refusal) => {
            let mut status = Status::failed_precondition(refusal.message);
            if let Ok(code) = refusal.reason.code().parse() {
                status
                    .metadata_mut()
                    .insert(cdq_sqlguard::REFUSAL_METADATA, code);
            }
            status
        }
        QueryError::Sql(class) => {
            Status::invalid_argument(format!("the SQL could not run ({class})"))
        }
        QueryError::Internal(m) => {
            tracing::error!(error = %m, "query failed");
            Status::internal("query failed")
        }
    }
}

#[allow(clippy::result_large_err)]
fn text(field: &str, filter: Option<pb::TextFilter>) -> Result<Option<Vec<String>>, Status> {
    let Some(filter) = filter else {
        return Ok(None);
    };
    if filter.values.is_empty() || filter.values.len() > MAX_TEXT_VALUES {
        return Err(Status::invalid_argument(format!(
            "{field} needs 1 to {MAX_TEXT_VALUES} values"
        )));
    }
    filter
        .values
        .into_iter()
        .map(|v| clean_text(field, &v))
        .collect::<Result<Vec<_>, _>>()
        .map(Some)
}

#[allow(clippy::result_large_err)]
fn clean_text(field: &str, value: &str) -> Result<String, Status> {
    let v = value.trim();
    let len = v.chars().count();
    if len == 0 || len > MAX_TEXT_LEN {
        return Err(Status::invalid_argument(format!(
            "{field} values must be 1 to {MAX_TEXT_LEN} characters"
        )));
    }
    Ok(v.to_lowercase())
}

#[allow(clippy::result_large_err)]
fn hours(field: &str, v: Option<f64>) -> Result<Option<f64>, Status> {
    match v {
        Some(x) if !x.is_finite() || x.abs() > MAX_HOURS => Err(Status::invalid_argument(format!(
            "{field} must be a number between -{MAX_HOURS} and {MAX_HOURS}"
        ))),
        other => Ok(other),
    }
}

#[allow(clippy::result_large_err)]
fn date(field: &str, v: Option<String>) -> Result<Option<NaiveDate>, Status> {
    v.map(|s| {
        NaiveDate::parse_from_str(&s, "%Y-%m-%d")
            .map_err(|_| Status::invalid_argument(format!("{field} must be a YYYY-MM-DD date")))
    })
    .transpose()
}

#[allow(clippy::result_large_err)]
pub(crate) fn to_query(r: pb::RunQueryRequest) -> Result<Query, Status> {
    if r.limit == 0 || r.limit > MAX_LIMIT {
        return Err(Status::invalid_argument(format!(
            "limit must be 1 to {MAX_LIMIT}"
        )));
    }
    if r.offset > MAX_OFFSET {
        return Err(Status::invalid_argument(format!(
            "offset must be 0 to {MAX_OFFSET}"
        )));
    }
    let mut query = Query {
        limit: r.limit,
        offset: r.offset,
        ..Default::default()
    };
    if let Some(f) = r.filters {
        for (name, filter) in [
            ("name", f.name),
            ("department", f.department),
            ("role", f.role),
            ("status", f.status),
        ] {
            if let Some(values) = text(name, filter)? {
                query.text.push((name, values));
            }
        }
    }
    if let Some(ranges) = r.ranges {
        if let Some(h) = ranges.project_hours {
            query.project_hours = NumberRange {
                gt: hours("gt", h.gt)?,
                gte: hours("gte", h.gte)?,
                lt: hours("lt", h.lt)?,
                lte: hours("lte", h.lte)?,
            };
        }
        if let Some(d) = ranges.join_date {
            query.join_date = DateRange {
                after: date("after", d.after)?,
                before: date("before", d.before)?,
                gte: date("gte", d.gte)?,
                lte: date("lte", d.lte)?,
            };
        }
    }
    if let Some(s) = r.search {
        query.search = Some(clean_text("search", &s)?);
    }
    if let Some(sort) = r.sort {
        let field = match pb::SortField::try_from(sort.field) {
            Ok(pb::SortField::Id) => SortField::Id,
            Ok(pb::SortField::Name) => SortField::Name,
            Ok(pb::SortField::Department) => SortField::Department,
            Ok(pb::SortField::Role) => SortField::Role,
            Ok(pb::SortField::Status) => SortField::Status,
            Ok(pb::SortField::ProjectHours) => SortField::ProjectHours,
            Ok(pb::SortField::JoinDate) => SortField::JoinDate,
            _ => return Err(Status::invalid_argument("unknown sort field")),
        };
        let asc = !matches!(pb::SortOrder::try_from(sort.order), Ok(pb::SortOrder::Desc));
        query.sort = Some((field, asc));
    }
    Ok(query)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> pb::RunQueryRequest {
        pb::RunQueryRequest {
            limit: 20,
            ..Default::default()
        }
    }

    #[test]
    fn limit_is_bounded() {
        for limit in [0, 101, 10_000_000] {
            let mut r = base();
            r.limit = limit;
            assert!(to_query(r).is_err());
        }
    }

    #[test]
    fn text_is_trimmed_and_lowered() {
        let mut r = base();
        r.filters = Some(pb::Filters {
            department: Some(pb::TextFilter {
                values: vec!["  Engineering ".into()],
            }),
            ..Default::default()
        });
        let q = to_query(r).unwrap();
        assert_eq!(
            q.text,
            vec![("department", vec!["engineering".to_string()])]
        );
    }

    #[test]
    fn unspecified_sort_field_is_refused() {
        let mut r = base();
        r.sort = Some(pb::Sort { field: 0, order: 0 });
        assert!(to_query(r).is_err());
    }

    #[test]
    fn bad_dates_and_hours_are_refused() {
        let mut r = base();
        r.ranges = Some(pb::Ranges {
            join_date: Some(pb::DateRange {
                after: Some("2023-13-01".into()),
                ..Default::default()
            }),
            project_hours: None,
        });
        assert!(to_query(r).is_err());
        let mut r = base();
        r.ranges = Some(pb::Ranges {
            project_hours: Some(pb::NumberRange {
                gt: Some(f64::NAN),
                ..Default::default()
            }),
            join_date: None,
        });
        assert!(to_query(r).is_err());
    }
}

#[cfg(test)]
mod tenant_tests {
    use std::io::Write;

    use super::*;
    use pb::query_service_server::QueryService;

    fn service(tenant_max: usize) -> (QueryGrpc, tempfile::NamedTempFile) {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(
            b"id,name,department,project_hours,join_date,status,role\n\
              1,Alice,Engineering,120,2023-01-15,active,Dev\n\
              2,Bob,Sales,80,2022-07-01,active,Rep\n",
        )
        .unwrap();
        let settings = Settings {
            grpc_addr: String::new(),
            data_file: file.path().to_path_buf(),
            memory_limit_mb: 128,
            threads: 1,
            timeout_ms: 5_000,
            personal_columns: vec![],
            sql_max_rows: 100,
            data_tenant: "default".into(),
            tenant_max_concurrent: tenant_max,
            queue_wait_ms: 50,
            cache_max_bytes: 1024 * 1024,
            cache_ttl_secs: 60,
        };
        let engine = Arc::new(Engine::load(&settings).unwrap());
        (QueryGrpc::new(Some(engine), &settings), file)
    }

    fn as_tenant<T>(tenant: &str, msg: T) -> Request<T> {
        let mut r = Request::new(msg);
        r.extensions_mut().insert(AuthContext {
            tenant_id: tenant.into(),
            subject: "test".into(),
            scopes: vec![Scope::Read],
        });
        r
    }

    fn sql() -> pb::RunSqlRequest {
        pb::RunSqlRequest {
            sql: "SELECT count(*) AS n FROM employees".into(),
            limit: 10,
            offset: 0,
        }
    }

    #[tokio::test]
    async fn other_tenants_see_no_data() {
        let (svc, _f) = service(4);
        let ok = svc.run_sql(as_tenant("default", sql())).await.unwrap();
        assert_eq!(ok.get_ref().total_rows, 1);
        let err = svc.run_sql(as_tenant("acme", sql())).await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        let err = svc
            .describe_sql_tables(as_tenant("acme", pb::DescribeSqlTablesRequest::default()))
            .await
            .unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
    }

    #[tokio::test]
    async fn repeated_sql_is_served_from_the_cache() {
        let (svc, _f) = service(4);
        let first = svc.run_sql(as_tenant("default", sql())).await.unwrap();
        let second = svc.run_sql(as_tenant("default", sql())).await.unwrap();
        assert_eq!(first.get_ref(), second.get_ref());
        assert_eq!(svc.sql.len(), 1);
    }

    #[tokio::test]
    async fn a_busy_tenant_waits_then_is_told_to_retry() {
        let slots = TenantSlots::new(1, 50);
        let held = slots.acquire("acme").await.unwrap();
        let err = slots.acquire("acme").await.unwrap_err();
        assert_eq!(err.code(), tonic::Code::ResourceExhausted);
        // Another tenant is not held up.
        let _other = slots.acquire("globex").await.unwrap();
        drop(held);
        let _again = slots.acquire("acme").await.unwrap();
    }
}

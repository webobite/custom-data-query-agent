//! The DuckDB engine behind the query service.
//!
//! Every query is built from a fixed set of whitelisted operations. Values
//! from the request are always bound as parameters, never written into SQL
//! text, and text matching is literal (`strpos`), never a pattern or a
//! regular expression.

use std::sync::Mutex;
use std::time::Duration;

use chrono::NaiveDate;
use duckdb::types::{Value, ValueRef};
use duckdb::{Connection, params_from_iter};
use serde_json::{Map, Number, Value as Json};

use crate::Settings;

mod sql;
pub use sql::{SqlAnswer, SqlColumn, SqlTable};

/// The table the sample CSV is loaded into.
const TABLE: &str = "employees";
/// A hidden column that keeps the file's row order, so sorting is stable and
/// unsorted results come back in file order, as pandas does.
const ROW: &str = "__cdq_row";

pub const TEXT_COLUMNS: [&str; 4] = ["name", "department", "role", "status"];
const NUMERIC_COLUMNS: [(&str, &str); 2] = [("id", "BIGINT"), ("project_hours", "DOUBLE")];
const DATE_COLUMNS: [&str; 1] = ["join_date"];
/// Columns whose known values `DescribeTable` lists.
const VALUE_COLUMNS: [&str; 3] = ["department", "status", "role"];

pub const MAX_LIMIT: u32 = 100;
pub const MAX_OFFSET: u32 = 100_000;
pub const MAX_TEXT_LEN: usize = 100;
pub const MAX_TEXT_VALUES: usize = 20;
pub const MAX_HOURS: f64 = 1_000_000.0;

#[derive(Debug, thiserror::Error)]
pub enum QueryError {
    /// The request breaks a rule (the gateway checks first; this is the backstop).
    #[error("invalid query: {0}")]
    Invalid(String),
    /// The query ran longer than the time limit.
    #[error("query timed out")]
    Timeout,
    /// The SQL guard refused the SQL.
    #[error("refused: {0}")]
    Refused(cdq_sqlguard::Refusal),
    /// Checked SQL that DuckDB could not run, such as a type mismatch. Holds
    /// only DuckDB's error class (for example `Binder Error`), never its
    /// message, which can quote values.
    #[error("the SQL could not run ({0})")]
    Sql(String),
    /// Anything else. The detail is logged, never sent to the caller.
    #[error("internal error: {0}")]
    Internal(String),
}

impl From<duckdb::Error> for QueryError {
    fn from(e: duckdb::Error) -> Self {
        QueryError::Internal(e.to_string())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SortField {
    Id,
    Name,
    Department,
    Role,
    Status,
    ProjectHours,
    JoinDate,
}

impl SortField {
    fn column(self) -> &'static str {
        match self {
            SortField::Id => "id",
            SortField::Name => "name",
            SortField::Department => "department",
            SortField::Role => "role",
            SortField::Status => "status",
            SortField::ProjectHours => "project_hours",
            SortField::JoinDate => "join_date",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct NumberRange {
    pub gt: Option<f64>,
    pub gte: Option<f64>,
    pub lt: Option<f64>,
    pub lte: Option<f64>,
}

#[derive(Debug, Clone, Default)]
pub struct DateRange {
    pub after: Option<NaiveDate>,
    pub before: Option<NaiveDate>,
    pub gte: Option<NaiveDate>,
    pub lte: Option<NaiveDate>,
}

/// A query, already checked against every rule.
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// Text filters by column; each holds lower-cased values.
    pub text: Vec<(&'static str, Vec<String>)>,
    pub project_hours: NumberRange,
    pub join_date: DateRange,
    pub search: Option<String>,
    pub sort: Option<(SortField, bool)>,
    pub limit: u32,
    pub offset: u32,
}

/// What `DescribeTable` returns.
#[derive(Debug, Clone, Default)]
pub struct Description {
    pub columns: Vec<String>,
    pub records: u64,
    pub values: Vec<(String, Vec<String>)>,
    pub join_date_range: Option<(String, String)>,
    pub project_hours_range: Option<(f64, f64)>,
}

pub struct Engine {
    // Held only to clone fresh connections; each query uses its own.
    root: Mutex<Connection>,
    columns: Vec<String>,
    records: u64,
    /// Each column's DuckDB type, in table order (the hidden row column left out).
    types: Vec<(String, String)>,
    /// Columns tagged as personal data, as named in the file.
    personal: Vec<String>,
    /// What checked SQL may read.
    policy: cdq_sqlguard::Policy,
    /// The data's version: a hash of the file it was loaded from. Part of
    /// every result cache key, so new data never serves an old answer.
    version: String,
}

impl Engine {
    /// Loads the CSV into an in-memory DuckDB database, typed as the Python
    /// server types it: numbers and dates that do not parse become null.
    pub fn load(settings: &Settings) -> anyhow::Result<Self> {
        let path = &settings.data_file;
        anyhow::ensure!(path.is_file(), "data file not found");
        let version = {
            use sha2::Digest;
            let bytes = std::fs::read(path)?;
            hex::encode(&sha2::Sha256::digest(&bytes)[..12])
        };
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(&format!(
            "SET memory_limit='{}MB'; SET threads=1; SET preserve_insertion_order=true;",
            settings.memory_limit_mb.max(64)
        ))?;
        let path_literal = sql_string(&path.to_string_lossy());
        conn.execute_batch(&format!(
            "CREATE TEMP TABLE raw AS SELECT * FROM read_csv({path_literal}, header=true, all_varchar=true);"
        ))?;
        let mut stmt = conn.prepare(
            "SELECT column_name FROM information_schema.columns \
             WHERE table_name = 'raw' ORDER BY ordinal_position",
        )?;
        let columns: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .collect::<Result<_, _>>()?;
        drop(stmt);
        anyhow::ensure!(!columns.is_empty(), "data file has no columns");
        anyhow::ensure!(
            !columns.iter().any(|c| c == ROW),
            "data file uses a reserved column name"
        );

        let select: Vec<String> = columns
            .iter()
            .map(|c| {
                let q = ident(c);
                if let Some((_, ty)) = NUMERIC_COLUMNS.iter().find(|(n, _)| n == c) {
                    format!("TRY_CAST({q} AS {ty}) AS {q}")
                } else if DATE_COLUMNS.contains(&c.as_str()) {
                    format!("TRY_CAST({q} AS DATE) AS {q}")
                } else {
                    q
                }
            })
            .collect();
        conn.execute_batch(&format!(
            "CREATE TABLE {TABLE} AS SELECT row_number() OVER () AS {ROW}, {} FROM raw; DROP TABLE raw;",
            select.join(", ")
        ))?;
        let records: i64 =
            conn.query_row(&format!("SELECT count(*) FROM {TABLE}"), [], |r| r.get(0))?;
        let (types, personal) = sql::create_views(&conn, &columns, &settings.personal_columns)?;
        let mut policy = cdq_sqlguard::Policy::new(settings.sql_max_rows);
        policy.allow_table(TABLE, &columns);

        // From here on the database cannot read or write files, and the
        // settings cannot be changed by any later statement.
        conn.execute_batch(&format!(
            "SET threads={}; SET enable_external_access=false; SET lock_configuration=true;",
            settings.threads.max(1)
        ))?;

        Ok(Self {
            root: Mutex::new(conn),
            columns,
            records: u64::try_from(records).unwrap_or(0),
            types,
            personal,
            policy,
            version,
        })
    }

    pub fn records(&self) -> u64 {
        self.records
    }

    /// The version of the data this engine serves.
    pub fn version(&self) -> &str {
        &self.version
    }

    fn connection(&self) -> Result<Connection, QueryError> {
        let root = self
            .root
            .lock()
            .map_err(|_| QueryError::Internal("connection lock poisoned".into()))?;
        Ok(root.try_clone()?)
    }

    fn has(&self, column: &str) -> bool {
        self.columns.iter().any(|c| c == column)
    }

    /// Runs a query and returns (page of rows, total matches). Stops the query
    /// if it runs longer than `timeout`.
    pub async fn run(
        self: &std::sync::Arc<Self>,
        query: Query,
        timeout: Duration,
    ) -> Result<(Vec<Json>, u64), QueryError> {
        let conn = self.connection()?;
        let interrupt = conn.interrupt_handle();
        let engine = self.clone();
        let task = tokio::task::spawn_blocking(move || engine.run_blocking(&conn, &query));
        match tokio::time::timeout(timeout, task).await {
            Ok(joined) => joined.map_err(|e| QueryError::Internal(e.to_string()))?,
            Err(_) => {
                interrupt.interrupt();
                Err(QueryError::Timeout)
            }
        }
    }

    fn run_blocking(&self, conn: &Connection, q: &Query) -> Result<(Vec<Json>, u64), QueryError> {
        let mut clauses: Vec<String> = Vec::new();
        let mut params: Vec<Value> = Vec::new();

        for (column, values) in &q.text {
            if !self.has(column) || values.is_empty() {
                continue;
            }
            let col = ident(column);
            if *column == "role" {
                // Partial match: "manager" finds "Marketing Manager". Literal text only.
                let parts: Vec<String> = values
                    .iter()
                    .map(|v| {
                        params.push(Value::Text(v.clone()));
                        format!("coalesce(strpos(lower({col}), ?) > 0, false)")
                    })
                    .collect();
                clauses.push(format!("({})", parts.join(" OR ")));
            } else {
                let marks: Vec<&str> = values
                    .iter()
                    .map(|v| {
                        params.push(Value::Text(v.clone()));
                        "?"
                    })
                    .collect();
                clauses.push(format!(
                    "coalesce(lower({col}) IN ({}), false)",
                    marks.join(", ")
                ));
            }
        }

        if self.has("project_hours") {
            let h = &q.project_hours;
            for (op, value) in [(">", h.gt), (">=", h.gte), ("<", h.lt), ("<=", h.lte)] {
                if let Some(v) = value {
                    params.push(Value::Double(v));
                    clauses.push(format!("project_hours {op} ?"));
                }
            }
        }
        if self.has("join_date") {
            let d = &q.join_date;
            for (op, value) in [
                (">", d.after),
                (">=", d.gte),
                ("<", d.before),
                ("<=", d.lte),
            ] {
                if let Some(v) = value {
                    params.push(Value::Text(v.format("%Y-%m-%d").to_string()));
                    clauses.push(format!("join_date {op} CAST(? AS DATE)"));
                }
            }
        }

        if let Some(needle) = &q.search {
            let parts: Vec<String> = TEXT_COLUMNS
                .iter()
                .filter(|c| self.has(c))
                .map(|c| {
                    params.push(Value::Text(needle.clone()));
                    format!("coalesce(strpos(lower({}), ?) > 0, false)", ident(c))
                })
                .collect();
            if parts.is_empty() {
                clauses.push("false".into());
            } else {
                clauses.push(format!("({})", parts.join(" OR ")));
            }
        }

        let where_sql = if clauses.is_empty() {
            String::new()
        } else {
            format!(" WHERE {}", clauses.join(" AND "))
        };

        let total: i64 = conn.query_row(
            &format!("SELECT count(*) FROM {TABLE}{where_sql}"),
            params_from_iter(params.iter()),
            |r| r.get(0),
        )?;

        let order_sql = match q.sort {
            Some((field, asc)) if self.has(field.column()) => format!(
                " ORDER BY {} {} NULLS LAST, {ROW} ASC",
                ident(field.column()),
                if asc { "ASC" } else { "DESC" }
            ),
            _ => format!(" ORDER BY {ROW} ASC"),
        };

        let select: Vec<String> = self
            .columns
            .iter()
            .map(|c| {
                if DATE_COLUMNS.contains(&c.as_str()) {
                    format!("strftime({0}, '%Y-%m-%d') AS {0}", ident(c))
                } else {
                    ident(c)
                }
            })
            .collect();
        let mut page_params = params.clone();
        page_params.push(Value::BigInt(i64::from(q.limit)));
        page_params.push(Value::BigInt(i64::from(q.offset)));
        let sql = format!(
            "SELECT {} FROM {TABLE}{where_sql}{order_sql} LIMIT ? OFFSET ?",
            select.join(", ")
        );
        let mut stmt = conn.prepare(&sql)?;
        let mut rows = stmt.query(params_from_iter(page_params.iter()))?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let mut obj = Map::new();
            for (i, name) in self.columns.iter().enumerate() {
                obj.insert(name.clone(), to_json(row.get_ref(i)?));
            }
            out.push(Json::Object(obj));
        }
        Ok((out, u64::try_from(total).unwrap_or(0)))
    }

    /// Columns, row count, known values and value ranges.
    pub fn describe(&self) -> Result<Description, QueryError> {
        let conn = self.connection()?;
        let mut values = Vec::new();
        for column in VALUE_COLUMNS {
            let mut list = Vec::new();
            if self.has(column) {
                let col = ident(column);
                let mut stmt = conn.prepare(&format!(
                    "SELECT DISTINCT CAST({col} AS VARCHAR) AS v FROM {TABLE} \
                     WHERE {col} IS NOT NULL ORDER BY v COLLATE \"binary\" LIMIT 50"
                ))?;
                list = stmt
                    .query_map([], |r| r.get::<_, String>(0))?
                    .collect::<Result<_, _>>()?;
            }
            values.push((column.to_string(), list));
        }
        let join_date_range = if self.has("join_date") {
            conn.query_row(
                &format!(
                    "SELECT strftime(min(join_date), '%Y-%m-%d'), strftime(max(join_date), '%Y-%m-%d') FROM {TABLE}"
                ),
                [],
                |r| Ok((r.get::<_, Option<String>>(0)?, r.get::<_, Option<String>>(1)?)),
            )
            .map(|(a, b)| a.zip(b))?
        } else {
            None
        };
        let project_hours_range = if self.has("project_hours") {
            conn.query_row(
                &format!("SELECT min(project_hours), max(project_hours) FROM {TABLE}"),
                [],
                |r| Ok((r.get::<_, Option<f64>>(0)?, r.get::<_, Option<f64>>(1)?)),
            )
            .map(|(a, b)| a.zip(b))?
        } else {
            None
        };
        Ok(Description {
            columns: self.columns.clone(),
            records: self.records,
            values,
            join_date_range,
            project_hours_range,
        })
    }
}

/// Quotes an identifier for SQL. Column names come from the CSV header, so
/// they are never trusted.
fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quotes a string literal for SQL. Used only for the data file path, which
/// comes from the operator's settings.
fn sql_string(s: &str) -> String {
    format!("'{}'", s.replace('\'', "''"))
}

fn to_json(value: ValueRef<'_>) -> Json {
    match value {
        ValueRef::Null => Json::Null,
        ValueRef::Boolean(b) => Json::Bool(b),
        ValueRef::TinyInt(i) => Json::from(i),
        ValueRef::SmallInt(i) => Json::from(i),
        ValueRef::Int(i) => Json::from(i),
        ValueRef::BigInt(i) => Json::from(i),
        ValueRef::UTinyInt(i) => Json::from(i),
        ValueRef::USmallInt(i) => Json::from(i),
        ValueRef::UInt(i) => Json::from(i),
        ValueRef::UBigInt(i) => Json::from(i),
        ValueRef::Float(f) => float_json(f64::from(f)),
        ValueRef::Double(f) => float_json(f),
        ValueRef::Text(bytes) => Json::String(String::from_utf8_lossy(bytes).into_owned()),
        ValueRef::HugeInt(i) => {
            i64::try_from(i).map_or_else(|_| Json::String(i.to_string()), Json::from)
        }
        ValueRef::UHugeInt(i) => {
            u64::try_from(i).map_or_else(|_| Json::String(i.to_string()), Json::from)
        }
        ValueRef::Decimal(d) => d
            .to_string()
            .parse::<f64>()
            .map_or_else(|_| Json::String(d.to_string()), float_json),
        ValueRef::Date32(days) => NaiveDate::from_ymd_opt(1970, 1, 1)
            .and_then(|epoch| epoch.checked_add_signed(chrono::TimeDelta::days(i64::from(days))))
            .map_or(Json::Null, |d| {
                Json::String(d.format("%Y-%m-%d").to_string())
            }),
        ValueRef::Timestamp(unit, v) => {
            let micros = match unit {
                duckdb::types::TimeUnit::Second => v.checked_mul(1_000_000),
                duckdb::types::TimeUnit::Millisecond => v.checked_mul(1_000),
                duckdb::types::TimeUnit::Microsecond => Some(v),
                duckdb::types::TimeUnit::Nanosecond => Some(v / 1_000),
            };
            micros
                .and_then(chrono::DateTime::from_timestamp_micros)
                .map_or(Json::Null, |t| {
                    Json::String(t.naive_utc().format("%Y-%m-%d %H:%M:%S%.f").to_string())
                })
        }
        other => match other.to_owned() {
            Value::Text(s) => Json::String(s),
            v => Json::String(format!("{v:?}")),
        },
    }
}

/// Whole numbers print as integers (120, not 120.0), as pandas prints an
/// integer column. NaN and infinity become null, which keeps the JSON valid.
fn float_json(f: f64) -> Json {
    if !f.is_finite() {
        return Json::Null;
    }
    if f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0 {
        #[allow(clippy::cast_possible_truncation)]
        return Json::from(f as i64);
    }
    Number::from_f64(f).map_or(Json::Null, Json::Number)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    use std::sync::Arc;

    fn engine(csv: &str) -> Arc<Engine> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(csv.as_bytes()).unwrap();
        let settings = Settings {
            grpc_addr: String::new(),
            data_file: file.path().to_path_buf(),
            memory_limit_mb: 128,
            threads: 1,
            timeout_ms: 5_000,
            personal_columns: vec!["name".into()],
            sql_max_rows: 1_000,
            data_tenant: "default".into(),
            tenant_max_concurrent: 8,
            queue_wait_ms: 2_000,
            cache_max_bytes: 16 * 1024 * 1024,
            cache_ttl_secs: 300,
        };
        let e = Engine::load(&settings).unwrap();
        Arc::new(e)
    }

    const CSV: &str = "id,name,department,project_hours,join_date,status,role\n\
        1,Alice,Engineering,120,2023-01-15,active,Senior Developer\n\
        2,Bob,Marketing,80.5,2023-03-22,active,Marketing Manager\n\
        3,Cara,Engineering,,bad-date,inactive,Lead Developer\n";

    fn q() -> Query {
        Query {
            limit: 20,
            ..Default::default()
        }
    }

    #[tokio::test]
    async fn loads_and_types_columns() {
        let e = engine(CSV);
        assert_eq!(e.records(), 3);
        let (rows, total) = e.run(q(), Duration::from_secs(5)).await.unwrap();
        assert_eq!(total, 3);
        assert_eq!(rows[0]["project_hours"], Json::from(120));
        assert_eq!(rows[1]["project_hours"], serde_json::json!(80.5));
        assert_eq!(rows[2]["project_hours"], Json::Null);
        assert_eq!(rows[2]["join_date"], Json::Null);
        assert_eq!(rows[0]["join_date"], Json::from("2023-01-15"));
    }

    #[tokio::test]
    async fn text_filters_are_literal() {
        let e = engine(CSV);
        let mut query = q();
        query.text = vec![("role", vec!["(a+)+$".into()])];
        let (rows, _) = e.run(query, Duration::from_secs(5)).await.unwrap();
        assert!(rows.is_empty());
        let mut query = q();
        query.search = Some("%".into());
        let (rows, _) = e.run(query, Duration::from_secs(5)).await.unwrap();
        assert!(rows.is_empty());
    }

    #[tokio::test]
    async fn sorts_with_nulls_last_and_stable_ties() {
        let e = engine(CSV);
        let mut query = q();
        query.sort = Some((SortField::ProjectHours, false));
        let (rows, _) = e.run(query, Duration::from_secs(5)).await.unwrap();
        let ids: Vec<i64> = rows.iter().map(|r| r["id"].as_i64().unwrap()).collect();
        assert_eq!(ids, vec![1, 2, 3]);
    }

    #[tokio::test]
    async fn date_ranges() {
        let e = engine(CSV);
        let mut query = q();
        query.join_date.after = NaiveDate::from_ymd_opt(2023, 2, 1);
        let (rows, total) = e.run(query, Duration::from_secs(5)).await.unwrap();
        assert_eq!(total, 1);
        assert_eq!(rows[0]["name"], Json::from("Bob"));
    }

    #[test]
    fn describes_values() {
        let e = engine(CSV);
        let d = e.describe().unwrap();
        assert_eq!(d.records, 3);
        assert_eq!(d.values[0].1, vec!["Engineering", "Marketing"]);
        assert_eq!(
            d.join_date_range,
            Some(("2023-01-15".into(), "2023-03-22".into()))
        );
        assert_eq!(d.project_hours_range, Some((80.5, 120.0)));
    }

    #[test]
    fn hostile_header_names_are_quoted() {
        let e = engine("id,\"x\"\"; DROP TABLE employees; --\"\n1,a\n");
        assert_eq!(e.records(), 1);
    }
}

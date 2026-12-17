//! Checked SQL: the path `/v1/ask` uses.
//!
//! SQL from a model is never trusted. Every statement passes the SQL guard
//! here, even though the ask service checked it first, and then runs:
//!
//! - against views, never the table: `cdq_ask_full` for keys with the admin
//!   scope, `cdq_ask_masked` for every other key, where personal columns read
//!   as `[masked]` (text) or null, so neither the result nor a filter on a
//!   masked column can reveal the real value;
//! - inside a read-only transaction that is always rolled back;
//! - with a row cap, a time limit and a cap on the size of the answer;
//! - on a database that cannot read or write files or change its settings.

use std::sync::Arc;
use std::time::Duration;

use duckdb::Connection;
use serde_json::{Map, Value as Json};

use super::{Engine, QueryError, ROW, TABLE, ident, to_json};

/// Views for keys with the admin scope: every column as stored.
pub const FULL_SCHEMA: &str = "cdq_ask_full";
/// Views for every other key: personal columns masked.
pub const MASKED_SCHEMA: &str = "cdq_ask_masked";
/// What a masked text value reads as.
pub const MASK_TEXT: &str = "[masked]";
/// The largest page of rows one answer may carry, in bytes of JSON.
pub const MAX_RESULT_BYTES: usize = 1024 * 1024;
/// Short text columns list up to this many values as hints for the model...
const HINT_VALUES: i64 = 30;
/// ...when no value is longer than this.
const HINT_VALUE_CHARS: i64 = 40;

/// A column as checked SQL sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlColumn {
    pub name: String,
    pub ty: String,
    pub personal: bool,
    pub masked: bool,
}

/// A table as checked SQL sees it, for the model's prompt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SqlTable {
    pub name: String,
    pub columns: Vec<SqlColumn>,
    pub value_hints: Vec<(String, Vec<String>)>,
    pub records: u64,
}

/// The answer to checked SQL.
#[derive(Debug, Clone, PartialEq)]
pub struct SqlAnswer {
    /// The SQL as the guard rebuilt it, with its row cap.
    pub sql: String,
    pub columns: Vec<String>,
    /// The page asked for, as JSON objects.
    pub rows: Vec<Json>,
    /// Rows the SELECT returned in all.
    pub total: u64,
    /// The row cap may have cut the result short.
    pub capped: bool,
    /// Columns read through a mask.
    pub masked: Vec<String>,
    pub tables: Vec<String>,
}

/// Each column's name and DuckDB type, in file order.
pub(super) type ColumnTypes = Vec<(String, String)>;

/// Creates the two view schemas. Returns each column's type and the personal
/// columns the file has. Runs at load time, before settings are locked.
pub(super) fn create_views(
    conn: &Connection,
    columns: &[String],
    personal_setting: &[String],
) -> anyhow::Result<(ColumnTypes, Vec<String>)> {
    let mut stmt = conn.prepare(
        "SELECT column_name, data_type FROM information_schema.columns \
         WHERE table_schema = 'main' AND table_name = ? ORDER BY ordinal_position",
    )?;
    let types: Vec<(String, String)> = stmt
        .query_map([TABLE], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?
        .into_iter()
        .filter(|(name, _)| name != ROW)
        .collect();
    drop(stmt);
    anyhow::ensure!(types.len() == columns.len(), "column types do not match");

    let personal: Vec<String> = columns
        .iter()
        .filter(|c| personal_setting.iter().any(|p| p.eq_ignore_ascii_case(c)))
        .cloned()
        .collect();

    let full: Vec<String> = columns.iter().map(|c| ident(c)).collect();
    let masked: Vec<String> = types
        .iter()
        .map(|(name, ty)| {
            let q = ident(name);
            if !personal.contains(name) {
                q
            } else if ty == "VARCHAR" {
                format!("CASE WHEN {q} IS NULL THEN NULL ELSE '{MASK_TEXT}' END AS {q}")
            } else {
                // Types come from DuckDB itself; refuse anything unexpected
                // rather than write it into SQL.
                let safe = ty
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || " (),_".contains(c));
                if safe {
                    format!("CAST(NULL AS {ty}) AS {q}")
                } else {
                    format!("NULL AS {q}")
                }
            }
        })
        .collect();
    conn.execute_batch(&format!(
        "CREATE SCHEMA {FULL_SCHEMA}; CREATE SCHEMA {MASKED_SCHEMA}; \
         CREATE VIEW {FULL_SCHEMA}.{TABLE} AS SELECT {} FROM main.{TABLE} ORDER BY {ROW}; \
         CREATE VIEW {MASKED_SCHEMA}.{TABLE} AS SELECT {} FROM main.{TABLE} ORDER BY {ROW};",
        full.join(", "),
        masked.join(", "),
    ))?;
    Ok((types, personal))
}

impl Engine {
    /// The tables checked SQL may read, as this caller sees them.
    pub fn describe_sql(&self, admin: bool) -> Result<(Vec<SqlTable>, u64), QueryError> {
        let conn = self.connection()?;
        let mut columns = Vec::new();
        let mut hints = Vec::new();
        for (name, ty) in &self.types {
            let personal = self.personal.contains(name);
            columns.push(SqlColumn {
                name: name.clone(),
                ty: ty.clone(),
                personal,
                masked: personal && !admin,
            });
            if personal || ty != "VARCHAR" {
                continue;
            }
            let col = ident(name);
            let (distinct, longest): (i64, Option<i64>) = conn.query_row(
                &format!("SELECT count(DISTINCT {col}), max(length({col})) FROM main.{TABLE}"),
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )?;
            if distinct == 0 || distinct > HINT_VALUES || longest.unwrap_or(0) > HINT_VALUE_CHARS {
                continue;
            }
            let mut stmt = conn.prepare(&format!(
                "SELECT DISTINCT {col} AS v FROM main.{TABLE} WHERE {col} IS NOT NULL \
                 ORDER BY v COLLATE \"binary\""
            ))?;
            let values: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .collect::<Result<_, _>>()?;
            hints.push((name.clone(), values));
        }
        Ok((
            vec![SqlTable {
                name: TABLE.to_string(),
                columns,
                value_hints: hints,
                records: self.records,
            }],
            self.policy.max_rows(),
        ))
    }

    /// Checks one SELECT, runs it on the caller's views and returns the page
    /// `offset..offset + limit` of its rows.
    pub async fn run_sql(
        self: &Arc<Self>,
        sql: &str,
        admin: bool,
        limit: u32,
        offset: u32,
        timeout: Duration,
    ) -> Result<SqlAnswer, QueryError> {
        let display = cdq_sqlguard::check(sql, &self.policy).map_err(QueryError::Refused)?;
        let schema = if admin { FULL_SCHEMA } else { MASKED_SCHEMA };
        let runnable = cdq_sqlguard::check_and_qualify(sql, &self.policy, schema)
            .map_err(QueryError::Refused)?;

        let conn = self.connection()?;
        let interrupt = conn.interrupt_handle();
        let max_rows = self.policy.max_rows();
        let task =
            tokio::task::spawn_blocking(move || run_blocking(&conn, &runnable.sql, limit, offset));
        let (columns, rows, total) = match tokio::time::timeout(timeout, task).await {
            Ok(joined) => joined.map_err(|e| QueryError::Internal(e.to_string()))??,
            Err(_) => {
                interrupt.interrupt();
                return Err(QueryError::Timeout);
            }
        };
        let masked = if admin {
            Vec::new()
        } else {
            self.personal.clone()
        };
        Ok(SqlAnswer {
            sql: display.sql,
            columns,
            rows,
            total,
            capped: total >= max_rows,
            masked,
            tables: display.tables,
        })
    }
}

type Page = (Vec<String>, Vec<Json>, u64);

fn run_blocking(conn: &Connection, sql: &str, limit: u32, offset: u32) -> Result<Page, QueryError> {
    conn.execute_batch("BEGIN TRANSACTION READ ONLY")?;
    let result = page(conn, sql, limit, offset);
    // Always roll back: nothing checked SQL does is ever kept.
    if let Err(e) = conn.execute_batch("ROLLBACK") {
        tracing::warn!(error = %e, "rollback failed");
    }
    result
}

fn page(conn: &Connection, sql: &str, limit: u32, offset: u32) -> Result<Page, QueryError> {
    let mut stmt = conn.prepare(sql).map_err(sql_error)?;
    let mut rows = stmt.query([]).map_err(sql_error)?;
    let columns = unique_names(rows.as_ref().map(|s| s.column_names()).unwrap_or_default());
    let first = u64::from(offset);
    let last = first + u64::from(limit);
    let mut out = Vec::new();
    let mut bytes = 0usize;
    let mut total = 0u64;
    // The guard capped the SELECT at max_rows, so this loop is bounded.
    while let Some(row) = rows.next().map_err(sql_error)? {
        if total >= first && total < last {
            let mut obj = Map::new();
            for (i, name) in columns.iter().enumerate() {
                obj.insert(name.clone(), to_json(row.get_ref(i)?));
            }
            let value = Json::Object(obj);
            bytes += value.to_string().len();
            if bytes > MAX_RESULT_BYTES {
                return Err(QueryError::Invalid(
                    "the answer is too large; ask for fewer rows or columns".into(),
                ));
            }
            out.push(value);
        }
        total += 1;
    }
    Ok((columns, out, total))
}

/// Gives repeated column names a suffix (`name`, `name_2`), so no value is
/// lost when rows become JSON objects.
fn unique_names(names: Vec<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::with_capacity(names.len());
    for name in names {
        let mut candidate = name.clone();
        let mut n = 2;
        while out.contains(&candidate) {
            candidate = format!("{name}_{n}");
            n += 1;
        }
        out.push(candidate);
    }
    out
}

/// Keeps only DuckDB's error class, such as `Binder Error`. The message
/// itself is logged, never returned, because it can quote values.
fn sql_error(e: duckdb::Error) -> QueryError {
    let text = e.to_string();
    tracing::info!(error = %text, "checked SQL could not run");
    let class = text
        .split(':')
        .next()
        .map(str::trim)
        .filter(|c| {
            c.len() <= 40
                && c.ends_with("Error")
                && c.chars().all(|ch| ch.is_ascii_alphabetic() || ch == ' ')
        })
        .unwrap_or("Error");
    QueryError::Sql(class.to_string())
}

#[cfg(test)]
mod tests {
    use super::super::*;
    use std::io::Write;
    use std::sync::Arc;

    fn engine() -> Arc<Engine> {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        file.write_all(
            b"id,name,department,project_hours,join_date,status,role\n\
              1,Alice,Engineering,120,2023-01-15,active,Senior Developer\n\
              2,Bob,Marketing,80.5,2023-03-22,active,Marketing Manager\n\
              3,Cara,Engineering,,bad-date,inactive,Lead Developer\n",
        )
        .unwrap();
        let settings = Settings {
            grpc_addr: String::new(),
            data_file: file.path().to_path_buf(),
            memory_limit_mb: 128,
            threads: 1,
            timeout_ms: 5_000,
            personal_columns: vec!["name".into()],
            sql_max_rows: 2,
            data_tenant: "default".into(),
            tenant_max_concurrent: 8,
            queue_wait_ms: 2_000,
            cache_max_bytes: 16 * 1024 * 1024,
            cache_ttl_secs: 300,
        };
        Arc::new(Engine::load(&settings).unwrap())
    }

    const T: Duration = Duration::from_secs(5);

    #[tokio::test]
    async fn runs_checked_sql_with_cap_and_pages() {
        let e = engine();
        let a = e
            .run_sql(
                "SELECT id, department FROM employees ORDER BY id",
                true,
                1,
                1,
                T,
            )
            .await
            .unwrap();
        assert_eq!(
            a.sql,
            "SELECT id, department FROM employees ORDER BY id LIMIT 2"
        );
        assert_eq!(a.total, 2);
        assert!(a.capped);
        assert_eq!(a.columns, vec!["id", "department"]);
        assert_eq!(
            a.rows,
            vec![serde_json::json!({"id": 2, "department": "Marketing"})]
        );
        assert_eq!(a.tables, vec!["employees"]);
        assert!(a.masked.is_empty());
    }

    #[tokio::test]
    async fn personal_columns_are_masked_without_admin() {
        let e = engine();
        let a = e
            .run_sql("SELECT name FROM employees WHERE id = 1", false, 10, 0, T)
            .await
            .unwrap();
        assert_eq!(a.rows, vec![serde_json::json!({"name": "[masked]"})]);
        assert_eq!(a.masked, vec!["name"]);
        // A filter on the masked column cannot find the real value.
        let a = e
            .run_sql(
                "SELECT id FROM employees WHERE name = 'Alice'",
                false,
                10,
                0,
                T,
            )
            .await
            .unwrap();
        assert_eq!(a.total, 0);
        let a = e
            .run_sql(
                "SELECT count(*) AS n FROM employees WHERE starts_with(name, 'A')",
                false,
                10,
                0,
                T,
            )
            .await
            .unwrap();
        assert_eq!(a.rows, vec![serde_json::json!({"n": 0})]);
        // An admin key reads the real value.
        let a = e
            .run_sql("SELECT name FROM employees WHERE id = 1", true, 10, 0, T)
            .await
            .unwrap();
        assert_eq!(a.rows, vec![serde_json::json!({"name": "Alice"})]);
    }

    #[tokio::test]
    async fn aggregates_and_dates_become_plain_json() {
        let e = engine();
        let a = e
            .run_sql(
                "SELECT sum(id) AS s, avg(project_hours) AS h, min(join_date) AS d FROM employees",
                false,
                10,
                0,
                T,
            )
            .await
            .unwrap();
        assert_eq!(
            a.rows,
            vec![serde_json::json!({"s": 6, "h": 100.25, "d": "2023-01-15"})]
        );
    }

    #[tokio::test]
    async fn refuses_and_hides_engine_errors() {
        let e = engine();
        let err = e
            .run_sql("DELETE FROM employees", true, 10, 0, T)
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Refused(_)));
        let err = e
            .run_sql("SELECT __cdq_row FROM employees", true, 10, 0, T)
            .await
            .unwrap_err();
        assert!(matches!(err, QueryError::Refused(_)));
        let err = e
            .run_sql(
                "SELECT CAST(role AS INTEGER) AS x FROM employees",
                true,
                10,
                0,
                T,
            )
            .await
            .unwrap_err();
        match err {
            QueryError::Sql(class) => assert_eq!(class, "Conversion Error"),
            other => panic!("unexpected {other:?}"),
        }
        assert_eq!(e.records(), 3);
    }

    #[tokio::test]
    async fn repeated_names_are_kept() {
        let e = engine();
        let a = e
            .run_sql("SELECT id, id FROM employees WHERE id = 1", true, 10, 0, T)
            .await
            .unwrap();
        assert_eq!(a.columns, vec!["id", "id_2"]);
    }

    #[test]
    fn describes_columns_and_hints() {
        let e = engine();
        let (tables, max_rows) = e.describe_sql(false).unwrap();
        assert_eq!(max_rows, 2);
        let t = &tables[0];
        assert_eq!(t.name, "employees");
        assert_eq!(t.records, 3);
        let name = t.columns.iter().find(|c| c.name == "name").unwrap();
        assert!(name.personal && name.masked);
        let id = t.columns.iter().find(|c| c.name == "id").unwrap();
        assert_eq!(id.ty, "BIGINT");
        assert!(t.value_hints.iter().any(|(c, v)| c == "department"
            && v == &vec!["Engineering".to_string(), "Marketing".to_string()]));
        assert!(!t.value_hints.iter().any(|(c, _)| c == "name"));
        let (tables, _) = e.describe_sql(true).unwrap();
        assert!(!tables[0].columns.iter().any(|c| c.masked));
    }
}

//! The Postgres connector: one table or view of a Postgres database.
//!
//! Source settings (no secrets; the connection URL lives in the ingest
//! service's environment, in the variable `url_env` names):
//!
//! ```json
//! {
//!   "url_env": "CDQ_SECRET_SHOP_DB",
//!   "schema": "public",
//!   "table": "orders",
//!   "columns": ["id", "customer", "amount", "updated_at"]
//! }
//! ```
//!
//! `schema` defaults to `public`; `columns` defaults to every column of the
//! table in order. When the pipeline names a `cursor_column`, a run reads only
//! rows whose cursor is greater than the one the last run stopped at, ordered
//! by the cursor; pick a column that only grows, such as an id or an
//! `updated_at` stamp.
//!
//! Every value comes back as text (Postgres's own text form, in UTC and ISO
//! dates), exactly like a CSV file, so the pipeline's contract types it. The
//! read runs in a read-only transaction with a statement timeout and refuses
//! more than `max_rows` rows (`POSTGRES_SOURCE_MAX_ROWS`, default one million)
//! rather than running the ingest service out of memory.
//!
//! This uses `sqlx`, the driver the services already use for their own
//! databases, rather than ConnectorX: it keeps one Postgres driver and one TLS
//! stack in the build and returns text exactly as Postgres prints it.

use std::time::Duration;

use async_trait::async_trait;
use serde::Deserialize;
use sqlx::postgres::{PgConnectOptions, PgRow};
use sqlx::{ConnectOptions, Connection, PgConnection, Row};

use crate::{Connector, ConnectorError, CursorRange, ReadOutput, frames, secret_from_env};

/// The ingest service's settings for Postgres sources.
#[derive(Debug, Clone)]
pub struct PostgresEnv {
    /// `POSTGRES_SOURCE_MAX_ROWS`, default 1,000,000.
    pub max_rows: u64,
    /// `POSTGRES_SOURCE_TIMEOUT_SECS`, default 300: connect plus query.
    pub timeout: Duration,
}

impl Default for PostgresEnv {
    fn default() -> Self {
        Self {
            max_rows: 1_000_000,
            timeout: Duration::from_secs(300),
        }
    }
}

impl PostgresEnv {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            max_rows: cdq_common::config::env_parse("POSTGRES_SOURCE_MAX_ROWS", 1_000_000)?,
            timeout: Duration::from_secs(cdq_common::config::env_parse(
                "POSTGRES_SOURCE_TIMEOUT_SECS",
                300,
            )?),
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawSettings {
    url_env: String,
    #[serde(default)]
    schema: Option<String>,
    table: String,
    #[serde(default)]
    columns: Option<Vec<String>>,
}

/// Reads one table.
#[derive(Clone)]
pub struct PostgresConnector {
    url: String,
    schema: String,
    table: String,
    columns: Option<Vec<String>>,
    cursor_column: Option<String>,
    env: PostgresEnv,
}

impl std::fmt::Debug for PostgresConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Never print the connection URL: it holds the password.
        f.debug_struct("PostgresConnector")
            .field("schema", &self.schema)
            .field("table", &self.table)
            .field("columns", &self.columns)
            .field("cursor_column", &self.cursor_column)
            .finish_non_exhaustive()
    }
}

impl PostgresConnector {
    /// Checks the settings and reads the URL from the environment. Nothing is
    /// read from the database yet.
    pub fn from_settings(
        settings_json: &str,
        cursor_column: Option<&str>,
        env: &PostgresEnv,
    ) -> Result<Self, ConnectorError> {
        let raw: RawSettings = serde_json::from_str(crate::settings_or_empty(settings_json))
            .map_err(|e| ConnectorError::Config(e.to_string()))?;
        let url = secret_from_env(&raw.url_env, "url_env")?;
        Self::new(
            url,
            raw.schema.unwrap_or_else(|| "public".into()),
            raw.table,
            raw.columns,
            cursor_column.map(str::to_owned),
            env.clone(),
        )
    }

    /// Builds a connector from parts (tests use this with their own URL).
    pub fn new(
        url: String,
        schema: String,
        table: String,
        columns: Option<Vec<String>>,
        cursor_column: Option<String>,
        env: PostgresEnv,
    ) -> Result<Self, ConnectorError> {
        if !(url.starts_with("postgres://") || url.starts_with("postgresql://")) {
            return Err(ConnectorError::Config(
                "the connection URL must start with postgres:// or postgresql://".into(),
            ));
        }
        check_name(&schema, "schema")?;
        check_name(&table, "table")?;
        if let Some(cols) = &columns {
            if cols.is_empty() {
                return Err(ConnectorError::Config(
                    "columns, when given, must name at least one column".into(),
                ));
            }
            for c in cols {
                check_name(c, "column")?;
            }
        }
        if let Some(c) = &cursor_column {
            check_name(c, "cursor_column")?;
        }
        Ok(Self {
            url,
            schema,
            table,
            columns,
            cursor_column,
            env,
        })
    }

    async fn connect(&self) -> Result<PgConnection, ConnectorError> {
        let options: PgConnectOptions = self
            .url
            .parse()
            .map_err(|_| ConnectorError::Config("the connection URL is not valid".into()))?;
        let options = options
            .application_name("cdq-ingest")
            .disable_statement_logging();
        match tokio::time::timeout(self.env.timeout, PgConnection::connect_with(&options)).await {
            Ok(Ok(conn)) => Ok(conn),
            Ok(Err(e)) => Err(sql_error(e)),
            Err(_) => Err(ConnectorError::Unavailable(
                "timed out connecting to the database".into(),
            )),
        }
    }

    fn qualified(&self) -> String {
        format!("{}.{}", quote(&self.schema), quote(&self.table))
    }

    /// Columns to read and the cursor column's type, checked against the
    /// catalog so a missing table is NotFound and a wrong column is Invalid.
    async fn describe(
        &self,
        conn: &mut PgConnection,
    ) -> Result<(Vec<String>, Option<String>), ConnectorError> {
        let rows = sqlx::query(
            "SELECT a.attname::text AS name, format_type(a.atttypid, a.atttypmod) AS type \
             FROM pg_catalog.pg_attribute a \
             JOIN pg_catalog.pg_class c ON c.oid = a.attrelid \
             JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace \
             WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped \
             ORDER BY a.attnum",
        )
        .bind(&self.schema)
        .bind(&self.table)
        .fetch_all(&mut *conn)
        .await
        .map_err(sql_error)?;
        if rows.is_empty() {
            return Err(ConnectorError::NotFound);
        }
        let table_columns: Vec<(String, String)> = rows
            .iter()
            .map(|r| Ok((r.try_get("name")?, r.try_get("type")?)))
            .collect::<Result<_, sqlx::Error>>()
            .map_err(sql_error)?;
        let columns = match &self.columns {
            Some(wanted) => {
                for c in wanted {
                    if !table_columns.iter().any(|(name, _)| name == c) {
                        return Err(ConnectorError::Invalid(format!(
                            "the table has no column {c:?}"
                        )));
                    }
                }
                wanted.clone()
            }
            None => table_columns.iter().map(|(n, _)| n.clone()).collect(),
        };
        let cursor_type = match &self.cursor_column {
            Some(c) => Some(
                table_columns
                    .iter()
                    .find(|(name, _)| name == c)
                    .map(|(_, t)| t.clone())
                    .ok_or_else(|| {
                        ConnectorError::Invalid(format!("the table has no cursor column {c:?}"))
                    })?,
            ),
            None => None,
        };
        Ok((columns, cursor_type))
    }

    async fn read_rows(
        &self,
        after: Option<&str>,
        range: Option<&CursorRange>,
    ) -> Result<ReadOutput, ConnectorError> {
        let mut conn = self.connect().await?;
        let work = async {
            let mut tx = conn.begin().await.map_err(sql_error)?;
            let timeout_ms = self.env.timeout.as_millis().min(i32::MAX as u128);
            // Only a number is formatted in; names are always quoted.
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "SET TRANSACTION READ ONLY; \
                 SET LOCAL statement_timeout = {timeout_ms}; SET LOCAL TimeZone = 'UTC'; \
                 SET LOCAL DateStyle = 'ISO, YMD'; SET LOCAL IntervalStyle = 'iso_8601'; \
                 SET LOCAL extra_float_digits = 3"
            )))
            .execute(&mut *tx)
            .await
            .map_err(sql_error)?;
            let (columns, cursor_type) = self.describe(&mut tx).await?;

            let mut select: Vec<String> = columns
                .iter()
                .map(|c| format!("{}::text AS {}", quote(c), quote(c)))
                .collect();
            let mut filters = Vec::new();
            let mut binds: Vec<&str> = Vec::new();
            let mut order = String::new();
            if let (Some(cursor), Some(ty)) = (&self.cursor_column, &cursor_type) {
                select.push(format!("{}::text AS \"__cdq_cursor\"", quote(cursor)));
                filters.push(format!("{} IS NOT NULL", quote(cursor)));
                if let Some(after) = after {
                    binds.push(after);
                    filters.push(format!("{} > ${}::{ty}", quote(cursor), binds.len()));
                }
                if let Some(range) = range {
                    if let Some(from) = range.from.as_deref() {
                        binds.push(from);
                        filters.push(format!("{} >= ${}::{ty}", quote(cursor), binds.len()));
                    }
                    if let Some(to) = range.to.as_deref() {
                        binds.push(to);
                        filters.push(format!("{} <= ${}::{ty}", quote(cursor), binds.len()));
                    }
                }
                order = format!(" ORDER BY {}", quote(cursor));
            }
            let mut sql = format!("SELECT {} FROM {}", select.join(", "), self.qualified());
            if !filters.is_empty() {
                sql.push_str(" WHERE ");
                sql.push_str(&filters.join(" AND "));
            }
            sql.push_str(&order);
            sql.push_str(&format!(" LIMIT {}", self.env.max_rows.saturating_add(1)));

            // Every name in `sql` is double-quoted by `quote`, the cursor type comes
            // from Postgres's own catalog, and values are bound, never formatted in.
            let mut query = sqlx::query(sqlx::AssertSqlSafe(sql));
            for b in &binds {
                query = query.bind(*b);
            }
            let fetched: Vec<PgRow> = query.fetch_all(&mut *tx).await.map_err(sql_error)?;
            tx.rollback().await.map_err(sql_error)?;
            if fetched.len() as u64 > self.env.max_rows {
                return Err(ConnectorError::Invalid(format!(
                    "the source has more than {} rows to read; raise POSTGRES_SOURCE_MAX_ROWS \
                     or use a cursor column",
                    self.env.max_rows
                )));
            }
            let mut rows = Vec::with_capacity(fetched.len());
            let mut last_cursor: Option<String> = None;
            for row in &fetched {
                let mut values = Vec::with_capacity(columns.len());
                for i in 0..columns.len() {
                    values.push(row.try_get::<Option<String>, _>(i).map_err(sql_error)?);
                }
                if cursor_type.is_some() {
                    last_cursor = row
                        .try_get::<Option<String>, _>(columns.len())
                        .map_err(sql_error)?;
                }
                rows.push(values);
            }
            let (fingerprint, bytes_read) = frames::fingerprint_rows(&columns, &rows);
            let frame = frames::text_frame(&columns, &rows)
                .map_err(|e| ConnectorError::Invalid(e.to_string()))?;
            let cursor = if self.cursor_column.is_some() {
                last_cursor.or_else(|| after.map(str::to_owned))
            } else {
                None
            };
            Ok(ReadOutput {
                frame,
                cursor,
                fingerprint,
                bytes_read,
            })
        };
        let out = work.await;
        let _ = conn.close().await;
        out
    }
}

#[async_trait]
impl Connector for PostgresConnector {
    fn kind(&self) -> &'static str {
        "postgres"
    }

    fn has_cursor(&self) -> bool {
        self.cursor_column.is_some()
    }

    async fn schema(&self) -> Result<Vec<String>, ConnectorError> {
        let mut conn = self.connect().await?;
        let out = self.describe(&mut conn).await.map(|(columns, _)| columns);
        let _ = conn.close().await;
        out
    }

    async fn read(&self, cursor: Option<&str>) -> Result<ReadOutput, ConnectorError> {
        let cursor = if self.cursor_column.is_some() {
            cursor
        } else {
            None
        };
        self.read_rows(cursor, None).await
    }

    async fn read_range(&self, range: &CursorRange) -> Result<ReadOutput, ConnectorError> {
        if self.cursor_column.is_none() {
            if range.from.is_none() && range.to.is_none() {
                return self.read_rows(None, None).await;
            }
            return Err(ConnectorError::Config(
                "this Postgres source has no cursor_column, so a backfill cannot pick a range"
                    .into(),
            ));
        }
        self.read_rows(None, Some(range)).await
    }
}

/// A schema, table or column name: any text Postgres accepts, which is
/// always double-quoted in SQL, so it can never become part of the query.
fn check_name(name: &str, what: &str) -> Result<(), ConnectorError> {
    if name.is_empty() || name.len() > 63 || name.contains('\0') {
        return Err(ConnectorError::Config(format!(
            "{what} must be 1 to 63 bytes with no NUL"
        )));
    }
    Ok(())
}

fn quote(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Sorts a database error into the kinds the pipeline acts on.
fn sql_error(e: sqlx::Error) -> ConnectorError {
    match &e {
        sqlx::Error::Database(db) => {
            let code = db.code().map(|c| c.to_string()).unwrap_or_default();
            match code.as_str() {
                // undefined_table
                "42P01" | "3F000" => ConnectorError::NotFound,
                // invalid_password, invalid_authorization_specification
                "28P01" | "28000" => {
                    ConnectorError::Config("the database refused the user or password".into())
                }
                // insufficient_privilege
                "42501" => {
                    ConnectorError::Config("the database user may not read this table".into())
                }
                // invalid_catalog_name: the database does not exist
                "3D000" => ConnectorError::Config("the database does not exist".into()),
                // query_canceled (statement timeout), too_many_connections,
                // cannot_connect_now, admin_shutdown, serialization failures
                "57014" | "53300" | "57P03" | "57P01" | "40001" | "40P01" => {
                    ConnectorError::Unavailable(db.message().to_owned())
                }
                // Class 22 (data exception): a cursor value that does not fit
                // the column's type, for example.
                c if c.starts_with("22") || c.starts_with("42") => {
                    ConnectorError::Invalid(db.message().to_owned())
                }
                _ => ConnectorError::Unavailable(db.message().to_owned()),
            }
        }
        sqlx::Error::Io(_)
        | sqlx::Error::PoolTimedOut
        | sqlx::Error::PoolClosed
        | sqlx::Error::Tls(_)
        | sqlx::Error::Protocol(_) => ConnectorError::Unavailable(e.to_string()),
        sqlx::Error::Configuration(_) => {
            ConnectorError::Config("the connection URL is not valid".into())
        }
        _ => ConnectorError::Invalid(e.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testkit;

    #[test]
    fn names_are_quoted_and_checked() {
        assert_eq!(quote("orders"), "\"orders\"");
        assert_eq!(quote("a\"b"), "\"a\"\"b\"");
        assert!(check_name("", "table").is_err());
        assert!(check_name("x\0", "table").is_err());
        assert!(check_name(&"a".repeat(64), "table").is_err());
    }

    #[test]
    fn urls_come_only_from_secret_variables() {
        let env = PostgresEnv::default();
        let err = PostgresConnector::from_settings(
            r#"{"url_env":"DATABASE_URL","table":"t"}"#,
            None,
            &env,
        )
        .unwrap_err();
        assert!(err.to_string().contains("CDQ_SECRET_"), "{err}");
        let err = PostgresConnector::from_settings(
            r#"{"url_env":"CDQ_SECRET_NOT_SET_ANYWHERE","table":"t"}"#,
            None,
            &env,
        )
        .unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)), "{err}");
        let err = PostgresConnector::from_settings(
            r#"{"url":"postgres://u:p@h/db","table":"t"}"#,
            None,
            &env,
        )
        .unwrap_err();
        assert!(matches!(err, ConnectorError::Config(_)), "{err}");
    }

    #[test]
    fn debug_output_hides_the_url() {
        let c = PostgresConnector::new(
            "postgres://user:hunter2@db/x".into(),
            "public".into(),
            "t".into(),
            None,
            None,
            PostgresEnv::default(),
        )
        .unwrap();
        assert!(!format!("{c:?}").contains("hunter2"));
    }

    /// Needs `TEST_DATABASE_URL`; skipped without it, like the other
    /// database tests.
    fn test_url() -> Option<String> {
        std::env::var("TEST_DATABASE_URL").ok()
    }

    async fn setup(url: &str, schema: &str) {
        let mut conn = PgConnection::connect(url).await.unwrap();
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA IF EXISTS {schema} CASCADE; CREATE SCHEMA {schema}; \
             CREATE TABLE {schema}.orders (id bigint PRIMARY KEY, customer text, \
               amount numeric(10,2), placed timestamptz NOT NULL, note text); \
             INSERT INTO {schema}.orders VALUES \
               (1, 'ana', 10.50, '2026-01-01 10:00:00+00', NULL), \
               (2, 'bo', 7.25, '2026-01-02 10:00:00+00', 'gift'), \
               (3, 'cy', 99.00, '2026-01-03 10:00:00+00', 'it''s'); \
             CREATE TABLE {schema}.broken (id bigint);"
        )))
        .execute(&mut conn)
        .await
        .unwrap();
    }

    fn connector(url: &str, schema: &str, table: &str, cursor: Option<&str>) -> PostgresConnector {
        PostgresConnector::new(
            url.into(),
            schema.into(),
            table.into(),
            None,
            cursor.map(str::to_owned),
            PostgresEnv::default(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn passes_the_shared_suite() {
        let Some(url) = test_url() else {
            eprintln!("TEST_DATABASE_URL not set; skipping");
            return;
        };
        let schema = "cdq_conn_pg_suite";
        setup(&url, schema).await;
        let good = connector(&url, schema, "orders", None);
        let missing = connector(&url, schema, "no_such_table", None);
        // A cursor column the table does not have.
        let broken = connector(&url, schema, "broken", Some("updated_at"));
        testkit::run_suite(&good, &missing, &broken, 3).await;

        let out = good.read(None).await.unwrap();
        let notes = out.frame.column("note").unwrap().str().unwrap().clone();
        assert_eq!(notes.get(0), None, "NULL stays null, not the text 'null'");
        assert_eq!(notes.get(2), Some("it's"));
        let amount = out.frame.column("amount").unwrap().str().unwrap().clone();
        assert_eq!(amount.get(0), Some("10.50"), "values come back as text");
        assert_eq!(out.cursor, None, "no cursor column, no cursor");
    }

    #[tokio::test]
    async fn passes_the_cursor_suite() {
        let Some(url) = test_url() else {
            eprintln!("TEST_DATABASE_URL not set; skipping");
            return;
        };
        let schema = "cdq_conn_pg_cursor";
        setup(&url, schema).await;
        let c = connector(&url, schema, "orders", Some("placed"));
        let added = async {
            let mut conn = PgConnection::connect(&url).await.unwrap();
            sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
                "INSERT INTO {schema}.orders VALUES \
                 (4, 'di', 1.00, '2026-01-04 10:00:00+00', NULL), \
                 (5, 'ed', 2.00, '2026-01-05 10:00:00+00', NULL)"
            )))
            .execute(&mut conn)
            .await
            .unwrap();
        };
        testkit::run_cursor_suite(
            &c,
            3,
            added,
            2,
            CursorRange {
                from: Some("2026-01-02 00:00:00+00".into()),
                to: Some("2026-01-03 23:00:00+00".into()),
            },
            2,
        )
        .await;

        // A cursor that is not a timestamp is the source's fault, not the
        // network's: it fails at once.
        let err = c.read(Some("not a time")).await.unwrap_err();
        assert!(matches!(err, ConnectorError::Invalid(_)), "{err}");
    }

    #[tokio::test]
    async fn unreachable_databases_are_retried() {
        let c = PostgresConnector::new(
            "postgres://u:p@127.0.0.1:1/db".into(),
            "public".into(),
            "t".into(),
            None,
            None,
            PostgresEnv {
                timeout: Duration::from_secs(5),
                ..PostgresEnv::default()
            },
        )
        .unwrap();
        let err = c.read(None).await.unwrap_err();
        assert!(err.is_retryable(), "{err}");
    }
}

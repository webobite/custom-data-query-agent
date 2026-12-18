//! Writing batches into DuckLake tables.
//!
//! DuckLake keeps table data as Parquet files under the lake's data path (a
//! local folder, `s3://...` or `gs://...`) and the table catalog (schemas,
//! snapshots, which files belong to which version) in a database: a local
//! DuckDB file for development, or Postgres in production.
//!
//! Each batch is one transaction and so one DuckLake snapshot. The snapshot
//! records the run id in its commit message, which is how a repeated batch is
//! recognised and skipped: the lake changes exactly once per run.
//!
//! Each tenant has its own lake schema, named after the tenant id.

use std::path::{Path, PathBuf};

use duckdb::{Connection, OptionalExt, params};
use serde::Serialize;

/// Where the DuckLake catalog lives.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CatalogLocation {
    /// A DuckDB file, for one machine.
    File(PathBuf),
    /// A Postgres database (a libpq connection string or URL), in the schema
    /// `metadata_schema`.
    Postgres {
        url: String,
        metadata_schema: String,
    },
}

/// Lake settings.
#[derive(Debug, Clone)]
pub struct LakeConfig {
    pub catalog: CatalogLocation,
    /// Folder or bucket URL for data files, ending in `/`.
    pub data_path: String,
    /// `LAKE_EXTENSION_DIR`: where DuckDB looks for its extensions. When the
    /// extensions are missing there, they are downloaded once.
    pub extension_dir: Option<String>,
}

/// One batch to write.
#[derive(Debug, Clone)]
pub struct CommitRequest {
    pub tenant: String,
    pub table: String,
    pub write_mode: cdq_common::pipeline::WriteMode,
    pub primary_key: Vec<String>,
    /// Local Parquet file with the rows to write, typed.
    pub parquet_path: PathBuf,
    pub run_id: String,
}

/// What a commit did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitResult {
    pub snapshot_id: i64,
    pub rows_loaded: i64,
    /// True when the run had already been committed and nothing was written.
    pub already_committed: bool,
}

/// A summary of one table, for tests and operators.
#[derive(Debug, Clone, Serialize)]
pub struct TableReport {
    pub table: String,
    pub rows: i64,
    /// Snapshots in the whole lake catalog.
    pub lake_snapshots: i64,
    /// Commits made by the runs whose rows are in this table.
    pub commits: i64,
    /// Rows per run id that wrote them.
    pub rows_by_run: Vec<(String, i64)>,
    /// Number of key values that appear more than once (when a key is given).
    pub duplicate_keys: Option<i64>,
}

/// Quotes an identifier for SQL.
pub fn ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

/// Quotes a string literal for SQL.
pub fn literal(value: &str) -> String {
    format!("'{}'", value.replace('\'', "''"))
}

fn commit_info(run_id: &str) -> String {
    serde_json::json!({ "run_id": run_id }).to_string()
}

fn load_extension(conn: &Connection, name: &str) -> duckdb::Result<()> {
    if conn.execute_batch(&format!("LOAD {name}")).is_ok() {
        return Ok(());
    }
    tracing::info!(extension = name, "downloading DuckDB extension");
    conn.execute_batch(&format!("INSTALL {name}; LOAD {name}"))
}

/// Downloads the extensions the lake needs into the extension directory, so
/// a container image can ship them and start without network access.
pub fn install_extensions(extension_dir: Option<&str>) -> anyhow::Result<()> {
    let conn = Connection::open_in_memory()?;
    if let Some(dir) = extension_dir {
        std::fs::create_dir_all(dir)?;
        conn.execute_batch(&format!("SET extension_directory = {}", literal(dir)))?;
    }
    for name in ["ducklake", "postgres", "httpfs"] {
        conn.execute_batch(&format!("INSTALL {name}; LOAD {name}"))?;
    }
    Ok(())
}

/// Opens DuckDB with the lake attached as `lake`.
pub fn open(config: &LakeConfig) -> anyhow::Result<Connection> {
    let conn = Connection::open_in_memory()?;
    if let Some(dir) = &config.extension_dir {
        conn.execute_batch(&format!("SET extension_directory = {}", literal(dir)))?;
    }
    load_extension(&conn, "ducklake")?;
    let catalog = match &config.catalog {
        CatalogLocation::File(path) => {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            format!("ducklake:{}", path.to_string_lossy())
        }
        CatalogLocation::Postgres { url, .. } => {
            load_extension(&conn, "postgres")?;
            format!("ducklake:postgres:{url}")
        }
    };
    if config.data_path.starts_with("s3://") || config.data_path.starts_with("gs://") {
        load_extension(&conn, "httpfs")?;
        create_secrets(&conn, &config.data_path)?;
    } else {
        std::fs::create_dir_all(Path::new(&config.data_path))?;
    }
    let mut options = vec![
        format!("DATA_PATH {}", literal(&config.data_path)),
        // Every row goes to Parquet in object storage, never into the
        // catalog database.
        "DATA_INLINING_ROW_LIMIT 0".to_string(),
    ];
    if let CatalogLocation::Postgres {
        metadata_schema, ..
    } = &config.catalog
    {
        options.push(format!("METADATA_SCHEMA {}", literal(metadata_schema)));
    }
    conn.execute_batch(&format!(
        "ATTACH {} AS lake ({})",
        literal(&catalog),
        options.join(", ")
    ))?;
    Ok(conn)
}

/// Gives DuckDB credentials for an S3 or GCS data path, from the same
/// environment variables the rest of the pipeline uses.
fn create_secrets(conn: &Connection, data_path: &str) -> anyhow::Result<()> {
    use cdq_common::config::env_opt;
    if data_path.starts_with("s3://") {
        match (
            env_opt("AWS_ACCESS_KEY_ID"),
            env_opt("AWS_SECRET_ACCESS_KEY"),
        ) {
            (Some(key), Some(secret)) => {
                let mut parts = vec![
                    "TYPE s3".to_string(),
                    format!("KEY_ID {}", literal(&key)),
                    format!("SECRET {}", literal(&secret)),
                ];
                if let Some(token) = env_opt("AWS_SESSION_TOKEN") {
                    parts.push(format!("SESSION_TOKEN {}", literal(&token)));
                }
                if let Some(region) =
                    env_opt("AWS_REGION").or_else(|| env_opt("AWS_DEFAULT_REGION"))
                {
                    parts.push(format!("REGION {}", literal(&region)));
                }
                if let Some(endpoint) = env_opt("AWS_ENDPOINT") {
                    let (ssl, host) = match endpoint.split_once("://") {
                        Some(("http", rest)) => (false, rest.to_string()),
                        Some((_, rest)) => (true, rest.to_string()),
                        None => (true, endpoint.clone()),
                    };
                    parts.push(format!("ENDPOINT {}", literal(host.trim_end_matches('/'))));
                    parts.push(format!("USE_SSL {ssl}"));
                    parts.push("URL_STYLE 'path'".to_string());
                }
                conn.execute_batch(&format!(
                    "CREATE OR REPLACE SECRET cdq_s3 ({})",
                    parts.join(", ")
                ))?;
            }
            _ => {
                load_extension(conn, "aws")?;
                conn.execute_batch(
                    "CREATE OR REPLACE SECRET cdq_s3 (TYPE s3, PROVIDER credential_chain)",
                )?;
            }
        }
    } else {
        let key = env_opt("LAKE_GCS_HMAC_KEY_ID").ok_or_else(|| {
            anyhow::anyhow!("a gs:// lake needs LAKE_GCS_HMAC_KEY_ID and LAKE_GCS_HMAC_SECRET")
        })?;
        let secret = env_opt("LAKE_GCS_HMAC_SECRET")
            .ok_or_else(|| anyhow::anyhow!("LAKE_GCS_HMAC_SECRET is required with a gs:// lake"))?;
        conn.execute_batch(&format!(
            "CREATE OR REPLACE SECRET cdq_gcs (TYPE gcs, KEY_ID {}, SECRET {})",
            literal(&key),
            literal(&secret)
        ))?;
    }
    Ok(())
}

/// The snapshot a run committed, if it did.
pub fn snapshot_for_run(conn: &Connection, run_id: &str) -> duckdb::Result<Option<i64>> {
    conn.query_row(
        "SELECT max(snapshot_id) FROM lake.snapshots() WHERE commit_extra_info = ?",
        params![commit_info(run_id)],
        |r| r.get::<_, Option<i64>>(0),
    )
    .optional()
    .map(Option::flatten)
}

/// A batch the lake refuses for good, whatever the number of tries.
#[derive(Debug, thiserror::Error)]
pub enum Refused {
    /// Phase 4 guard: a batch column whose type differs from the table's.
    /// Without it DuckDB would cast on insert, rounding 7.5 into a bigint
    /// column to 8 without a word.
    #[error(
        "column {column:?} arrives as {batch_type} but the table holds it as {table_type}; \
         change the pipeline's column type back, or move the data to a new table"
    )]
    TypeChange {
        column: String,
        table_type: String,
        batch_type: String,
    },
}

/// A table's columns and types: now, or at `version` when given. Empty when
/// the table does not exist (at that version).
pub fn table_columns(
    conn: &Connection,
    tenant: &str,
    table: &str,
    version: Option<i64>,
) -> anyhow::Result<Vec<(String, String)>> {
    let exists: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'lake' \
         AND schema_name = ? AND table_name = ?",
        params![tenant, table],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Ok(Vec::new());
    }
    let at = version.map_or(String::new(), |v| format!(" AT (VERSION => {v})"));
    let sql = format!(
        "DESCRIBE SELECT * FROM lake.{}.{}{at}",
        ident(tenant),
        ident(table)
    );
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        // The table is newer than the version asked for.
        Err(_) if version.is_some() => return Ok(Vec::new()),
        Err(e) => return Err(e.into()),
    };
    let columns = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(columns)
}

/// Refuses a batch whose columns change type against the table's.
pub fn check_types(table: &[(String, String)], batch: &[(String, String)]) -> Result<(), Refused> {
    for (name, batch_type) in batch {
        if let Some((_, table_type)) = table.iter().find(|(n, _)| n == name)
            && !table_type.eq_ignore_ascii_case(batch_type)
        {
            return Err(Refused::TypeChange {
                column: name.clone(),
                table_type: table_type.clone(),
                batch_type: batch_type.clone(),
            });
        }
    }
    Ok(())
}

/// Creates `table` if needed, adds new columns and writes `source` into it
/// by the request's write mode. Returns the rows written.
fn write_batch(
    conn: &Connection,
    table: &str,
    source: &str,
    columns: &[(String, String)],
    req: &CommitRequest,
) -> anyhow::Result<i64> {
    let defs: Vec<String> = columns
        .iter()
        .map(|(n, t)| format!("{} {t}", ident(n)))
        .collect();
    conn.execute_batch(&format!(
        "CREATE TABLE IF NOT EXISTS {table} ({})",
        defs.join(", ")
    ))?;
    // New columns in the file are added; nothing is ever dropped.
    for (name, ty) in columns {
        conn.execute_batch(&format!(
            "ALTER TABLE {table} ADD COLUMN IF NOT EXISTS {} {ty}",
            ident(name)
        ))?;
    }
    let rows = match req.write_mode {
        cdq_common::pipeline::WriteMode::Append => conn.execute(
            &format!("INSERT INTO {table} BY NAME SELECT * FROM {source}"),
            [],
        )?,
        cdq_common::pipeline::WriteMode::Replace => {
            conn.execute(&format!("DELETE FROM {table}"), [])?;
            conn.execute(
                &format!("INSERT INTO {table} BY NAME SELECT * FROM {source}"),
                [],
            )?
        }
        cdq_common::pipeline::WriteMode::Merge => {
            anyhow::ensure!(!req.primary_key.is_empty(), "merge needs a primary key");
            let on: Vec<String> = req
                .primary_key
                .iter()
                .map(|k| format!("t.{0} = s.{0}", ident(k)))
                .collect();
            let set: Vec<String> = columns
                .iter()
                .filter(|(n, _)| !req.primary_key.contains(n))
                .map(|(n, _)| format!("{0} = s.{0}", ident(n)))
                .collect();
            conn.execute(
                &format!(
                    "MERGE INTO {table} AS t USING {source} AS s ON ({}) \
                     WHEN MATCHED THEN UPDATE SET {} \
                     WHEN NOT MATCHED THEN INSERT BY NAME",
                    on.join(" AND "),
                    set.join(", ")
                ),
                [],
            )?
        }
    };
    Ok(i64::try_from(rows).unwrap_or(i64::MAX))
}

/// What a trial write did (Phase 4).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TrialResult {
    pub rows_loaded: i64,
    /// Rows the private copy held afterwards.
    pub table_rows: i64,
    /// The snapshot the copy was taken from (0 for an empty start).
    pub base_snapshot: i64,
}

/// Tries a batch against a private, in-memory copy of the table at
/// `base_snapshot` (the last good run's), or at its current version when
/// that is 0. Nothing in the lake changes: no transaction is opened on it,
/// no snapshot is made, and the copy goes when the connection closes.
pub fn trial(
    config: &LakeConfig,
    req: &CommitRequest,
    base_snapshot: i64,
) -> anyhow::Result<TrialResult> {
    let conn = open(config)?;
    let source = format!(
        "(SELECT *, {} AS _cdq_run_id, now() AS _cdq_loaded_at FROM read_parquet({}))",
        literal(&req.run_id),
        literal(&req.parquet_path.to_string_lossy())
    );
    let mut stmt = conn.prepare(&format!("DESCRIBE SELECT * FROM {source}"))?;
    let columns: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    anyhow::ensure!(columns.len() > 2, "the batch has no columns");

    let version = (base_snapshot > 0).then_some(base_snapshot);
    let existing = table_columns(&conn, &req.tenant, &req.table, version)?;
    check_types(&existing, &columns)?;
    let copy = "memory.main.cdq_trial_copy";
    if existing.is_empty() {
        let defs: Vec<String> = columns
            .iter()
            .map(|(n, t)| format!("{} {t}", ident(n)))
            .collect();
        conn.execute_batch(&format!("CREATE TABLE {copy} ({})", defs.join(", ")))?;
    } else {
        let at = version.map_or(String::new(), |v| format!(" AT (VERSION => {v})"));
        conn.execute_batch(&format!(
            "CREATE TABLE {copy} AS SELECT * FROM lake.{}.{}{at}",
            ident(&req.tenant),
            ident(&req.table)
        ))?;
    }
    let rows_loaded = write_batch(&conn, copy, &source, &columns, req)?;
    let table_rows: i64 =
        conn.query_row(&format!("SELECT count(*) FROM {copy}"), [], |r| r.get(0))?;
    Ok(TrialResult {
        rows_loaded,
        table_rows,
        base_snapshot,
    })
}

/// Writes one batch as one snapshot, or does nothing if the run was already
/// committed.
pub fn commit(config: &LakeConfig, req: &CommitRequest) -> anyhow::Result<CommitResult> {
    let conn = open(config)?;
    let schema = ident(&req.tenant);
    let table = format!("lake.{schema}.{}", ident(&req.table));
    if let Some(snapshot_id) = snapshot_for_run(&conn, &req.run_id)? {
        // Report what the earlier commit wrote, read at that version, so a
        // repeated delivery gives the same answer as the first one.
        let rows_loaded = conn
            .query_row(
                &format!(
                    "SELECT count(*) FROM {table} AT (VERSION => {snapshot_id}) WHERE _cdq_run_id = ?"
                ),
                params![req.run_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
        return Ok(CommitResult {
            snapshot_id,
            rows_loaded,
            already_committed: true,
        });
    }
    let source = format!(
        "(SELECT *, {} AS _cdq_run_id, now() AS _cdq_loaded_at FROM read_parquet({}))",
        literal(&req.run_id),
        literal(&req.parquet_path.to_string_lossy())
    );

    // Column names and types as quality wrote them.
    let mut stmt = conn.prepare(&format!("DESCRIBE SELECT * FROM {source}"))?;
    let columns: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
        .collect::<Result<_, _>>()?;
    drop(stmt);
    anyhow::ensure!(columns.len() > 2, "the batch has no columns");

    let existing = table_columns(&conn, &req.tenant, &req.table, None)?;
    check_types(&existing, &columns)?;

    conn.execute_batch("BEGIN TRANSACTION")?;
    let result = (|| -> anyhow::Result<i64> {
        conn.execute_batch(&format!("CREATE SCHEMA IF NOT EXISTS lake.{schema}"))?;
        write_batch(&conn, &table, &source, &columns, req)
    })();
    let result = result.and_then(|rows| {
        conn.execute(
            "CALL lake.set_commit_message('cdq', ?, extra_info => ?)",
            params![format!("run {}", req.run_id), commit_info(&req.run_id)],
        )?;
        Ok(rows)
    });
    let rows_loaded = match result {
        Ok(rows) => {
            conn.execute_batch("COMMIT")?;
            rows
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    };
    let snapshot_id = match snapshot_for_run(&conn, &req.run_id)? {
        Some(id) => id,
        // A batch that changed nothing may not make a snapshot.
        None => conn
            .query_row("SELECT max(snapshot_id) FROM lake.snapshots()", [], |r| {
                r.get::<_, Option<i64>>(0)
            })?
            .unwrap_or(0),
    };
    Ok(CommitResult {
        snapshot_id,
        rows_loaded,
        already_committed: false,
    })
}

/// What a rollback did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RollbackResult {
    /// The new snapshot holding the restored rows.
    pub snapshot_id: i64,
    /// Rows in the table after the rollback.
    pub rows: i64,
    /// True when this rollback had already been done and nothing changed.
    pub already_done: bool,
}

/// Why a rollback cannot be done, as opposed to an error worth retrying.
#[derive(Debug, thiserror::Error)]
pub enum RollbackRefused {
    #[error("snapshot {0} does not exist in the lake")]
    NoSnapshot(i64),
    #[error("the table did not exist at snapshot {0}")]
    NoTable(i64),
}

fn rollback_info(rollback_id: &str) -> String {
    serde_json::json!({ "rollback_id": rollback_id }).to_string()
}

/// Puts `tenant.table` back to how it was at `snapshot_id`, as one new
/// snapshot: every row is replaced by the rows the table held then. Earlier
/// snapshots stay, so a rollback can itself be rolled back. The commit
/// message holds the rollback id, so doing the same rollback again changes
/// nothing.
pub fn rollback(
    config: &LakeConfig,
    tenant: &str,
    table_name: &str,
    snapshot_id: i64,
    rollback_id: &str,
) -> anyhow::Result<RollbackResult> {
    let conn = open(config)?;
    let table = format!("lake.{}.{}", ident(tenant), ident(table_name));
    let info = rollback_info(rollback_id);
    let done = conn
        .query_row(
            "SELECT max(snapshot_id) FROM lake.snapshots() WHERE commit_extra_info = ?",
            params![info],
            |r| r.get::<_, Option<i64>>(0),
        )
        .optional()?
        .flatten();
    if let Some(done) = done {
        let rows = conn
            .query_row(
                &format!("SELECT count(*) FROM {table} AT (VERSION => {done})"),
                [],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
        return Ok(RollbackResult {
            snapshot_id: done,
            rows,
            already_done: true,
        });
    }
    let exists: i64 = conn.query_row(
        "SELECT count(*) FROM lake.snapshots() WHERE snapshot_id = ?",
        params![snapshot_id],
        |r| r.get(0),
    )?;
    if exists == 0 {
        return Err(RollbackRefused::NoSnapshot(snapshot_id).into());
    }
    if conn
        .query_row(
            &format!("SELECT count(*) FROM {table} AT (VERSION => {snapshot_id})"),
            [],
            |r| r.get::<_, i64>(0),
        )
        .is_err()
    {
        return Err(RollbackRefused::NoTable(snapshot_id).into());
    }
    conn.execute_batch("BEGIN TRANSACTION")?;
    let result = (|| -> anyhow::Result<i64> {
        conn.execute(&format!("DELETE FROM {table}"), [])?;
        let rows = conn.execute(
            &format!(
                "INSERT INTO {table} BY NAME SELECT * FROM {table} AT (VERSION => {snapshot_id})"
            ),
            [],
        )?;
        conn.execute(
            "CALL lake.set_commit_message('cdq', ?, extra_info => ?)",
            params![
                format!("rollback {rollback_id} to snapshot {snapshot_id}"),
                info
            ],
        )?;
        Ok(i64::try_from(rows).unwrap_or(i64::MAX))
    })();
    let rows = match result {
        Ok(rows) => {
            conn.execute_batch("COMMIT")?;
            rows
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK");
            return Err(err);
        }
    };
    let new_snapshot = conn
        .query_row(
            "SELECT max(snapshot_id) FROM lake.snapshots() WHERE commit_extra_info = ?",
            params![info],
            |r| r.get::<_, Option<i64>>(0),
        )?
        .unwrap_or(0);
    Ok(RollbackResult {
        snapshot_id: new_snapshot,
        rows,
        already_done: false,
    })
}

/// Summarises a table: rows, snapshots, rows per run, repeated keys.
pub fn inspect(
    config: &LakeConfig,
    tenant: &str,
    table_name: &str,
    key: &[String],
) -> anyhow::Result<TableReport> {
    let conn = open(config)?;
    let table = format!("lake.{}.{}", ident(tenant), ident(table_name));
    let exists: i64 = conn.query_row(
        "SELECT count(*) FROM duckdb_tables() WHERE database_name = 'lake' AND schema_name = ? AND table_name = ?",
        params![tenant, table_name],
        |r| r.get(0),
    )?;
    let lake_snapshots: i64 =
        conn.query_row("SELECT count(*) FROM lake.snapshots()", [], |r| r.get(0))?;
    if exists == 0 {
        return Ok(TableReport {
            table: table_name.to_string(),
            rows: 0,
            lake_snapshots,
            commits: 0,
            rows_by_run: Vec::new(),
            duplicate_keys: None,
        });
    }
    let rows: i64 = conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |r| r.get(0))?;
    let mut stmt = conn.prepare(&format!(
        "SELECT _cdq_run_id, count(*) FROM {table} GROUP BY 1 ORDER BY 1"
    ))?;
    let rows_by_run = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    let mut commits = 0;
    for (run_id, _) in &rows_by_run {
        commits += conn.query_row(
            "SELECT count(*) FROM lake.snapshots() WHERE commit_extra_info = ?",
            params![commit_info(run_id)],
            |r| r.get::<_, i64>(0),
        )?;
    }
    let duplicate_keys = if key.is_empty() {
        None
    } else {
        let cols: Vec<String> = key.iter().map(|k| ident(k)).collect();
        Some(conn.query_row(
            &format!(
                "SELECT count(*) FROM (SELECT {0} FROM {table} GROUP BY {0} HAVING count(*) > 1)",
                cols.join(", ")
            ),
            [],
            |r| r.get(0),
        )?)
    };
    Ok(TableReport {
        table: table_name.to_string(),
        rows,
        lake_snapshots,
        commits,
        rows_by_run,
        duplicate_keys,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use cdq_common::pipeline::WriteMode;

    #[test]
    fn quoting() {
        assert_eq!(ident("a\"b"), "\"a\"\"b\"");
        assert_eq!(literal("it's"), "'it''s'");
    }

    /// Runs only when DuckDB's lake extension can be loaded (set
    /// `LAKE_EXTENSION_DIR`, or have network access to download it).
    #[test]
    fn commits_once_per_run() {
        if std::env::var("CDQ_LAKE_TESTS").is_err() {
            eprintln!("skipped: set CDQ_LAKE_TESTS=1 (and LAKE_EXTENSION_DIR if offline)");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let config = LakeConfig {
            catalog: CatalogLocation::File(dir.path().join("meta/catalog.ducklake")),
            data_path: format!("{}/data/", dir.path().display()),
            extension_dir: std::env::var("LAKE_EXTENSION_DIR").ok(),
        };
        let write = |name: &str, csv: &str| {
            let p = dir.path().join(name);
            let conn = Connection::open_in_memory().unwrap();
            let src = dir.path().join(format!("{name}.csv"));
            std::fs::write(&src, csv).unwrap();
            conn.execute_batch(&format!(
                "COPY (SELECT * FROM read_csv({})) TO {} (FORMAT parquet)",
                literal(&src.to_string_lossy()),
                literal(&p.to_string_lossy())
            ))
            .unwrap();
            p
        };
        let first = write("a.parquet", "id,name\n1,a\n2,b\n");
        let second = write("b.parquet", "id,name,extra\n2,B,x\n3,c,y\n");
        let req = |run: &str, path: &PathBuf, mode| CommitRequest {
            tenant: "default".into(),
            table: "people".into(),
            write_mode: mode,
            primary_key: vec!["id".into()],
            parquet_path: path.clone(),
            run_id: run.into(),
        };
        let r1 = commit(&config, &req("r1", &first, WriteMode::Merge)).unwrap();
        assert!(!r1.already_committed);
        assert_eq!(r1.rows_loaded, 2);
        let again = commit(&config, &req("r1", &first, WriteMode::Merge)).unwrap();
        assert!(again.already_committed);
        assert_eq!(again.snapshot_id, r1.snapshot_id);
        assert_eq!(again.rows_loaded, 2);
        let r2 = commit(&config, &req("r2", &second, WriteMode::Merge)).unwrap();
        assert!(r2.snapshot_id > r1.snapshot_id);
        let report = inspect(&config, "default", "people", &["id".into()]).unwrap();
        assert_eq!(report.rows, 3);
        assert_eq!(report.duplicate_keys, Some(0));
        let r3 = commit(&config, &req("r3", &first, WriteMode::Replace)).unwrap();
        assert!(r3.snapshot_id > r2.snapshot_id);
        assert_eq!(inspect(&config, "default", "people", &[]).unwrap().rows, 2);
        let r4 = commit(&config, &req("r4", &first, WriteMode::Append)).unwrap();
        assert_eq!(r4.rows_loaded, 2);
        let report = inspect(&config, "default", "people", &["id".into()]).unwrap();
        assert_eq!(report.rows, 4);
        assert_eq!(report.duplicate_keys, Some(2));
        assert_eq!(report.commits, 2);
        // Roll back to the first merge: two rows, as one new snapshot; doing
        // it again changes nothing.
        let back = rollback(&config, "default", "people", r1.snapshot_id, "rb1").unwrap();
        assert!(!back.already_done);
        assert_eq!(back.rows, 2);
        assert!(back.snapshot_id > r4.snapshot_id);
        assert_eq!(inspect(&config, "default", "people", &[]).unwrap().rows, 2);
        let again = rollback(&config, "default", "people", r1.snapshot_id, "rb1").unwrap();
        assert!(again.already_done);
        assert_eq!(again.snapshot_id, back.snapshot_id);
        // And a rollback can be undone by rolling back to the snapshot before it.
        let undo = rollback(&config, "default", "people", r4.snapshot_id, "rb2").unwrap();
        assert_eq!(undo.rows, 4);
        assert!(matches!(
            rollback(&config, "default", "people", 999_999, "rb3")
                .unwrap_err()
                .downcast_ref::<RollbackRefused>(),
            Some(RollbackRefused::NoSnapshot(999_999))
        ));
        // Data files are Parquet under the data path, not inside the catalog.
        let files = walk(&dir.path().join("data"));
        assert!(files.iter().any(|f| f.ends_with(".parquet")), "{files:?}");
    }

    /// Phase 4: a trial writes to a private copy at a snapshot and never
    /// changes the lake; a batch that changes a column's type is refused.
    #[test]
    fn trials_use_a_copy_and_types_are_guarded() {
        if std::env::var("CDQ_LAKE_TESTS").is_err() {
            eprintln!("skipped: set CDQ_LAKE_TESTS=1 (and LAKE_EXTENSION_DIR if offline)");
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let config = LakeConfig {
            catalog: CatalogLocation::File(dir.path().join("meta/catalog.ducklake")),
            data_path: format!("{}/data/", dir.path().display()),
            extension_dir: std::env::var("LAKE_EXTENSION_DIR").ok(),
        };
        let write = |name: &str, csv: &str| {
            let p = dir.path().join(name);
            let conn = Connection::open_in_memory().unwrap();
            let src = dir.path().join(format!("{name}.csv"));
            std::fs::write(&src, csv).unwrap();
            conn.execute_batch(&format!(
                "COPY (SELECT * FROM read_csv({})) TO {} (FORMAT parquet)",
                literal(&src.to_string_lossy()),
                literal(&p.to_string_lossy())
            ))
            .unwrap();
            p
        };
        let good = write("good.parquet", "id,hours\n1,8\n2,6\n");
        let more = write("more.parquet", "id,hours\n3,7\n4,5\n");
        let decimals = write("decimals.parquet", "id,hours\n5,7.5\n");
        let req = |run: &str, path: &PathBuf| CommitRequest {
            tenant: "default".into(),
            table: "shifts".into(),
            write_mode: WriteMode::Append,
            primary_key: vec![],
            parquet_path: path.clone(),
            run_id: run.into(),
        };
        let first = commit(&config, &req("r1", &good)).unwrap();
        let snapshots = |config: &LakeConfig| {
            open(config)
                .unwrap()
                .query_row("SELECT count(*) FROM lake.snapshots()", [], |r| {
                    r.get::<_, i64>(0)
                })
                .unwrap()
        };
        let before = snapshots(&config);

        let t = trial(&config, &req("t1", &more), first.snapshot_id).unwrap();
        assert_eq!(t.rows_loaded, 2);
        assert_eq!(t.table_rows, 4);
        assert_eq!(snapshots(&config), before, "a trial makes no snapshot");
        assert_eq!(inspect(&config, "default", "shifts", &[]).unwrap().rows, 2);

        let refused = trial(&config, &req("t2", &decimals), first.snapshot_id).unwrap_err();
        assert!(matches!(
            refused.downcast_ref::<Refused>(),
            Some(Refused::TypeChange { column, .. }) if column == "hours"
        ));
        let refused = commit(&config, &req("r2", &decimals)).unwrap_err();
        assert!(refused.downcast_ref::<Refused>().is_some());
        assert_eq!(snapshots(&config), before);
        assert_eq!(inspect(&config, "default", "shifts", &[]).unwrap().rows, 2);
    }

    fn walk(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(dir) {
            for e in entries.flatten() {
                let p = e.path();
                if p.is_dir() {
                    out.extend(walk(&p));
                } else {
                    out.push(p.to_string_lossy().to_string());
                }
            }
        }
        out
    }
}

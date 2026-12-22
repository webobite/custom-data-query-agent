//! Connectors: how the pipeline reads a source.
//!
//! Every source type implements one trait, [`Connector`], with `schema`,
//! `read` and a cursor, and every connector must pass the shared test suite
//! in [`testkit`]. Three connectors ship:
//!
//! - [`files::FileConnector`] reads CSV or Parquet from a local folder,
//!   Amazon S3 or Google Cloud Storage.
//! - [`postgres::PostgresConnector`] reads one table or view of a Postgres
//!   database, optionally only the rows past a cursor column.
//! - [`rest::RestConnector`] reads JSON records from an HTTPS API, following
//!   its pages, optionally only the records past a cursor field.
//!
//! Incremental reads: a pipeline may name a cursor column (a column or
//! record field that only grows). Its connector then reports
//! [`Connector::has_cursor`]. `read(Some(c))` then returns only rows whose
//! cursor is greater than `c`, and [`ReadOutput::cursor`] is the largest cursor
//! value read (or `c` again when nothing is new), which the catalog stores for
//! the pipeline's next run. [`Connector::read_range`] reads an inclusive range
//! of cursor values for backfills without moving the stored cursor.
//!
//! A connector returns a Polars `DataFrame`, which is Apache Arrow in memory.
//! CSV columns come back as text, exactly as written; the quality service
//! converts them to the pipeline's types and rejects the rows that do not fit,
//! so a bad value is never silently turned into a null.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod files;
pub mod frames;
pub mod postgres;
pub mod rest;
pub mod testkit;

use async_trait::async_trait;
use polars::prelude::DataFrame;

/// What went wrong reading a source. Only [`ConnectorError::Unavailable`] is
/// worth retrying; the rest fail the run at once with a clear reason.
#[derive(Debug, thiserror::Error)]
pub enum ConnectorError {
    /// The source settings are wrong (a bad path, an unknown format).
    #[error("source settings are not valid: {0}")]
    Config(String),
    /// The file, object, table or endpoint does not exist.
    #[error("source not found")]
    NotFound,
    /// The source exists but cannot be read as the format it claims.
    #[error("source could not be read: {0}")]
    Invalid(String),
    /// A network or service error that may pass.
    #[error("source is not reachable right now: {0}")]
    Unavailable(String),
}

impl ConnectorError {
    pub fn is_retryable(&self) -> bool {
        matches!(self, Self::Unavailable(_))
    }
}

/// What one read returns.
#[derive(Debug, Clone)]
pub struct ReadOutput {
    pub frame: DataFrame,
    /// Where to start next time, for incremental sources: the largest cursor
    /// value read, or the cursor passed in when nothing was new. Sources
    /// without a cursor (whole files) return `None`.
    pub cursor: Option<String>,
    /// SHA-256 of the bytes read, so a run record shows exactly which
    /// version of a file was loaded.
    pub fingerprint: String,
    /// Bytes read from the source.
    pub bytes_read: u64,
}

/// An inclusive range of cursor values, for backfills. Either end may be
/// open.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CursorRange {
    pub from: Option<String>,
    pub to: Option<String>,
}

/// The one trait every connector implements.
#[async_trait]
pub trait Connector: Send + Sync {
    /// `file`, `s3`, `postgres` or `rest`.
    fn kind(&self) -> &'static str;

    /// True when the source settings name a cursor, so reads can be
    /// incremental and backfills can pick a range.
    fn has_cursor(&self) -> bool {
        false
    }

    /// Column names the source holds now, in order.
    async fn schema(&self) -> Result<Vec<String>, ConnectorError>;

    /// Reads rows newer than `cursor` (all rows when `None`). Sources without
    /// a cursor ignore it and read everything.
    async fn read(&self, cursor: Option<&str>) -> Result<ReadOutput, ConnectorError>;

    /// Reads the rows whose cursor is within `range`, for a backfill.
    async fn read_range(&self, range: &CursorRange) -> Result<ReadOutput, ConnectorError> {
        if range.from.is_none() && range.to.is_none() {
            return self.read(None).await;
        }
        Err(ConnectorError::Config(format!(
            "a {} source has no cursor, so a backfill cannot pick a range; \
             run it without from and to to reload everything",
            self.kind()
        )))
    }
}

/// The ingest service's settings for every connector.
#[derive(Debug, Clone)]
pub struct ConnectorEnv {
    pub files: files::FileEnv,
    pub postgres: postgres::PostgresEnv,
    pub rest: rest::RestEnv,
}

impl ConnectorEnv {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            files: files::FileEnv::from_env()?,
            postgres: postgres::PostgresEnv::from_env()?,
            rest: rest::RestEnv::from_env()?,
        })
    }
}

/// Prefix every environment variable holding a source secret must carry.
/// Source settings name such a variable instead of holding the secret, so
/// secrets live only in the ingest service's environment (or its secret
/// store) and never in the catalog, events or logs.
pub const SECRET_ENV_PREFIX: &str = "CDQ_SECRET_";

/// Reads the secret held in the environment variable `name`, which must
/// start with [`SECRET_ENV_PREFIX`].
pub fn secret_from_env(name: &str, what: &str) -> Result<String, ConnectorError> {
    if !name.starts_with(SECRET_ENV_PREFIX)
        || name.len() <= SECRET_ENV_PREFIX.len()
        || !name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
    {
        return Err(ConnectorError::Config(format!(
            "{what} must name an environment variable that starts with {SECRET_ENV_PREFIX} \
             (upper-case letters, digits and _)"
        )));
    }
    match std::env::var(name) {
        Ok(value) if !value.is_empty() => Ok(value),
        _ => Err(ConnectorError::Config(format!(
            "the ingest service has no {name} set"
        ))),
    }
}

/// Builds the connector for a source from its kind and settings, and the
/// pipeline's cursor column if it has one.
pub fn connector_for(
    kind: &str,
    settings_json: &str,
    cursor_column: Option<&str>,
    env: &ConnectorEnv,
) -> Result<Box<dyn Connector>, ConnectorError> {
    let cursor_column = cursor_column.filter(|c| !c.is_empty());
    match kind {
        "file" | "s3" => {
            if cursor_column.is_some() {
                return Err(ConnectorError::Config(
                    "file sources are read whole; a pipeline on one cannot have a cursor_column"
                        .into(),
                ));
            }
            Ok(Box::new(files::FileConnector::from_settings(
                kind,
                settings_json,
                &env.files,
            )?))
        }
        "postgres" => Ok(Box::new(postgres::PostgresConnector::from_settings(
            settings_json,
            cursor_column,
            &env.postgres,
        )?)),
        "rest" => Ok(Box::new(rest::RestConnector::from_settings(
            settings_json,
            cursor_column,
            &env.rest,
        )?)),
        other => Err(ConnectorError::Config(format!(
            "unknown source kind {other:?}"
        ))),
    }
}

/// Settings JSON, treating an empty string as `{}`.
pub(crate) fn settings_or_empty(settings_json: &str) -> &str {
    if settings_json.trim().is_empty() {
        "{}"
    } else {
        settings_json
    }
}

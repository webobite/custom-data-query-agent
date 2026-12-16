//! Connectors: how the pipeline reads a source.
//!
//! Every source type implements one trait, [`Connector`], with `schema`,
//! `read` and a cursor, and every connector must pass the shared test suite
//! in [`testkit`]. Phase 1 ships the files connector ([`files::FileConnector`]),
//! which reads CSV or Parquet from a local folder, Amazon S3 or Google Cloud
//! Storage. The Postgres and REST connectors come in Phase 2.
//!
//! A connector returns a Polars `DataFrame`, which is Apache Arrow in memory.
//! CSV columns come back as text, exactly as written; the quality service
//! converts them to the pipeline's types and rejects the rows that do not fit,
//! so a bad value is never silently turned into a null.

pub mod files;
pub mod frames;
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
    /// The file or object does not exist.
    #[error("source file not found")]
    NotFound,
    /// The file exists but cannot be read as the format it claims.
    #[error("source file could not be read: {0}")]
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
    /// Where to start next time, for incremental sources. The files
    /// connector reads whole files and returns `None`.
    pub cursor: Option<String>,
    /// SHA-256 of the bytes read, so a run record shows exactly which
    /// version of a file was loaded.
    pub fingerprint: String,
    /// Bytes read from the source.
    pub bytes_read: u64,
}

/// The one trait every connector implements.
#[async_trait]
pub trait Connector: Send + Sync {
    /// `file`, `s3`, later `postgres` or `rest`.
    fn kind(&self) -> &'static str;

    /// Column names the source holds now, in order.
    async fn schema(&self) -> Result<Vec<String>, ConnectorError>;

    /// Reads rows newer than `cursor` (all rows when `None`).
    async fn read(&self, cursor: Option<&str>) -> Result<ReadOutput, ConnectorError>;
}

/// Builds the connector for a source from its kind and settings.
pub fn connector_for(
    kind: &str,
    settings_json: &str,
    env: &files::FileEnv,
) -> Result<Box<dyn Connector>, ConnectorError> {
    match kind {
        "file" | "s3" => Ok(Box::new(files::FileConnector::from_settings(
            kind,
            settings_json,
            env,
        )?)),
        "postgres" | "rest" => Err(ConnectorError::Config(format!(
            "the {kind} connector arrives in a later release"
        ))),
        other => Err(ConnectorError::Config(format!(
            "unknown source kind {other:?}"
        ))),
    }
}

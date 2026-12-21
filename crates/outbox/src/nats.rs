//! Connecting to NATS and setting up the JetStream streams.
//!
//! The host is chosen by settings alone: a local container
//! (`nats://localhost:4222`), Synadia Cloud's free plan
//! (`tls://connect.ngs.global` with a credentials file), or a self-run cluster
//! later.
//!
//! Settings:
//! - `NATS_URL` (required to turn events on)
//! - `NATS_CREDS_FILE`: path to a `.creds` file (Synadia gives you one)
//! - `NATS_CREDS`: the same file's contents, for hosts that only take secrets
//!   as environment variables

use std::time::Duration;

use async_nats::jetstream::{self, stream};
use cdq_common::config::env_opt;

/// The stream that holds run events (`run.requested.<tenant>` and
/// `run.failed.<tenant>`).
pub const RUNS_STREAM: &str = "CDQ_RUNS";
/// The stream that holds batch events (`batch.staged.<tenant>`,
/// `batch.passed.<tenant>`, `batch.committed.<tenant>`).
pub const BATCHES_STREAM: &str = "CDQ_BATCHES";
/// The stream that holds table events (`table.rollback.<tenant>`,
/// `table.rolled_back.<tenant>`).
pub const TABLES_STREAM: &str = "CDQ_TABLES";
/// The stream that holds repair events (`checks.degraded.<tenant>`,
/// `fix.proposed.<tenant>`, `fix.approved.<tenant>`, `fix.applied.<tenant>`).
/// Added in Phase 4.
pub const REPAIRS_STREAM: &str = "CDQ_REPAIRS";
/// The stream that holds events no consumer could handle after every
/// delivery: `dlq.<consumer>.<original subject>`, with the reason in headers.
pub const DEAD_LETTER_STREAM: &str = "CDQ_DEAD_LETTERS";
/// Subject prefix of dead letters.
pub const DEAD_LETTER_PREFIX: &str = "dlq";
/// How long JetStream remembers a message id to drop a repeat.
pub const DUPLICATE_WINDOW: Duration = Duration::from_secs(120);

#[derive(Debug, Clone)]
pub struct NatsSettings {
    pub url: String,
    pub creds_file: Option<String>,
    pub creds: Option<String>,
    pub name: String,
}

impl NatsSettings {
    /// Reads the settings. Returns `None` when `NATS_URL` is unset.
    pub fn from_env(name: &str) -> Option<Self> {
        Some(Self {
            url: env_opt("NATS_URL")?,
            creds_file: env_opt("NATS_CREDS_FILE"),
            creds: env_opt("NATS_CREDS"),
            name: name.to_string(),
        })
    }
}

/// Connects to NATS.
pub async fn connect(settings: &NatsSettings) -> anyhow::Result<async_nats::Client> {
    let mut options = async_nats::ConnectOptions::new()
        .name(&settings.name)
        .connection_timeout(Duration::from_secs(10))
        .retry_on_initial_connect();
    if let Some(path) = &settings.creds_file {
        options = options.credentials_file(path).await?;
    } else if let Some(creds) = &settings.creds {
        options = options.credentials(creds)?;
    }
    let client = options.connect(&settings.url).await?;
    Ok(client)
}

/// Creates the streams if they are missing. Safe to call from every service.
pub async fn ensure_streams(js: &jetstream::Context) -> anyhow::Result<()> {
    js.get_or_create_stream(stream::Config {
        name: RUNS_STREAM.to_string(),
        subjects: vec!["run.>".to_string()],
        duplicate_window: DUPLICATE_WINDOW,
        max_age: Duration::from_secs(7 * 24 * 3600),
        storage: stream::StorageType::File,
        ..Default::default()
    })
    .await?;
    js.get_or_create_stream(stream::Config {
        name: BATCHES_STREAM.to_string(),
        subjects: vec!["batch.>".to_string()],
        duplicate_window: DUPLICATE_WINDOW,
        max_age: Duration::from_secs(7 * 24 * 3600),
        storage: stream::StorageType::File,
        ..Default::default()
    })
    .await?;
    js.get_or_create_stream(stream::Config {
        name: TABLES_STREAM.to_string(),
        subjects: vec!["table.>".to_string()],
        duplicate_window: DUPLICATE_WINDOW,
        max_age: Duration::from_secs(7 * 24 * 3600),
        storage: stream::StorageType::File,
        ..Default::default()
    })
    .await?;
    js.get_or_create_stream(stream::Config {
        name: REPAIRS_STREAM.to_string(),
        subjects: vec!["checks.>".to_string(), "fix.>".to_string()],
        duplicate_window: DUPLICATE_WINDOW,
        // Kept as long as dead letters: a fix may wait days for approval.
        max_age: Duration::from_secs(30 * 24 * 3600),
        storage: stream::StorageType::File,
        ..Default::default()
    })
    .await?;
    js.get_or_create_stream(stream::Config {
        name: DEAD_LETTER_STREAM.to_string(),
        subjects: vec![format!("{DEAD_LETTER_PREFIX}.>")],
        duplicate_window: DUPLICATE_WINDOW,
        // Kept longer than the other streams so an operator can look into
        // them; the catalog also records each one.
        max_age: Duration::from_secs(30 * 24 * 3600),
        storage: stream::StorageType::File,
        ..Default::default()
    })
    .await?;
    Ok(())
}

/// Connects to NATS, creates the streams and starts an outbox relay for
/// `pool`. Returns the JetStream context and the relay task.
pub async fn start(
    settings: &NatsSettings,
    pool: sqlx::PgPool,
    stop: tokio::sync::watch::Receiver<bool>,
) -> anyhow::Result<(jetstream::Context, tokio::task::JoinHandle<()>)> {
    let client = connect(settings).await?;
    let js = jetstream::new(client);
    ensure_streams(&js).await?;
    let relay = crate::Relay::new(pool, js.clone(), crate::RelaySettings::default());
    let task = tokio::spawn(relay.run(stop));
    Ok((js, task))
}

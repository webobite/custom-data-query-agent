//! The agents service (Phase 4): repair agents for failed and degraded runs.
//!
//! It hears `run.failed` and `checks.degraded`, opens one incident per run
//! and works it through four agents:
//!
//! - **triage** reads the run, its check results and its trace id, changes
//!   nothing, and sets a severity;
//! - **investigator** finds the cause (a renamed column, a type change, a
//!   bad file, an expired credential or a check that is too strict) from the
//!   check counts, the columns the batch arrived with, the last good run and
//!   its snapshot;
//! - **fixer** writes the fix as a new pipeline config version (a column
//!   map, a column type or a reject threshold) and starts a trial of it on a
//!   copy of the table at the last good snapshot;
//! - **reviewer** compares the trial with the run it repairs and the last
//!   good run, and sends back a fix whose claims do not cite their evidence.
//!
//! Every claim goes into an append-only evidence ledger with the ids of what
//! backs it. A fix that passes is published as `fix.proposed`; the catalog
//! applies it only on `fix.approved`, which a person with the admin scope
//! sends (or a tenant's setting sends for listed low-risk kinds). The agents
//! reach everything through the gateway with a key scoped to one tenant and
//! the `read` and `repair` scopes; they never write SQL, run code, touch
//! credentials or change live data. Limits on model calls, tokens and
//! trials apply per incident and per tenant per day; at a limit the agents
//! hand the incident to a person with what they found.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod engine;
mod grpc;
pub mod handlers;
pub mod ledger;
pub mod logic;
pub mod tools;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cdq_ask::Model;
use cdq_common::config::{env_opt, env_or, env_parse};
use cdq_common::internal_auth::InternalKey;
use cdq_contracts::agents::v1::agents_service_server::AgentsServiceServer;
use cdq_outbox::consumer::{ConsumerSettings, run_consumer};
use cdq_outbox::nats::NatsSettings;
use sqlx::migrate::Migrator;
use tokio::sync::watch;

pub use engine::{Engine, Limits};
pub use grpc::AgentsGrpc;
pub use tools::{GatewayTools, ToolError, Tools, WhoAmI};

/// The gRPC audience the gateway signs tokens for.
pub const AUDIENCE: &str = "agents";
/// The Postgres schema this service owns.
pub const SCHEMA: &str = "agents";

pub static MIGRATOR: Migrator = sqlx::migrate!("./migrations");

#[derive(Debug, Clone)]
pub struct Settings {
    /// `AGENTS_GRPC_ADDR`, default `0.0.0.0:50056`.
    pub grpc_addr: String,
    /// `DATABASE_URL` (required).
    pub database_url: String,
    /// `DB_MAX_CONNECTIONS`, default 5.
    pub max_connections: u32,
    /// `NATS_URL` and friends. Without them the agents hear nothing.
    pub nats: Option<NatsSettings>,
    /// `GATEWAY_URL`, default `http://127.0.0.1:8000`.
    pub gateway_url: String,
    /// `AGENTS_API_KEY`: a gateway key with `--scopes read,repair`. Without
    /// it the agents serve their incident list but open no incidents.
    pub api_key: Option<String>,
    /// `AGENTS_HTTP_TIMEOUT_MS`, default 15000, for calls to the gateway.
    pub http_timeout_ms: u64,
    /// The optional model that ranks candidate fixes:
    /// `AGENTS_MODEL_PROVIDER` (`none` by default, or `ollama` or `openai`),
    /// `AGENTS_MODEL_URL`, `AGENTS_MODEL`, `AGENTS_MODEL_API_KEY`,
    /// `AGENTS_MODEL_TIMEOUT_MS`.
    pub model: cdq_ask::Settings,
    /// Default limits for tenants with no settings of their own:
    /// `AGENTS_MAX_MODEL_CALLS` (4), `AGENTS_MAX_TOKENS` (20000),
    /// `AGENTS_MAX_TRIALS` (2) per incident, and `AGENTS_MAX_INCIDENTS_PER_DAY`
    /// (50) and `AGENTS_MAX_TRIALS_PER_DAY` (20) per tenant.
    pub limits: Limits,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        let defaults = Limits::default();
        let limits = Limits {
            auto_apply: Vec::new(),
            max_model_calls_per_incident: env_parse(
                "AGENTS_MAX_MODEL_CALLS",
                defaults.max_model_calls_per_incident,
            )?,
            max_tokens_per_incident: env_parse(
                "AGENTS_MAX_TOKENS",
                defaults.max_tokens_per_incident,
            )?,
            max_trials_per_incident: env_parse(
                "AGENTS_MAX_TRIALS",
                defaults.max_trials_per_incident,
            )?,
            max_incidents_per_day: env_parse(
                "AGENTS_MAX_INCIDENTS_PER_DAY",
                defaults.max_incidents_per_day,
            )?,
            max_trials_per_day: env_parse(
                "AGENTS_MAX_TRIALS_PER_DAY",
                defaults.max_trials_per_day,
            )?,
        };
        limits.validate().map_err(|e| anyhow::anyhow!(e))?;
        Ok(Self {
            grpc_addr: env_or("AGENTS_GRPC_ADDR", "0.0.0.0:50056"),
            database_url: env_opt("DATABASE_URL")
                .ok_or_else(|| anyhow::anyhow!("DATABASE_URL is required for the agents"))?,
            max_connections: env_parse("DB_MAX_CONNECTIONS", 5)?,
            nats: NatsSettings::from_env("cdq-agents"),
            gateway_url: env_or("GATEWAY_URL", "http://127.0.0.1:8000"),
            api_key: env_opt("AGENTS_API_KEY"),
            http_timeout_ms: env_parse("AGENTS_HTTP_TIMEOUT_MS", 15_000)?,
            model: cdq_ask::Settings {
                grpc_addr: String::new(),
                query_url: String::new(),
                provider: env_or("AGENTS_MODEL_PROVIDER", "none").to_lowercase(),
                model_url: env_opt("AGENTS_MODEL_URL"),
                model: env_opt("AGENTS_MODEL"),
                api_key: env_opt("AGENTS_MODEL_API_KEY"),
                model_timeout_ms: env_parse("AGENTS_MODEL_TIMEOUT_MS", 30_000)?,
                grpc_timeout_ms: 0,
            },
            limits,
        })
    }

    /// The model, or `None` when switched off.
    pub fn build_model(&self) -> anyhow::Result<Option<Arc<dyn Model>>> {
        if self.model.provider == "none" {
            return Ok(None);
        }
        Ok(Some(self.model.build_model()?))
    }
}

/// A stand-in for the gateway when no key is set: every call fails.
struct NoTools;

#[async_trait::async_trait]
impl Tools for NoTools {
    async fn whoami(&self) -> Result<WhoAmI, ToolError> {
        Err(ToolError::Unavailable("AGENTS_API_KEY is not set".into()))
    }
    async fn run(&self, _: &str) -> Result<logic::RunInfo, ToolError> {
        self.whoami().await.map(|_| unreachable!())
    }
    async fn pipeline(&self, _: &str) -> Result<logic::PipelineInfo, ToolError> {
        self.whoami().await.map(|_| unreachable!())
    }
    async fn checks(&self, _: &str) -> Result<Option<logic::BatchInfo>, ToolError> {
        self.whoami().await.map(|_| unreachable!())
    }
    async fn last_good_run(&self, _: &str) -> Result<Option<logic::RunInfo>, ToolError> {
        self.whoami().await.map(|_| unreachable!())
    }
    async fn samples(&self, _: &str, _: &str) -> Result<Vec<logic::Sample>, ToolError> {
        self.whoami().await.map(|_| unreachable!())
    }
    async fn start_trial(
        &self,
        _: &str,
        _: &str,
        _: &logic::ConfigChange,
    ) -> Result<logic::RunInfo, ToolError> {
        self.whoami().await.map(|_| unreachable!())
    }
}

/// Asks the gateway who the key is, until it answers. A key with too much
/// power stops the agents for good.
async fn identify(
    tools: &dyn Tools,
    mut shutdown: watch::Receiver<bool>,
) -> anyhow::Result<Option<WhoAmI>> {
    let mut wait = Duration::from_secs(1);
    loop {
        match tools.whoami().await {
            Ok(who) => {
                who.check().map_err(|e| anyhow::anyhow!(e))?;
                return Ok(Some(who));
            }
            Err(ToolError::Refused(e)) => anyhow::bail!("the gateway refused AGENTS_API_KEY: {e}"),
            Err(e) => tracing::warn!(error = %e, "waiting for the gateway to check AGENTS_API_KEY"),
        }
        tokio::select! {
            _ = tokio::time::sleep(wait) => {}
            _ = shutdown.changed() => return Ok(None),
        }
        wait = (wait * 2).min(Duration::from_secs(30));
    }
}

/// Connects to Postgres (running migrations) and NATS, starts the outbox
/// relay and, once the gateway has checked the agents' key, the event
/// consumers; serves gRPC on `listener` until `shutdown` resolves.
pub async fn serve(
    settings: Settings,
    key: InternalKey,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let pool = cdq_common::db::connect_and_migrate(
        &settings.database_url,
        SCHEMA,
        settings.max_connections,
        &MIGRATOR,
    )
    .await?;
    tracing::info!("agents database ready");
    let model = settings.build_model()?;

    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = Vec::new();
    match (&settings.nats, &settings.api_key) {
        (Some(nats), Some(api_key)) => {
            let (js, relay) = cdq_outbox::nats::start(nats, pool.clone(), stop_rx.clone()).await?;
            tasks.push(relay);
            let tools: Arc<dyn Tools> = Arc::new(GatewayTools::new(
                &settings.gateway_url,
                api_key.clone(),
                Duration::from_millis(settings.http_timeout_ms.max(1)),
            )?);
            let (pool, limits, stop) = (pool.clone(), settings.limits.clone(), stop_rx.clone());
            tasks.push(tokio::spawn(async move {
                let who = match identify(tools.as_ref(), stop.clone()).await {
                    Ok(Some(who)) => who,
                    Ok(None) => return,
                    Err(e) => {
                        tracing::error!(error = %e, "the repair agents will not start");
                        return;
                    }
                };
                tracing::info!(tenant = %who.tenant, "repair agents started");
                let engine = Arc::new(Engine::new(
                    pool,
                    tools,
                    model,
                    limits,
                    who.tenant,
                    who.subject,
                ));
                if let Err(e) = consume(js, engine, stop).await {
                    tracing::error!(error = %e, "repair agent consumers stopped");
                }
            }));
        }
        (Some(nats), None) => {
            let (_, relay) = cdq_outbox::nats::start(nats, pool.clone(), stop_rx.clone()).await?;
            tasks.push(relay);
            tracing::warn!("AGENTS_API_KEY is not set: the agents open no incidents");
        }
        (None, _) => tracing::warn!("NATS_URL is not set: the agents hear no events"),
    }

    let reader = Arc::new(Engine::new(
        pool,
        Arc::new(NoTools),
        None,
        settings.limits.clone(),
        String::new(),
        String::new(),
    ));
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    let result = tonic::transport::Server::builder()
        .trace_fn(cdq_common::telemetry::grpc_span)
        .add_service(AgentsServiceServer::with_interceptor(
            AgentsGrpc::new(reader),
            key.interceptor(AUDIENCE),
        ))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await;
    let _ = stop_tx.send(true);
    for task in tasks {
        let _ = task.await;
    }
    result?;
    Ok(())
}

async fn consume(
    js: async_nats::jetstream::Context,
    engine: Arc<Engine>,
    stop: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    use cdq_outbox::nats::{BATCHES_STREAM, REPAIRS_STREAM, RUNS_STREAM};
    let failures = ConsumerSettings::from_env(RUNS_STREAM, handlers::FAILURES, "run.failed.>")?;
    let commits =
        ConsumerSettings::from_env(BATCHES_STREAM, handlers::COMMITS, "batch.committed.>")?;
    let degraded =
        ConsumerSettings::from_env(REPAIRS_STREAM, handlers::DEGRADED, "checks.degraded.>")?;
    let applied = ConsumerSettings::from_env(REPAIRS_STREAM, handlers::APPLIED, "fix.applied.>")?;
    let tasks = vec![
        tokio::spawn(run_consumer(
            js.clone(),
            failures,
            Arc::new(handlers::RunFailedHandler(engine.clone())),
            stop.clone(),
        )),
        tokio::spawn(run_consumer(
            js.clone(),
            commits,
            Arc::new(handlers::CommittedHandler(engine.clone())),
            stop.clone(),
        )),
        tokio::spawn(run_consumer(
            js.clone(),
            degraded,
            Arc::new(handlers::DegradedHandler(engine.clone())),
            stop.clone(),
        )),
        tokio::spawn(run_consumer(
            js,
            applied,
            Arc::new(handlers::AppliedHandler(engine)),
            stop,
        )),
    ];
    for task in tasks {
        task.await?;
    }
    Ok(())
}

//! The ask service: answers a question in plain language with one checked
//! SELECT.
//!
//! For each question it reads the caller's view of the tables from the query
//! service, builds a prompt, asks the model for SQL, checks that SQL with the
//! SQL guard, and hands it to the query service, which checks it again and
//! runs it read-only on the caller's (possibly masked) views. A caller may
//! also send SQL directly, such as the SQL an earlier answer returned, to
//! page through it without asking the model again.
//!
//! Only the gateway calls this service. Every call must carry a signed
//! internal token for the `ask` audience.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod model;
pub mod prompt;

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use cdq_common::Scope;
use cdq_common::config::{env_opt, env_or, env_parse};
use cdq_common::internal_auth::{AuthContext, InternalKey, caller};
use cdq_contracts::ask::v1 as pb;
use cdq_contracts::ask::v1::ask_service_server::{AskService, AskServiceServer};
use cdq_contracts::query::v1 as qpb;
use cdq_contracts::query::v1::query_service_client::QueryServiceClient;
use cdq_sqlguard::{Policy, Reason, Refusal};
use prost::Message;
use tonic::transport::Channel;
use tonic::{Code, Request, Response, Status};

pub use model::{Api, HttpModel, Model, ModelError, NoModel};

/// The gRPC audience the gateway signs tokens for.
pub const AUDIENCE: &str = "ask";
/// The query service's audience.
const QUERY_AUDIENCE: &str = "query";
/// The longest SQL a caller may send.
pub const MAX_SQL_CHARS: usize = cdq_sqlguard::MAX_SQL_CHARS;
/// The most rows one page may hold.
pub const MAX_LIMIT: u32 = 100;
/// The furthest one may page.
pub const MAX_OFFSET: u32 = 100_000;

#[derive(Debug, Clone)]
pub struct Settings {
    /// `ASK_GRPC_ADDR`, default `0.0.0.0:50054`.
    pub grpc_addr: String,
    /// `QUERY_GRPC_URL`, default `http://127.0.0.1:50051`.
    pub query_url: String,
    /// `ASK_MODEL_PROVIDER`: `ollama` (default), `openai` (any server with an
    /// OpenAI-compatible chat completions API) or `none`.
    pub provider: String,
    /// `ASK_MODEL_URL`. Default `http://127.0.0.1:11434` for Ollama;
    /// required for `openai`, for example a hosted provider's `/v1` base URL.
    pub model_url: Option<String>,
    /// `ASK_MODEL`, the model name. Default `llama3` for Ollama; required for
    /// `openai`.
    pub model: Option<String>,
    /// `ASK_MODEL_API_KEY`, sent as a bearer token when set.
    pub api_key: Option<String>,
    /// `ASK_MODEL_TIMEOUT_MS`, default 30000.
    pub model_timeout_ms: u64,
    /// `GRPC_TIMEOUT_MS`, for calls to the query service, default 15000.
    pub grpc_timeout_ms: u64,
}

impl Settings {
    pub fn from_env() -> anyhow::Result<Self> {
        Ok(Self {
            grpc_addr: env_or("ASK_GRPC_ADDR", "0.0.0.0:50054"),
            query_url: env_or("QUERY_GRPC_URL", "http://127.0.0.1:50051"),
            provider: env_or("ASK_MODEL_PROVIDER", "ollama").to_lowercase(),
            model_url: env_opt("ASK_MODEL_URL"),
            model: env_opt("ASK_MODEL"),
            api_key: env_opt("ASK_MODEL_API_KEY"),
            model_timeout_ms: env_parse("ASK_MODEL_TIMEOUT_MS", 30_000)?,
            grpc_timeout_ms: env_parse("GRPC_TIMEOUT_MS", 15_000)?,
        })
    }

    /// A label for logs, such as `ollama/llama3`. Never holds the key.
    pub fn model_label(&self) -> String {
        match self.build_model() {
            Ok(model) => model.label(),
            Err(_) => format!("{} (misconfigured)", self.provider),
        }
    }

    /// The model these settings describe.
    pub fn build_model(&self) -> anyhow::Result<Arc<dyn Model>> {
        let timeout = Duration::from_millis(self.model_timeout_ms.max(1));
        match self.provider.as_str() {
            "none" => Ok(Arc::new(NoModel)),
            "ollama" => Ok(Arc::new(HttpModel::new(
                Api::Ollama,
                self.model_url
                    .as_deref()
                    .unwrap_or("http://127.0.0.1:11434"),
                self.model.as_deref().unwrap_or("llama3"),
                self.api_key.clone(),
                timeout,
            )?)),
            "openai" => {
                let url = self.model_url.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("ASK_MODEL_URL is required when ASK_MODEL_PROVIDER=openai")
                })?;
                let model = self.model.as_deref().ok_or_else(|| {
                    anyhow::anyhow!("ASK_MODEL is required when ASK_MODEL_PROVIDER=openai")
                })?;
                Ok(Arc::new(HttpModel::new(
                    Api::OpenAi,
                    url,
                    model,
                    self.api_key.clone(),
                    timeout,
                )?))
            }
            other => {
                anyhow::bail!("unknown ASK_MODEL_PROVIDER {other:?}; use ollama, openai or none")
            }
        }
    }
}

pub struct AskGrpc {
    query: QueryServiceClient<Channel>,
    key: InternalKey,
    model: Arc<dyn Model>,
    grpc_timeout: Duration,
}

impl AskGrpc {
    pub fn new(
        query: QueryServiceClient<Channel>,
        key: InternalKey,
        model: Arc<dyn Model>,
        grpc_timeout_ms: u64,
    ) -> Self {
        Self {
            query,
            key,
            model,
            grpc_timeout: Duration::from_millis(grpc_timeout_ms.max(1)),
        }
    }

    /// A request to the query service, signed for the same caller, so it
    /// sees exactly the tables and masks the caller would.
    #[allow(clippy::result_large_err)]
    fn to_query<T>(&self, message: T, ctx: &AuthContext) -> Result<Request<T>, Status> {
        let mut request = Request::new(message);
        request.set_timeout(self.grpc_timeout);
        self.key.attach(request, ctx, QUERY_AUDIENCE)
    }

    /// Asks the model for SQL and checks it against the caller's tables.
    async fn write_sql(&self, ctx: &AuthContext, question: &str) -> Result<String, Status> {
        let described = self
            .query
            .clone()
            .describe_sql_tables(self.to_query(qpb::DescribeSqlTablesRequest {}, ctx)?)
            .await?
            .into_inner();
        let mut policy = Policy::new(described.max_rows);
        for table in &described.tables {
            policy.allow_table(&table.name, table.columns.iter().map(|c| c.name.as_str()));
        }
        let today = chrono::Utc::now().date_naive();
        let (system, user) = prompt::build(&described.tables, described.max_rows, question, today);
        // The model wait is the ask service's scaling signal: copies are added
        // when questions queue on a slow model, not when CPU is busy.
        let waited = std::time::Instant::now();
        metrics::gauge!("cdq_ask_model_inflight").increment(1.0);
        let reply = self.model.complete(&system, &user).await;
        metrics::gauge!("cdq_ask_model_inflight").decrement(1.0);
        metrics::histogram!("cdq_ask_model_wait_seconds", "outcome" => if reply.is_ok() { "ok" } else { "error" })
            .record(waited.elapsed().as_secs_f64());
        let reply = reply.map_err(|e| {
            tracing::warn!(error = %e, model = %self.model.label(), "model call failed");
            match e {
                ModelError::Disabled => Status::unavailable(
                    "questions need a model; set ASK_MODEL_PROVIDER (SQL and /v1/query still work)",
                ),
                _ => Status::unavailable("the model did not answer; /v1/query still works"),
            }
        })?;
        let sql = prompt::extract_sql(&reply);
        if sql.eq_ignore_ascii_case("refuse") {
            let refusal = Refusal {
                reason: cdq_sqlguard::Reason::NotSelect,
                message: "The question asks for something other than reading the data".into(),
            };
            return Err(refused(&refusal, "", &self.model.label()));
        }
        match cdq_sqlguard::check(&sql, &policy) {
            Ok(checked) => Ok(checked.sql),
            Err(refusal) => Err(refused(&refusal, &sql, &self.model.label())),
        }
    }
}

/// A refusal as a status: `FAILED_PRECONDITION`, with the reason code in the
/// `cdq-refusal` metadata and an [`pb::AskRefusal`] in the details, so the
/// gateway can audit what was refused without showing it to the caller.
fn refused(refusal: &Refusal, sql: &str, model: &str) -> Status {
    let details = pb::AskRefusal {
        reason: refusal.reason.code().to_string(),
        sql: sql.chars().take(MAX_SQL_CHARS).collect(),
        model: model.to_string(),
    };
    let mut status = Status::with_details(
        Code::FailedPrecondition,
        refusal.message.clone(),
        details.encode_to_vec().into(),
    );
    if let Ok(code) = refusal.reason.code().parse() {
        status
            .metadata_mut()
            .insert(cdq_sqlguard::REFUSAL_METADATA, code);
    }
    status
}

/// Reads a refusal back from a query service status.
fn refusal_from(status: &Status) -> Option<Refusal> {
    if status.code() != Code::FailedPrecondition {
        return None;
    }
    let code = status
        .metadata()
        .get(cdq_sqlguard::REFUSAL_METADATA)?
        .to_str()
        .ok()?;
    Some(Refusal {
        reason: Reason::from_code(code)?,
        message: status.message().to_string(),
    })
}

#[tonic::async_trait]
impl AskService for AskGrpc {
    async fn ask(
        &self,
        request: Request<pb::AskRequest>,
    ) -> Result<Response<pb::AskResponse>, Status> {
        let ctx = caller(&request)?;
        ctx.require(Scope::Read)?;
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
        let (sql, model) = match (r.question, r.sql) {
            (Some(question), None) => {
                let question = prompt::clean_question(&question).ok_or_else(|| {
                    Status::invalid_argument(format!(
                        "question must be 1 to {} characters",
                        prompt::MAX_QUESTION_CHARS
                    ))
                })?;
                (self.write_sql(&ctx, &question).await?, self.model.label())
            }
            (None, Some(sql)) => {
                if sql.trim().is_empty() || sql.chars().count() > MAX_SQL_CHARS {
                    return Err(Status::invalid_argument(format!(
                        "sql must be 1 to {MAX_SQL_CHARS} characters"
                    )));
                }
                (sql, String::new())
            }
            _ => {
                return Err(Status::invalid_argument(
                    "send exactly one of question or sql",
                ));
            }
        };

        let run = qpb::RunSqlRequest {
            sql: sql.clone(),
            limit: r.limit,
            offset: r.offset,
        };
        let answer = match self.query.clone().run_sql(self.to_query(run, &ctx)?).await {
            Ok(answer) => answer.into_inner(),
            Err(status) => {
                return Err(match refusal_from(&status) {
                    Some(refusal) => refused(&refusal, &sql, &model),
                    None => status,
                });
            }
        };
        tracing::info!(
            tenant = %ctx.tenant_id,
            total = answer.total_rows,
            from_model = !model.is_empty(),
            "question answered"
        );
        Ok(Response::new(pb::AskResponse {
            sql: answer.sql,
            columns: answer.columns,
            rows_json: answer.rows_json,
            total_rows: answer.total_rows,
            capped: answer.capped,
            masked_columns: answer.masked_columns,
            tables: answer.tables,
            model,
        }))
    }
}

/// Opens a lazy channel to the query service, spread over every copy of it
/// (see [`cdq_common::grpc`]).
pub fn query_client(url: &str, timeout_ms: u64) -> anyhow::Result<QueryServiceClient<Channel>> {
    let channel = cdq_common::grpc::client_channel(url, timeout_ms.max(1))?;
    Ok(QueryServiceClient::new(channel))
}

/// Serves gRPC on `listener` until `shutdown` resolves, with the model the
/// settings describe.
pub async fn serve(
    settings: Settings,
    key: InternalKey,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let model = settings.build_model()?;
    serve_with_model(settings, model, key, listener, shutdown).await
}

/// Serves gRPC with a given model. Tests pass a scripted one.
pub async fn serve_with_model(
    settings: Settings,
    model: Arc<dyn Model>,
    key: InternalKey,
    listener: tokio::net::TcpListener,
    shutdown: impl Future<Output = ()> + Send + 'static,
) -> anyhow::Result<()> {
    let query = query_client(&settings.query_url, settings.grpc_timeout_ms)?;
    let service = AskGrpc::new(query, key.clone(), model, settings.grpc_timeout_ms);
    let incoming = tokio_stream::wrappers::TcpListenerStream::new(listener);
    tonic::transport::Server::builder()
        .trace_fn(cdq_common::telemetry::grpc_span)
        .add_service(AskServiceServer::with_interceptor(
            service,
            key.interceptor(AUDIENCE),
        ))
        .serve_with_incoming_shutdown(incoming, shutdown)
        .await?;
    Ok(())
}

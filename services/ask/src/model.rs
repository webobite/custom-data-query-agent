//! The model that writes SQL. It is pluggable: a local Ollama server, any
//! server with an OpenAI-compatible chat completions API (hosted or local),
//! or none at all, which leaves only the SQL path of `/v1/ask` working.
//!
//! The model is never trusted. It sees the schema and the question, never
//! credentials, other tenants' tables or any data beyond a few short
//! category values, and everything it writes goes through the SQL guard.

use std::time::Duration;

use serde_json::{Value as Json, json};

/// The largest reply read from a model, in bytes.
const MAX_REPLY_BYTES: usize = 256 * 1024;

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    /// Questions are switched off (`ASK_MODEL_PROVIDER=none`).
    #[error("no model is configured")]
    Disabled,
    /// The model could not be reached, timed out or answered with an error.
    #[error("the model is not reachable: {0}")]
    Unreachable(String),
    /// The model answered with something that is not a chat reply.
    #[error("the model's reply could not be read: {0}")]
    BadReply(String),
}

/// Anything that can turn a prompt into text.
#[async_trait::async_trait]
pub trait Model: Send + Sync {
    /// A short label for logs and audit records, such as `ollama/llama3`.
    fn label(&self) -> String;
    /// Sends the system and user messages and returns the reply text.
    async fn complete(&self, system: &str, user: &str) -> Result<String, ModelError>;
}

/// `ASK_MODEL_PROVIDER=none`.
pub struct NoModel;

#[async_trait::async_trait]
impl Model for NoModel {
    fn label(&self) -> String {
        "none".into()
    }
    async fn complete(&self, _: &str, _: &str) -> Result<String, ModelError> {
        Err(ModelError::Disabled)
    }
}

/// How to talk to the model server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Api {
    /// Ollama's `/api/chat`.
    Ollama,
    /// `/chat/completions`, as OpenAI-compatible servers serve it.
    OpenAi,
}

/// A model behind an HTTP API.
pub struct HttpModel {
    api: Api,
    base: url::Url,
    model: String,
    api_key: Option<String>,
    client: reqwest::Client,
}

impl HttpModel {
    pub fn new(
        api: Api,
        base: &str,
        model: &str,
        api_key: Option<String>,
        timeout: Duration,
    ) -> anyhow::Result<Self> {
        let mut base = url::Url::parse(base)?;
        anyhow::ensure!(
            matches!(base.scheme(), "http" | "https"),
            "ASK_MODEL_URL must be an http or https URL"
        );
        anyhow::ensure!(
            base.username().is_empty() && base.password().is_none(),
            "ASK_MODEL_URL must not hold credentials; use ASK_MODEL_API_KEY"
        );
        anyhow::ensure!(!model.trim().is_empty(), "ASK_MODEL must not be empty");
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .connect_timeout(Duration::from_secs(5))
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self {
            api,
            base,
            model: model.trim().to_string(),
            api_key,
            client,
        })
    }
}

#[async_trait::async_trait]
impl Model for HttpModel {
    fn label(&self) -> String {
        let api = match self.api {
            Api::Ollama => "ollama",
            Api::OpenAi => "openai-compatible",
        };
        format!("{api}/{}", self.model)
    }

    async fn complete(&self, system: &str, user: &str) -> Result<String, ModelError> {
        let messages = json!([
            {"role": "system", "content": system},
            {"role": "user", "content": user},
        ]);
        let (path, body) = match self.api {
            Api::Ollama => (
                "api/chat",
                json!({
                    "model": self.model,
                    "messages": messages,
                    "stream": false,
                    "options": {"temperature": 0},
                }),
            ),
            Api::OpenAi => (
                "chat/completions",
                json!({
                    "model": self.model,
                    "messages": messages,
                    "temperature": 0,
                }),
            ),
        };
        let url = self
            .base
            .join(path)
            .map_err(|e| ModelError::Unreachable(e.to_string()))?;
        let mut request = self.client.post(url).json(&body);
        if let Some(key) = &self.api_key {
            request = request.bearer_auth(key);
        }
        let response = request
            .send()
            .await
            .map_err(|e| ModelError::Unreachable(without_url(&e)))?;
        let status = response.status();
        if !status.is_success() {
            return Err(ModelError::Unreachable(format!("HTTP {}", status.as_u16())));
        }
        if response
            .content_length()
            .is_some_and(|n| n > MAX_REPLY_BYTES as u64)
        {
            return Err(ModelError::BadReply("reply too large".into()));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| ModelError::Unreachable(without_url(&e)))?;
        if bytes.len() > MAX_REPLY_BYTES {
            return Err(ModelError::BadReply("reply too large".into()));
        }
        let reply: Json =
            serde_json::from_slice(&bytes).map_err(|e| ModelError::BadReply(e.to_string()))?;
        let text = match self.api {
            Api::Ollama => reply.pointer("/message/content"),
            Api::OpenAi => reply.pointer("/choices/0/message/content"),
        };
        text.and_then(Json::as_str)
            .map(String::from)
            .ok_or_else(|| ModelError::BadReply("no message content".into()))
    }
}

/// reqwest errors can carry the URL, which may hold an internal host name.
fn without_url(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timed out".into()
    } else if e.is_connect() {
        "could not connect".into()
    } else {
        "request failed".into()
    }
}

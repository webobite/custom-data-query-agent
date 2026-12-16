//! The agents' only way to read or start anything: the gateway's HTTP API,
//! with an API key scoped to one tenant and the `read` and `repair` scopes.
//!
//! The key cannot run pipelines, approve fixes or read secrets, and the
//! service refuses to start with a key that has `admin` or `run`. Every call
//! is named (as `METHOD path`) in the evidence ledger entry it backs.

use std::time::Duration;

use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;

use crate::logic::{BatchInfo, ConfigChange, PipelineInfo, RunInfo, Sample};

#[derive(Debug, thiserror::Error)]
pub enum ToolError {
    #[error("not found")]
    NotFound,
    /// The gateway refused the call (a 4xx other than 404).
    #[error("the gateway refused the call: {0}")]
    Refused(String),
    /// The gateway or a service behind it could not answer; worth retrying.
    #[error("the gateway is not reachable: {0}")]
    Unavailable(String),
}

/// Who the agents' key belongs to.
#[derive(Debug, Clone, Deserialize, PartialEq)]
pub struct WhoAmI {
    pub tenant: String,
    pub subject: String,
    pub scopes: Vec<String>,
}

impl WhoAmI {
    /// Checks the key is fit for the agents: `read` and `repair`, and
    /// nothing that could run pipelines or approve fixes.
    pub fn check(&self) -> Result<(), String> {
        for needed in ["read", "repair"] {
            if !self.scopes.iter().any(|s| s == needed) {
                return Err(format!(
                    "AGENTS_API_KEY needs the {needed} scope; create it with \
                     `cdq-gateway keys create --scopes read,repair`"
                ));
            }
        }
        for banned in ["admin", "run"] {
            if self.scopes.iter().any(|s| s == banned) {
                return Err(format!(
                    "AGENTS_API_KEY must not have the {banned} scope: the agents may only \
                     read and start trials; create a key with --scopes read,repair"
                ));
            }
        }
        Ok(())
    }
}

/// What the agents may do through the gateway.
#[async_trait::async_trait]
pub trait Tools: Send + Sync + 'static {
    async fn whoami(&self) -> Result<WhoAmI, ToolError>;
    async fn run(&self, run_id: &str) -> Result<RunInfo, ToolError>;
    async fn pipeline(&self, pipeline_id: &str) -> Result<PipelineInfo, ToolError>;
    /// The batch's check results; `None` when the run never reached checks.
    async fn checks(&self, run_id: &str) -> Result<Option<BatchInfo>, ToolError>;
    /// The newest committed run of the pipeline that is not a trial.
    async fn last_good_run(&self, pipeline_id: &str) -> Result<Option<RunInfo>, ToolError>;
    /// A few rejected rows of a run, as quoted evidence.
    async fn samples(&self, table: &str, run_id: &str) -> Result<Vec<Sample>, ToolError>;
    /// Starts a trial of `change` for `base_run_id` on a copy of the table.
    async fn start_trial(
        &self,
        pipeline_id: &str,
        base_run_id: &str,
        change: &ConfigChange,
    ) -> Result<RunInfo, ToolError>;
}

/// The label a call carries in the ledger.
pub fn label(method: &str, path: &str) -> String {
    format!("{method} {path}")
}

/// The gateway over HTTP.
pub struct GatewayTools {
    base: url::Url,
    key: String,
    client: reqwest::Client,
}

impl GatewayTools {
    pub fn new(base: &str, key: String, timeout: Duration) -> anyhow::Result<Self> {
        let mut base = url::Url::parse(base)?;
        anyhow::ensure!(
            matches!(base.scheme(), "http" | "https"),
            "GATEWAY_URL must be an http or https URL"
        );
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let client = reqwest::Client::builder()
            .timeout(timeout)
            .redirect(reqwest::redirect::Policy::none())
            .build()?;
        Ok(Self { base, key, client })
    }

    fn url(&self, path: &str) -> Result<url::Url, ToolError> {
        self.base
            .join(path.trim_start_matches('/'))
            .map_err(|e| ToolError::Refused(e.to_string()))
    }

    async fn send<T: DeserializeOwned>(
        &self,
        request: reqwest::RequestBuilder,
    ) -> Result<T, ToolError> {
        let response = request
            .header("X-API-Key", &self.key)
            .send()
            .await
            .map_err(|e| ToolError::Unavailable(e.to_string()))?;
        let status = response.status();
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ToolError::NotFound);
        }
        let body = response
            .bytes()
            .await
            .map_err(|e| ToolError::Unavailable(e.to_string()))?;
        if status.is_server_error() || status == reqwest::StatusCode::TOO_MANY_REQUESTS {
            return Err(ToolError::Unavailable(format!("HTTP {status}")));
        }
        if !status.is_success() {
            let detail = serde_json::from_slice::<serde_json::Value>(&body)
                .ok()
                .and_then(|v| v.get("detail").and_then(|d| d.as_str()).map(str::to_string))
                .unwrap_or_default();
            return Err(ToolError::Refused(format!(
                "HTTP {status} {}",
                crate::logic::short(&detail, 300)
            )));
        }
        serde_json::from_slice(&body).map_err(|e| ToolError::Unavailable(e.to_string()))
    }

    async fn get<T: DeserializeOwned>(&self, path: &str) -> Result<T, ToolError> {
        let url = self.url(path)?;
        self.send(self.client.get(url)).await
    }
}

#[derive(Deserialize)]
struct Runs {
    runs: Vec<RunInfo>,
}

#[derive(Deserialize)]
struct Rejects {
    rejects: Vec<Sample>,
}

#[async_trait::async_trait]
impl Tools for GatewayTools {
    async fn whoami(&self) -> Result<WhoAmI, ToolError> {
        self.get("v1/whoami").await
    }

    async fn run(&self, run_id: &str) -> Result<RunInfo, ToolError> {
        self.get(&format!("v1/runs/{run_id}")).await
    }

    async fn pipeline(&self, pipeline_id: &str) -> Result<PipelineInfo, ToolError> {
        self.get(&format!("v1/pipelines/{pipeline_id}")).await
    }

    async fn checks(&self, run_id: &str) -> Result<Option<BatchInfo>, ToolError> {
        match self.get(&format!("v1/runs/{run_id}/checks")).await {
            Ok(b) => Ok(Some(b)),
            Err(ToolError::NotFound) => Ok(None),
            Err(e) => Err(e),
        }
    }

    async fn last_good_run(&self, pipeline_id: &str) -> Result<Option<RunInfo>, ToolError> {
        let runs: Runs = self
            .get(&format!(
                "v1/runs?pipeline_id={pipeline_id}&status=committed&limit=50"
            ))
            .await?;
        Ok(runs.runs.into_iter().find(|r| r.kind != "trial"))
    }

    async fn samples(&self, table: &str, run_id: &str) -> Result<Vec<Sample>, ToolError> {
        let rejects: Rejects = self
            .get(&format!(
                "v1/tables/{table}/rejects?run_id={run_id}&limit=5"
            ))
            .await?;
        Ok(rejects.rejects)
    }

    async fn start_trial(
        &self,
        pipeline_id: &str,
        base_run_id: &str,
        change: &ConfigChange,
    ) -> Result<RunInfo, ToolError> {
        let url = self.url(&format!("v1/pipelines/{pipeline_id}/trials"))?;
        self.send(
            self.client
                .post(url)
                .json(&json!({ "base_run_id": base_run_id, "change": change })),
        )
        .await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_with_too_much_power_are_refused() {
        let who = |scopes: &[&str]| WhoAmI {
            tenant: "t".into(),
            subject: "agents".into(),
            scopes: scopes.iter().map(|s| s.to_string()).collect(),
        };
        assert!(who(&["read", "repair"]).check().is_ok());
        assert!(who(&["read"]).check().is_err());
        assert!(who(&["read", "repair", "admin"]).check().is_err());
        assert!(who(&["read", "repair", "run"]).check().is_err());
    }
}

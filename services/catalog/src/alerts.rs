//! Alerts: raised for failed runs, dead letters, high reject rates and
//! failed rollbacks; stored in `alerts`; sent to `ALERT_WEBHOOK_URL` when it
//! is set.
//!
//! An alert is written in the same transaction as the change that caused
//! it, so a repeated event never raises it twice and a crash never loses
//! it. The sender delivers each alert at least once.

use std::time::Duration;

use chrono::{DateTime, Utc};
use sqlx::{PgPool, Postgres, Row, Transaction};
use tokio::sync::watch;
use uuid::Uuid;

/// Alert kinds.
pub mod kinds {
    pub const RUN_FAILED: &str = "run_failed";
    pub const DEAD_LETTER: &str = "dead_letter";
    pub const HIGH_REJECT_RATE: &str = "high_reject_rate";
    pub const ROLLBACK_FAILED: &str = "rollback_failed";
}

/// Most tries for one alert before the sender stops.
const MAX_SEND_ATTEMPTS: i32 = 10;

/// Records an alert inside `tx`. A second alert of the same kind for the
/// same run is ignored.
pub async fn raise(
    tx: &mut Transaction<'_, Postgres>,
    tenant_id: &str,
    kind: &str,
    message: &str,
    run_id: Option<Uuid>,
    pipeline_id: Option<Uuid>,
) -> sqlx::Result<()> {
    let inserted = sqlx::query(
        "INSERT INTO alerts (id, tenant_id, kind, message, run_id, pipeline_id) \
         VALUES ($1, $2, $3, $4, $5, $6) ON CONFLICT (kind, run_id) DO NOTHING",
    )
    .bind(Uuid::now_v7())
    .bind(tenant_id)
    .bind(kind)
    .bind(message.chars().take(1000).collect::<String>())
    .bind(run_id)
    .bind(pipeline_id)
    .execute(&mut **tx)
    .await?
    .rows_affected();
    if inserted > 0 {
        metrics::counter!("cdq_alerts_total", "kind" => kind.to_string()).increment(1);
        tracing::warn!(%tenant_id, kind, run_id = ?run_id, "alert raised");
    }
    Ok(())
}

/// Where and how alerts are sent.
#[derive(Clone)]
pub struct WebhookSettings {
    /// `ALERT_WEBHOOK_URL`. Treated as a secret: it is never logged.
    pub url: String,
    /// `ALERT_WEBHOOK_TOKEN`, sent as a bearer token when set.
    pub token: Option<String>,
}

impl std::fmt::Debug for WebhookSettings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WebhookSettings")
            .field("url", &"<hidden>")
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .finish()
    }
}

impl WebhookSettings {
    pub fn from_env() -> anyhow::Result<Option<Self>> {
        let Some(url) = cdq_common::config::env_opt("ALERT_WEBHOOK_URL") else {
            return Ok(None);
        };
        let parsed = url::Url::parse(&url)
            .map_err(|_| anyhow::anyhow!("ALERT_WEBHOOK_URL is not a valid URL"))?;
        anyhow::ensure!(
            matches!(parsed.scheme(), "https" | "http"),
            "ALERT_WEBHOOK_URL must be an http or https URL"
        );
        Ok(Some(Self {
            url,
            token: cdq_common::config::env_opt("ALERT_WEBHOOK_TOKEN"),
        }))
    }
}

/// The JSON body each alert is sent as.
#[derive(Debug, serde::Serialize, PartialEq)]
pub struct AlertBody {
    pub id: String,
    pub tenant_id: String,
    pub kind: String,
    pub message: String,
    pub run_id: Option<String>,
    pub pipeline_id: Option<String>,
    pub created_at: String,
    /// A short line for chat tools (Slack and Discord read `text`).
    pub text: String,
}

/// Sends unsent alerts every few seconds until `shutdown` flips.
pub async fn run_sender(
    pool: PgPool,
    settings: WebhookSettings,
    mut shutdown: watch::Receiver<bool>,
) {
    let client = match reqwest::Client::builder()
        .timeout(Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(c) => c,
        Err(err) => {
            tracing::error!(error = %err, "could not build the alert webhook client");
            return;
        }
    };
    tracing::info!("alert webhook sender started");
    loop {
        match send_batch(&pool, &client, &settings).await {
            Ok(n) if n > 0 => tracing::info!(sent = n, "alerts sent"),
            Ok(_) => {}
            Err(err) => tracing::warn!(error = %format!("{err:#}"), "alert sending failed"),
        }
        tokio::select! {
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
            _ = shutdown.changed() => break,
        }
    }
}

/// Sends up to 20 due alerts; returns how many the webhook took.
pub async fn send_batch(
    pool: &PgPool,
    client: &reqwest::Client,
    settings: &WebhookSettings,
) -> anyhow::Result<usize> {
    let mut tx = pool.begin().await?;
    // Waits grow with each failed try; SKIP LOCKED lets several catalog
    // copies share the work.
    let rows = sqlx::query(
        "SELECT id, tenant_id, kind, message, run_id, pipeline_id, created_at FROM alerts \
         WHERE sent_at IS NULL AND attempts < $1 \
         AND created_at <= now() - make_interval(secs => LEAST(power(2, attempts) - 1, 3600)) \
         ORDER BY created_at LIMIT 20 FOR UPDATE SKIP LOCKED",
    )
    .bind(MAX_SEND_ATTEMPTS)
    .fetch_all(&mut *tx)
    .await?;
    let mut sent = 0;
    for row in rows {
        let id: Uuid = row.try_get("id")?;
        let run_id: Option<Uuid> = row.try_get("run_id")?;
        let pipeline_id: Option<Uuid> = row.try_get("pipeline_id")?;
        let created: DateTime<Utc> = row.try_get("created_at")?;
        let kind: String = row.try_get("kind")?;
        let message: String = row.try_get("message")?;
        let tenant_id: String = row.try_get("tenant_id")?;
        let body = AlertBody {
            id: id.to_string(),
            text: format!("[cdq {tenant_id}] {kind}: {message}"),
            tenant_id,
            kind,
            message,
            run_id: run_id.map(|r| r.to_string()),
            pipeline_id: pipeline_id.map(|p| p.to_string()),
            created_at: created.to_rfc3339(),
        };
        let mut request = client
            .post(&settings.url)
            .header("Idempotency-Key", body.id.clone())
            .json(&body);
        if let Some(token) = &settings.token {
            request = request.bearer_auth(token);
        }
        let outcome = match request.send().await {
            Ok(resp) if resp.status().is_success() => Ok(()),
            Ok(resp) => Err(format!("webhook answered {}", resp.status().as_u16())),
            // reqwest errors can carry the URL; keep only the kind.
            Err(err) if err.is_timeout() => Err("webhook timed out".to_string()),
            Err(err) if err.is_connect() => Err("could not connect to the webhook".to_string()),
            Err(_) => Err("webhook request failed".to_string()),
        };
        match outcome {
            Ok(()) => {
                sqlx::query(
                    "UPDATE alerts SET sent_at = now(), attempts = attempts + 1 WHERE id = $1",
                )
                .bind(id)
                .execute(&mut *tx)
                .await?;
                metrics::counter!("cdq_alerts_sent_total").increment(1);
                sent += 1;
            }
            Err(reason) => {
                sqlx::query(
                    "UPDATE alerts SET attempts = attempts + 1, last_error = $2 WHERE id = $1",
                )
                .bind(id)
                .bind(&reason)
                .execute(&mut *tx)
                .await?;
                metrics::counter!("cdq_alerts_send_failures_total").increment(1);
                tracing::warn!(alert_id = %id, %reason, "alert not sent; will try again");
            }
        }
    }
    tx.commit().await?;
    Ok(sent)
}

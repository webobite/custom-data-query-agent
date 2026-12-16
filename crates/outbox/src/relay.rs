//! Sends outbox rows to NATS JetStream.

use std::time::Duration;

use async_nats::HeaderMap;
use async_nats::jetstream;
use sqlx::PgPool;
use sqlx::Row;
use tokio::sync::watch;
use uuid::Uuid;

/// How the relay polls and batches.
#[derive(Debug, Clone)]
pub struct RelaySettings {
    pub batch_size: i64,
    pub poll_interval: Duration,
    pub max_backoff: Duration,
}

impl Default for RelaySettings {
    fn default() -> Self {
        Self {
            batch_size: 100,
            poll_interval: Duration::from_millis(250),
            max_backoff: Duration::from_secs(30),
        }
    }
}

/// Publishes unsent outbox rows. Several copies can run at once: each one
/// locks the rows it is sending with `FOR UPDATE SKIP LOCKED`.
#[derive(Clone)]
pub struct Relay {
    pool: PgPool,
    js: jetstream::Context,
    settings: RelaySettings,
}

impl Relay {
    pub fn new(pool: PgPool, js: jetstream::Context, settings: RelaySettings) -> Self {
        Self { pool, js, settings }
    }

    /// Sends one batch. Returns how many rows were sent.
    pub async fn send_batch(&self) -> anyhow::Result<usize> {
        let mut tx = self.pool.begin().await?;
        let rows = sqlx::query(
            "SELECT id, subject, payload, trace_id FROM outbox \
             WHERE published_at IS NULL ORDER BY created_at, id \
             LIMIT $1 FOR UPDATE SKIP LOCKED",
        )
        .bind(self.settings.batch_size)
        .fetch_all(&mut *tx)
        .await?;

        let mut sent = 0;
        for row in rows {
            let id: Uuid = row.try_get("id")?;
            let subject: String = row.try_get("subject")?;
            let payload: Vec<u8> = row.try_get("payload")?;
            let trace_id: Option<String> = row.try_get("trace_id")?;

            let mut headers = HeaderMap::new();
            headers.insert(async_nats::header::NATS_MESSAGE_ID, id.to_string().as_str());
            if let Some(trace) = &trace_id {
                headers.insert("Cdq-Trace-Id", trace.as_str());
                headers.insert(
                    "traceparent",
                    cdq_common::telemetry::traceparent_for(trace, &id).as_str(),
                );
            }
            let result = async {
                let ack = self
                    .js
                    .publish_with_headers(subject.clone(), headers, payload.into())
                    .await?
                    .await?;
                anyhow::Ok(ack)
            }
            .await;
            match result {
                Ok(ack) => {
                    if ack.duplicate {
                        tracing::info!(event_id = %id, subject, "event was already on the bus");
                    }
                    sqlx::query("UPDATE outbox SET published_at = now(), attempts = attempts + 1, last_error = NULL WHERE id = $1")
                        .bind(id)
                        .execute(&mut *tx)
                        .await?;
                    sent += 1;
                    metrics::counter!("cdq_outbox_published_total").increment(1);
                }
                Err(err) => {
                    metrics::counter!("cdq_outbox_publish_failures_total").increment(1);
                    // Keep the rows sent so far, record the failure and stop
                    // this batch; the next poll tries again.
                    sqlx::query(
                        "UPDATE outbox SET attempts = attempts + 1, last_error = $2 WHERE id = $1",
                    )
                    .bind(id)
                    .bind(truncate(&err.to_string(), 500))
                    .execute(&mut *tx)
                    .await?;
                    tx.commit().await?;
                    return Err(err.context(format!("publishing event {id} failed")));
                }
            }
        }
        tx.commit().await?;
        Ok(sent)
    }

    /// Unsent rows and the age of the oldest, for the backlog gauges.
    async fn record_backlog(&self) {
        let row: Result<(i64, Option<f64>), _> = sqlx::query_as(
            "SELECT count(*), EXTRACT(EPOCH FROM now() - min(created_at))::float8 \
             FROM outbox WHERE published_at IS NULL",
        )
        .fetch_one(&self.pool)
        .await;
        if let Ok((count, age)) = row {
            metrics::gauge!("cdq_outbox_backlog").set(count as f64);
            metrics::gauge!("cdq_outbox_oldest_unsent_seconds").set(age.unwrap_or(0.0));
        }
    }

    /// Runs until `shutdown` changes to `true`.
    pub async fn run(self, mut shutdown: watch::Receiver<bool>) {
        let mut backoff = self.settings.poll_interval;
        let mut last_backlog = std::time::Instant::now() - Duration::from_secs(60);
        loop {
            if last_backlog.elapsed() >= Duration::from_secs(15) {
                self.record_backlog().await;
                last_backlog = std::time::Instant::now();
            }
            let wait = match self.send_batch().await {
                Ok(n) if n as i64 >= self.settings.batch_size => Duration::ZERO,
                Ok(_) => {
                    backoff = self.settings.poll_interval;
                    self.settings.poll_interval
                }
                Err(err) => {
                    tracing::warn!(error = %format!("{err:#}"), "outbox relay will retry");
                    backoff = (backoff * 2).min(self.settings.max_backoff);
                    backoff
                }
            };
            tokio::select! {
                _ = shutdown.changed() => {
                    if *shutdown.borrow() { break; }
                }
                () = tokio::time::sleep(wait) => {}
            }
        }
        tracing::info!("outbox relay stopped");
    }
}

fn truncate(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

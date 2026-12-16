//! Reading events from JetStream, one at a time, with at-least-once delivery.
//!
//! Every pipeline service runs one or more [`run_consumer`] loops. Each loop
//! owns a durable pull consumer, so a restarted service picks up where it
//! stopped. A message is acknowledged only after the handler returns `Ok`,
//! which means the handler's work and its outbox event are already committed.
//! If the service stops before that, JetStream delivers the message again
//! after `ack_wait`; handlers make that safe with [`crate::try_mark_processed`]
//! and deterministic ids (see [`event_id_for`]).
//!
//! When a handler keeps failing, the message is retried with growing delays
//! up to `max_deliver` times. On the last try the handler's
//! [`Handler::give_up`] runs, so the run is marked failed instead of hanging.

use std::sync::Arc;
use std::time::Duration;

use async_nats::jetstream::{self, AckKind, consumer};
use futures::StreamExt;
use tokio::sync::watch;
use uuid::Uuid;

/// What one consumer reads.
#[derive(Debug, Clone)]
pub struct ConsumerSettings {
    /// The stream, for example [`crate::nats::BATCHES_STREAM`].
    pub stream: String,
    /// Durable consumer name, unique per service and purpose.
    pub durable: String,
    /// Subject filter, for example `batch.staged.>`.
    pub filter: String,
    /// How long JetStream waits for an acknowledgement before delivering the
    /// message again. While a handler works, the loop tells JetStream it is
    /// still busy, so long batches are not delivered twice.
    pub ack_wait: Duration,
    /// Most deliveries before [`Handler::give_up`] runs.
    pub max_deliver: i64,
}

impl ConsumerSettings {
    /// Reads `EVENT_ACK_WAIT_SECS` (default 30) and `EVENT_MAX_DELIVER`
    /// (default 8).
    pub fn from_env(stream: &str, durable: &str, filter: &str) -> anyhow::Result<Self> {
        let ack_wait: u64 = cdq_common::config::env_parse("EVENT_ACK_WAIT_SECS", 30)?;
        let max_deliver: i64 = cdq_common::config::env_parse("EVENT_MAX_DELIVER", 8)?;
        anyhow::ensure!(ack_wait >= 1, "EVENT_ACK_WAIT_SECS must be at least 1");
        anyhow::ensure!(max_deliver >= 2, "EVENT_MAX_DELIVER must be at least 2");
        Ok(Self {
            stream: stream.to_string(),
            durable: durable.to_string(),
            filter: filter.to_string(),
            ack_wait: Duration::from_secs(ack_wait),
            max_deliver,
        })
    }
}

/// A message handed to a handler.
#[derive(Debug, Clone)]
pub struct Delivery {
    pub subject: String,
    pub payload: bytes::Bytes,
    /// 1 on the first delivery.
    pub attempt: i64,
}

/// What a service does with one message.
#[async_trait::async_trait]
pub trait Handler: Send + Sync + 'static {
    /// Handles the message. Return `Ok` once the work is committed (or was
    /// already done); return `Err` to have the message delivered again later.
    async fn handle(&self, delivery: &Delivery) -> anyhow::Result<()>;

    /// Runs instead of another retry once the message has failed
    /// `max_deliver - 1` times. Usually records the run as failed. The message
    /// is acknowledged when this returns `Ok`.
    async fn give_up(&self, delivery: &Delivery, error: &anyhow::Error) -> anyhow::Result<()>;
}

/// Delay before delivering a failed message again: 1s, 2s, 4s ... up to 60s.
pub fn retry_delay(attempt: i64) -> Duration {
    let exp = u32::try_from(attempt.clamp(1, 7) - 1).unwrap_or(0);
    Duration::from_secs(2u64.pow(exp).min(60))
}

/// A stable event id for `stage` of `run_id`, so a stage that runs twice
/// produces the same outbox row id and the same `Nats-Msg-Id`, and the
/// repeat is dropped.
pub fn event_id_for(run_id: &str, stage: &str) -> Uuid {
    Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("cdq:{run_id}:{stage}").as_bytes(),
    )
}

/// Creates the durable consumer if it is missing.
pub async fn ensure_consumer(
    js: &jetstream::Context,
    settings: &ConsumerSettings,
) -> anyhow::Result<consumer::PullConsumer> {
    let stream = js.get_stream(&settings.stream).await?;
    let consumer = stream
        .get_or_create_consumer(
            &settings.durable,
            consumer::pull::Config {
                durable_name: Some(settings.durable.clone()),
                filter_subject: settings.filter.clone(),
                ack_policy: consumer::AckPolicy::Explicit,
                ack_wait: settings.ack_wait,
                max_deliver: settings.max_deliver,
                deliver_policy: consumer::DeliverPolicy::All,
                ..Default::default()
            },
        )
        .await?;
    Ok(consumer)
}

/// Reads and handles messages until `shutdown` changes to `true`. Errors
/// talking to NATS are logged and retried.
pub async fn run_consumer<H: Handler>(
    js: jetstream::Context,
    settings: ConsumerSettings,
    handler: Arc<H>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut wait = Duration::from_millis(500);
    'outer: loop {
        if *shutdown.borrow() {
            break;
        }
        let consumer = match ensure_consumer(&js, &settings).await {
            Ok(c) => c,
            Err(err) => {
                tracing::warn!(durable = %settings.durable, error = %format!("{err:#}"), "cannot open consumer; retrying");
                tokio::select! {
                    _ = shutdown.changed() => continue,
                    () = tokio::time::sleep(wait) => {}
                }
                wait = (wait * 2).min(Duration::from_secs(30));
                continue;
            }
        };
        wait = Duration::from_millis(500);
        tracing::info!(durable = %settings.durable, filter = %settings.filter, "consumer started");
        loop {
            let batch = consumer
                .fetch()
                .max_messages(1)
                .expires(Duration::from_secs(5))
                .messages();
            let mut messages = tokio::select! {
                _ = shutdown.changed() => continue 'outer,
                b = batch => match b {
                    Ok(m) => m,
                    Err(err) => {
                        tracing::warn!(durable = %settings.durable, error = %err, "fetch failed; reconnecting");
                        tokio::time::sleep(Duration::from_secs(1)).await;
                        continue 'outer;
                    }
                },
            };
            while let Some(next) = messages.next().await {
                match next {
                    Ok(message) => process(&settings, handler.as_ref(), message).await,
                    Err(err) => {
                        tracing::warn!(durable = %settings.durable, error = %err, "receive failed");
                        break;
                    }
                }
            }
        }
    }
    tracing::info!(durable = %settings.durable, "consumer stopped");
}

async fn process<H: Handler>(
    settings: &ConsumerSettings,
    handler: &H,
    message: jetstream::Message,
) {
    let attempt = message.info().map(|i| i.delivered).unwrap_or(1);
    let delivery = Delivery {
        subject: message.subject.to_string(),
        payload: message.payload.clone(),
        attempt,
    };

    // Tell JetStream the message is still being worked on, so a long batch
    // is not handed to another copy of the service.
    let ticker_msg = message.clone();
    let tick = (settings.ack_wait / 3).max(Duration::from_millis(500));
    let ticker = tokio::spawn(async move {
        loop {
            tokio::time::sleep(tick).await;
            let _ = ticker_msg.ack_with(AckKind::Progress).await;
        }
    });
    let result = handler.handle(&delivery).await;
    ticker.abort();

    match result {
        Ok(()) => {
            cdq_common::faults::crash_point(&format!("{}.before_ack", settings.durable));
            if let Err(err) = message.double_ack().await {
                // The work is committed; a repeat delivery will be skipped.
                tracing::warn!(error = %err, "acknowledgement failed");
            }
        }
        Err(err) if attempt + 1 >= settings.max_deliver => {
            tracing::error!(subject = %delivery.subject, attempt, error = %format!("{err:#}"), "giving up on event");
            match handler.give_up(&delivery, &err).await {
                Ok(()) => {
                    let _ = message.double_ack().await;
                }
                Err(give_up_err) => {
                    tracing::error!(error = %format!("{give_up_err:#}"), "could not record the failure; will retry");
                    let _ = message
                        .ack_with(AckKind::Nak(Some(retry_delay(attempt))))
                        .await;
                }
            }
        }
        Err(err) => {
            let delay = retry_delay(attempt);
            tracing::warn!(subject = %delivery.subject, attempt, retry_in = ?delay, error = %format!("{err:#}"), "event failed; will retry");
            let _ = message.ack_with(AckKind::Nak(Some(delay))).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn delays_grow_and_cap() {
        assert_eq!(retry_delay(1), Duration::from_secs(1));
        assert_eq!(retry_delay(2), Duration::from_secs(2));
        assert_eq!(retry_delay(4), Duration::from_secs(8));
        assert_eq!(retry_delay(100), Duration::from_secs(60));
    }

    #[test]
    fn event_ids_are_stable_per_stage() {
        assert_eq!(event_id_for("r1", "staged"), event_id_for("r1", "staged"));
        assert_ne!(event_id_for("r1", "staged"), event_id_for("r1", "passed"));
        assert_ne!(event_id_for("r1", "staged"), event_id_for("r2", "staged"));
    }
}

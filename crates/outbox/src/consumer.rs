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
//! up to `max_deliver` times. Before the last try is used up, the message is
//! copied to the dead-letter stream (`dlq.<consumer>.<subject>`, with the
//! error, consumer and delivery count in headers) and the handler's
//! [`Handler::give_up`] runs, so the run is marked failed instead of hanging.
//! If even that fails on the very last delivery, the message is terminated
//! anyway: it is safe in the dead-letter stream, and the catalog, which
//! records every dead letter, fails the run it was about and raises an alert.
//! Nothing is left stuck waiting for a delivery that will never come.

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
#[derive(Debug, Clone, Default)]
pub struct Delivery {
    pub subject: String,
    pub payload: bytes::Bytes,
    /// 1 on the first delivery.
    pub attempt: i64,
    /// The message's headers (trace ids, dead-letter details).
    pub headers: Vec<(String, String)>,
}

impl Delivery {
    /// The first value of header `name`, compared without case.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Headers on a dead letter.
pub mod dead_letter_headers {
    pub const CONSUMER: &str = "Cdq-Dead-Consumer";
    pub const SUBJECT: &str = "Cdq-Dead-Subject";
    pub const ERROR: &str = "Cdq-Dead-Error";
    pub const DELIVERIES: &str = "Cdq-Dead-Deliveries";
    pub const STREAM_SEQUENCE: &str = "Cdq-Dead-Stream-Sequence";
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
                    Ok(message) => process(&js, &settings, handler.as_ref(), message).await,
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
    js: &jetstream::Context,
    settings: &ConsumerSettings,
    handler: &H,
    message: jetstream::Message,
) {
    let info = message.info().ok();
    let attempt = info.as_ref().map_or(1, |i| i.delivered);
    let stream_sequence = info.as_ref().map_or(0, |i| i.stream_sequence);
    let headers: Vec<(String, String)> = message
        .headers
        .as_ref()
        .map(|h| {
            h.iter()
                .flat_map(|(k, values)| {
                    values
                        .iter()
                        .map(move |v| (k.to_string(), v.as_str().to_string()))
                })
                .collect()
        })
        .unwrap_or_default();
    let delivery = Delivery {
        subject: message.subject.to_string(),
        payload: message.payload.clone(),
        attempt,
        headers,
    };
    let span = cdq_common::telemetry::event_span(
        &settings.durable,
        &delivery.subject,
        attempt,
        delivery.header("traceparent"),
        delivery.header("Cdq-Trace-Id"),
    );
    let _guard = span.enter();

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
    let started = std::time::Instant::now();
    let result = handler.handle(&delivery).await;
    ticker.abort();
    metrics::histogram!("cdq_event_handle_seconds", "consumer" => settings.durable.clone())
        .record(started.elapsed().as_secs_f64());

    match result {
        Ok(()) => {
            count(settings, "ok");
            cdq_common::faults::crash_point(&format!("{}.before_ack", settings.durable));
            if let Err(err) = message.double_ack().await {
                // The work is committed; a repeat delivery will be skipped.
                tracing::warn!(error = %err, "acknowledgement failed");
            }
        }
        Err(err) if attempt + 1 >= settings.max_deliver => {
            let last = attempt >= settings.max_deliver;
            tracing::error!(subject = %delivery.subject, attempt, error = %format!("{err:#}"), "giving up on event");
            // A dead letter that cannot be recorded is not copied again, so
            // the dead-letter stream never feeds itself.
            let dead = if delivery
                .subject
                .starts_with(&format!("{}.", crate::nats::DEAD_LETTER_PREFIX))
            {
                Ok(())
            } else {
                dead_letter(js, settings, &delivery, stream_sequence, &err).await
            };
            if let Err(e) = &dead {
                tracing::error!(error = %format!("{e:#}"), "could not copy the event to the dead-letter stream");
            }
            let given_up = handler.give_up(&delivery, &err).await;
            if let Err(e) = &given_up {
                tracing::error!(error = %format!("{e:#}"), "could not record the failure");
            }
            match (dead.is_ok(), given_up.is_ok(), last) {
                (true, true, _) => {
                    count(settings, "dead_letter");
                    let _ = message.double_ack().await;
                }
                (_, _, false) => {
                    // One delivery is left: try both again.
                    count(settings, "retry");
                    let _ = message
                        .ack_with(AckKind::Nak(Some(retry_delay(attempt))))
                        .await;
                }
                (dead_ok, _, true) => {
                    count(settings, "dead_letter");
                    if !dead_ok {
                        tracing::error!(subject = %delivery.subject, stream_sequence, "event dropped after its last delivery; it is still in its stream at this sequence");
                    }
                    let _ = message.ack_with(AckKind::Term).await;
                }
            }
        }
        Err(err) => {
            count(settings, "retry");
            let delay = retry_delay(attempt);
            tracing::warn!(subject = %delivery.subject, attempt, retry_in = ?delay, error = %format!("{err:#}"), "event failed; will retry");
            let _ = message.ack_with(AckKind::Nak(Some(delay))).await;
        }
    }
}

fn count(settings: &ConsumerSettings, outcome: &'static str) {
    metrics::counter!("cdq_events_total", "consumer" => settings.durable.clone(), "outcome" => outcome)
        .increment(1);
}

/// The dead-letter subject for an event `consumer` could not handle.
pub fn dead_letter_subject(consumer: &str, subject: &str) -> String {
    format!("{}.{consumer}.{subject}", crate::nats::DEAD_LETTER_PREFIX)
}

/// Copies a message to the dead-letter stream. The message id is fixed per
/// consumer and stream position, so trying again does not copy it twice.
pub async fn dead_letter(
    js: &jetstream::Context,
    settings: &ConsumerSettings,
    delivery: &Delivery,
    stream_sequence: u64,
    error: &anyhow::Error,
) -> anyhow::Result<()> {
    use dead_letter_headers as h;
    let mut headers = async_nats::HeaderMap::new();
    let msg_id = format!(
        "dlq:{}:{}:{stream_sequence}",
        settings.durable, delivery.subject
    );
    headers.insert(async_nats::header::NATS_MESSAGE_ID, msg_id.as_str());
    headers.insert(h::CONSUMER, settings.durable.as_str());
    headers.insert(h::SUBJECT, delivery.subject.as_str());
    headers.insert(h::ERROR, header_safe(&format!("{error:#}")).as_str());
    headers.insert(h::DELIVERIES, delivery.attempt.to_string().as_str());
    headers.insert(h::STREAM_SEQUENCE, stream_sequence.to_string().as_str());
    for (k, v) in &delivery.headers {
        if k.eq_ignore_ascii_case("Cdq-Trace-Id") || k.eq_ignore_ascii_case("traceparent") {
            headers.insert(k.as_str(), v.as_str());
        }
    }
    js.publish_with_headers(
        dead_letter_subject(&settings.durable, &delivery.subject),
        headers,
        delivery.payload.clone(),
    )
    .await?
    .await?;
    Ok(())
}

/// One line of at most 500 characters, so an error fits in a header.
fn header_safe(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(500)
        .collect()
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
    fn dead_letters_keep_the_subject_and_a_clean_error() {
        assert_eq!(
            dead_letter_subject("ingest", "run.requested.acme"),
            "dlq.ingest.run.requested.acme"
        );
        assert_eq!(header_safe("a\nb\r\nc"), "a b  c");
        assert_eq!(header_safe(&"x".repeat(900)).len(), 500);
    }

    #[test]
    fn event_ids_are_stable_per_stage() {
        assert_eq!(event_id_for("r1", "staged"), event_id_for("r1", "staged"));
        assert_ne!(event_id_for("r1", "staged"), event_id_for("r1", "passed"));
        assert_ne!(event_id_for("r1", "staged"), event_id_for("r2", "staged"));
    }
}

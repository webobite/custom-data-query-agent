//! Outbox relay against real Postgres and NATS JetStream.
//!
//! Runs only when `TEST_DATABASE_URL` and `TEST_NATS_URL` are set (CI sets
//! them; locally, `docker compose up postgres nats`). Otherwise it passes
//! without doing anything and says so.

use std::str::FromStr;
use std::time::Duration;

use async_nats::jetstream::{self, consumer};
use cdq_contracts::events::v1::{Envelope, RunRequested};
use cdq_outbox::nats::{NatsSettings, connect, ensure_streams};
use cdq_outbox::{OUTBOX_DDL_DOC, Relay, RelaySettings, enqueue, try_mark_processed};
use futures::StreamExt;
use prost::Message;
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};

#[tokio::test]
async fn requested_run_is_published_exactly_once() -> anyhow::Result<()> {
    let (Ok(db_url), Ok(nats_url)) = (
        std::env::var("TEST_DATABASE_URL"),
        std::env::var("TEST_NATS_URL"),
    ) else {
        eprintln!("skipped: set TEST_DATABASE_URL and TEST_NATS_URL to run");
        return Ok(());
    };

    // A schema of its own, so parallel runs do not meet.
    let schema = format!("outbox_test_{}", uuid::Uuid::new_v4().simple());
    let admin = PgPoolOptions::new()
        .max_connections(1)
        .connect(&db_url)
        .await?;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
        .execute(&admin)
        .await?;
    let options = PgConnectOptions::from_str(&db_url)?.options([("search_path", schema.as_str())]);
    let pool = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options)
        .await?;
    sqlx::raw_sql(OUTBOX_DDL_DOC).execute(&pool).await?;

    let result = run(&pool, &nats_url).await;

    pool.close().await;
    sqlx::raw_sql(sqlx::AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
        .execute(&admin)
        .await?;
    result
}

async fn run(pool: &sqlx::PgPool, nats_url: &str) -> anyhow::Result<()> {
    let client = connect(&NatsSettings {
        url: nats_url.to_string(),
        creds_file: None,
        creds: None,
        name: "outbox-test".into(),
    })
    .await?;
    let js = jetstream::new(client);
    ensure_streams(&js).await?;

    // A unique tenant keeps this test's subject apart from any other.
    let tenant = format!("t{}", &uuid::Uuid::new_v4().simple().to_string()[..12]);
    let subject = cdq_outbox::subject("run.requested", &tenant);
    let event_id = uuid::Uuid::now_v7();
    let event = RunRequested {
        envelope: Some(Envelope {
            event_id: event_id.to_string(),
            schema_version: 1,
            tenant_id: tenant.clone(),
            trace_id: "trace-1".into(),
            occurred_at: None,
        }),
        run_id: uuid::Uuid::now_v7().to_string(),
        pipeline_id: uuid::Uuid::now_v7().to_string(),
        pipeline_version: 1,
        requested_by: "user:test".into(),
        spec: None,
    };

    let mut tx = pool.begin().await?;
    enqueue(
        &mut tx,
        event_id,
        &subject,
        &event.encode_to_vec(),
        Some("trace-1"),
    )
    .await?;
    tx.commit().await?;

    let relay = Relay::new(pool.clone(), js.clone(), RelaySettings::default());
    assert_eq!(relay.send_batch().await?, 1);
    assert_eq!(
        relay.send_batch().await?,
        0,
        "a published row is not sent again"
    );

    // Pretend the relay crashed after publishing but before marking the row:
    // it sends again, and JetStream's duplicate window drops the copy.
    sqlx::query("UPDATE outbox SET published_at = NULL WHERE id = $1")
        .bind(event_id)
        .execute(pool)
        .await?;
    assert_eq!(relay.send_batch().await?, 1);

    let stream = js.get_stream(cdq_outbox::nats::RUNS_STREAM).await?;
    let consumer = stream
        .create_consumer(consumer::pull::Config {
            filter_subject: subject.clone(),
            deliver_policy: consumer::DeliverPolicy::All,
            ack_policy: consumer::AckPolicy::None,
            ..Default::default()
        })
        .await?;
    let mut messages = consumer
        .fetch()
        .max_messages(10)
        .expires(Duration::from_secs(1))
        .messages()
        .await?;
    let mut received = Vec::new();
    while let Some(message) = messages.next().await {
        received.push(message.map_err(|e| anyhow::anyhow!("{e}"))?);
    }
    assert_eq!(received.len(), 1, "exactly one copy reaches the stream");

    let message = &received[0];
    let msg_id = message
        .headers
        .as_ref()
        .and_then(|h| h.get(async_nats::header::NATS_MESSAGE_ID))
        .map(|v| v.to_string());
    assert_eq!(msg_id.as_deref(), Some(event_id.to_string().as_str()));
    let decoded = RunRequested::decode(message.payload.clone())?;
    assert_eq!(decoded, event);

    // A consumer handles each event once, however often it is delivered.
    let mut tx = pool.begin().await?;
    assert!(try_mark_processed(&mut tx, "ingest", event_id).await?);
    assert!(!try_mark_processed(&mut tx, "ingest", event_id).await?);
    assert!(try_mark_processed(&mut tx, "quality", event_id).await?);
    tx.commit().await?;
    Ok(())
}

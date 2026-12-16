//! Catalog operations against a real Postgres: incremental cursors,
//! backfills, retries, schedules, dead letters, rollback results and
//! alerts. Every event is delivered twice, and nothing may change the
//! second time.
//!
//! Runs only when `TEST_DATABASE_URL` is set (CI sets it). Otherwise it
//! passes without doing anything and says so.

use cdq_catalog::operations::{DeadLetterHandler, RollbackResultHandler};
use cdq_catalog::progress::ProgressHandler;
use cdq_catalog::runs::{self, RunOptions};
use cdq_contracts::events::v1 as ev;
use cdq_outbox::consumer::{Delivery, Handler, dead_letter_headers as h};
use cdq_outbox::events::envelope;
use prost::Message;
use sqlx::{PgPool, Row};
use uuid::Uuid;

const TENANT: &str = "acme";

struct Db {
    pool: PgPool,
    admin: PgPool,
    schema: String,
}

impl Db {
    async fn open() -> Option<Self> {
        let Ok(url) = std::env::var("TEST_DATABASE_URL") else {
            eprintln!("skipped: set TEST_DATABASE_URL to run");
            return None;
        };
        // Schema names are letters and underscores only.
        let letters: String = Uuid::new_v4()
            .simple()
            .to_string()
            .bytes()
            .map(|b| (b'a' + b % 26) as char)
            .collect();
        let schema = format!("catalog_test_{letters}");
        let pool = cdq_common::db::connect_and_migrate(&url, &schema, 4, &cdq_catalog::MIGRATOR)
            .await
            .unwrap();
        let admin = sqlx::postgres::PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        Some(Self {
            pool,
            admin,
            schema,
        })
    }

    async fn close(self) {
        self.pool.close().await;
        sqlx::raw_sql(sqlx::AssertSqlSafe(format!(
            "DROP SCHEMA {} CASCADE",
            self.schema
        )))
        .execute(&self.admin)
        .await
        .unwrap();
    }

    /// A Postgres source and a pipeline on it.
    async fn pipeline(&self, cursor: Option<&str>, schedule: Option<&str>) -> Uuid {
        let source = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO sources (id, tenant_id, name, kind, settings) \
             VALUES ($1, $2, $3, 'postgres', '{}')",
        )
        .bind(source)
        .bind(TENANT)
        .bind(format!("src {source}"))
        .execute(&self.pool)
        .await
        .unwrap();
        let id = Uuid::now_v7();
        sqlx::query(
            "INSERT INTO pipelines (id, tenant_id, name, source_id, target_table, write_mode, \
             cursor_column, schedule, max_retries, retry_delay_secs, created_at) \
             VALUES ($1, $2, $3, $4, 'orders', 'append', $5, $6, 2, 10, now() - interval '2 days')",
        )
        .bind(id)
        .bind(TENANT)
        .bind(format!("p {id}"))
        .bind(source)
        .bind(cursor)
        .bind(schedule)
        .execute(&self.pool)
        .await
        .unwrap();
        id
    }

    async fn start(&self, pipeline: Uuid, options: RunOptions) -> cdq_contracts::catalog::v1::Run {
        let mut tx = self.pool.begin().await.unwrap();
        let run = runs::start_run(&mut tx, TENANT, pipeline, "test", None, &options)
            .await
            .unwrap();
        tx.commit().await.unwrap();
        run
    }

    /// The spec the run's `run.requested` event carries.
    async fn spec_of(&self, run_id: &str) -> ev::PipelineSpec {
        let payloads: Vec<Vec<u8>> =
            sqlx::query_scalar("SELECT payload FROM outbox WHERE subject = 'run.requested.acme'")
                .fetch_all(&self.pool)
                .await
                .unwrap();
        payloads
            .iter()
            .map(|p| ev::RunRequested::decode(p.as_slice()).unwrap())
            .find(|e| e.run_id == run_id)
            .and_then(|e| e.spec)
            .expect("the run was announced")
    }

    async fn one<T>(&self, sql: &'static str, id: Uuid) -> T
    where
        T: for<'r> sqlx::Decode<'r, sqlx::Postgres> + sqlx::Type<sqlx::Postgres> + Send + Unpin,
    {
        sqlx::query_scalar(sql)
            .bind(id)
            .fetch_one(&self.pool)
            .await
            .unwrap()
    }

    async fn count(&self, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql).fetch_one(&self.pool).await.unwrap()
    }
}

fn delivery<M: Message>(subject: &str, event: &M) -> Delivery {
    Delivery {
        subject: subject.to_string(),
        payload: event.encode_to_vec().into(),
        attempt: 1,
        headers: vec![],
    }
}

/// Delivers an event twice, as JetStream may after a crash.
async fn twice(handler: &impl Handler, d: &Delivery) {
    handler.handle(d).await.unwrap();
    handler.handle(d).await.unwrap();
}

fn staged(run: &str, cursor_end: &str) -> Delivery {
    delivery(
        "batch.staged.acme",
        &ev::BatchStaged {
            envelope: Some(envelope(TENANT, "", run, "staged")),
            run_id: run.into(),
            rows_read: 10,
            cursor_end: cursor_end.into(),
            ..Default::default()
        },
    )
}

fn passed(run: &str, rejected: i64) -> Delivery {
    delivery(
        "batch.passed.acme",
        &ev::BatchPassed {
            envelope: Some(envelope(TENANT, "", run, "passed")),
            run_id: run.into(),
            rows_read: 10,
            rows_passed: 10 - rejected,
            rows_rejected: rejected,
            ..Default::default()
        },
    )
}

fn committed(run: &str, snapshot: i64) -> Delivery {
    delivery(
        "batch.committed.acme",
        &ev::BatchCommitted {
            envelope: Some(envelope(TENANT, "", run, "committed")),
            run_id: run.into(),
            target_table: "orders".into(),
            rows_loaded: 8,
            snapshot_id: snapshot,
            ..Default::default()
        },
    )
}

fn failed(run: &str, retryable: bool) -> Delivery {
    delivery(
        "run.failed.acme",
        &ev::RunFailed {
            envelope: Some(envelope(TENANT, "", run, "failed")),
            run_id: run.into(),
            stage: "ingest".into(),
            reason: "source unreachable".into(),
            retryable,
            ..Default::default()
        },
    )
}

#[tokio::test]
async fn cursors_move_once_and_backfills_leave_them() {
    let Some(db) = Db::open().await else { return };
    let progress = ProgressHandler::new(db.pool.clone(), 0.1);
    let p = db.pipeline(Some("updated_at"), None).await;

    // First run reads everything.
    let r1 = db.start(p, RunOptions::manual()).await;
    let spec = db.spec_of(&r1.id).await;
    assert_eq!(spec.cursor_column, "updated_at");
    assert_eq!(spec.cursor_after, "");
    assert_eq!(spec.run_kind, "manual");
    twice(&progress, &staged(&r1.id, "2026-01-02")).await;
    twice(&progress, &passed(&r1.id, 2)).await;
    twice(&progress, &committed(&r1.id, 7)).await;
    let id1 = Uuid::parse_str(&r1.id).unwrap();
    assert_eq!(
        db.one::<String>("SELECT status FROM runs WHERE id = $1", id1)
            .await,
        "committed"
    );
    assert_eq!(
        db.one::<Option<String>>("SELECT cursor_value FROM pipelines WHERE id = $1", p)
            .await
            .as_deref(),
        Some("2026-01-02")
    );
    // 2 of 10 rejected is over the 10% line: one alert, though delivered twice.
    assert_eq!(
        db.count("SELECT count(*) FROM alerts WHERE kind = 'high_reject_rate'")
            .await,
        1
    );

    // The next run starts where the first stopped. Its commit arrives before
    // its staged event; the cursor still moves once both are in.
    let r2 = db.start(p, RunOptions::manual()).await;
    assert_eq!(r2.cursor_start.as_deref(), Some("2026-01-02"));
    assert_eq!(db.spec_of(&r2.id).await.cursor_after, "2026-01-02");
    twice(&progress, &committed(&r2.id, 8)).await;
    twice(&progress, &staged(&r2.id, "2026-01-05")).await;
    assert_eq!(
        db.one::<Option<String>>("SELECT cursor_value FROM pipelines WHERE id = $1", p)
            .await
            .as_deref(),
        Some("2026-01-05")
    );

    // A backfill reads its own range and leaves the stored cursor alone.
    let r3 = db
        .start(
            p,
            RunOptions::backfill(Some("2026-01-01".into()), Some("2026-01-02".into())),
        )
        .await;
    let spec = db.spec_of(&r3.id).await;
    assert_eq!(spec.run_kind, "backfill");
    assert_eq!(spec.cursor_after, "");
    assert_eq!(spec.backfill_from, "2026-01-01");
    assert_eq!(spec.backfill_to, "2026-01-02");
    twice(&progress, &staged(&r3.id, "")).await;
    twice(&progress, &committed(&r3.id, 9)).await;
    assert_eq!(
        db.one::<Option<String>>("SELECT cursor_value FROM pipelines WHERE id = $1", p)
            .await
            .as_deref(),
        Some("2026-01-05")
    );

    // A pipeline without a cursor column cannot take a backfill range.
    let plain = db.pipeline(None, None).await;
    let mut tx = db.pool.begin().await.unwrap();
    let err = runs::start_run(
        &mut tx,
        TENANT,
        plain,
        "test",
        None,
        &RunOptions::backfill(Some("1".into()), None),
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::InvalidArgument);
    drop(tx);
    db.close().await;
}

#[tokio::test]
async fn failed_runs_retry_within_the_limit() {
    let Some(db) = Db::open().await else { return };
    let progress = ProgressHandler::new(db.pool.clone(), 0.1);
    let p = db.pipeline(Some("id"), None).await;
    let make_due = |id: Uuid| {
        let pool = db.pool.clone();
        async move {
            sqlx::query("UPDATE runs SET retry_at = now() - interval '1 second' WHERE id = $1 AND retry_at IS NOT NULL")
                .bind(id)
                .execute(&pool)
                .await
                .unwrap();
        }
    };

    let r1 = db.start(p, RunOptions::manual()).await;
    let id1 = Uuid::parse_str(&r1.id).unwrap();
    twice(&progress, &failed(&r1.id, true)).await;
    assert!(
        db.one::<Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT retry_at FROM runs WHERE id = $1",
            id1
        )
        .await
        .is_some()
    );
    assert_eq!(
        db.count("SELECT count(*) FROM alerts WHERE kind = 'run_failed'")
            .await,
        1
    );
    // Not due yet: nothing starts.
    assert!(runs::start_due_retries(&db.pool).await.unwrap().is_empty());

    // Two schedulers at once start one retry.
    make_due(id1).await;
    let (a, b) = tokio::join!(
        runs::start_due_retries(&db.pool),
        runs::start_due_retries(&db.pool)
    );
    let mut started: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    assert_eq!(started.len(), 1);
    let r2 = started.remove(0);
    assert_eq!(r2.attempt, 2);
    assert_eq!(r2.kind, "retry");
    assert_eq!(r2.retry_of.as_deref(), Some(r1.id.as_str()));

    // max_retries is 2: try 2 fails and gets try 3; try 3 fails and stops.
    twice(&progress, &failed(&r2.id, true)).await;
    let id2 = Uuid::parse_str(&r2.id).unwrap();
    make_due(id2).await;
    let r3 = runs::start_due_retries(&db.pool).await.unwrap().remove(0);
    assert_eq!(r3.attempt, 3);
    twice(&progress, &failed(&r3.id, true)).await;
    let id3 = Uuid::parse_str(&r3.id).unwrap();
    assert!(
        db.one::<Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT retry_at FROM runs WHERE id = $1",
            id3
        )
        .await
        .is_none()
    );

    // A failure that will not pass on its own is not retried by itself...
    let r4 = db.start(p, RunOptions::manual()).await;
    twice(&progress, &failed(&r4.id, false)).await;
    let id4 = Uuid::parse_str(&r4.id).unwrap();
    assert!(
        db.one::<Option<chrono::DateTime<chrono::Utc>>>(
            "SELECT retry_at FROM runs WHERE id = $1",
            id4
        )
        .await
        .is_none()
    );
    // ...but can be retried by hand, once.
    let mut tx = db.pool.begin().await.unwrap();
    let manual = runs::retry_run(&mut tx, TENANT, id4, "test", None, false)
        .await
        .unwrap()
        .unwrap();
    tx.commit().await.unwrap();
    assert_eq!(manual.attempt, 2);
    let mut tx = db.pool.begin().await.unwrap();
    let again = runs::retry_run(&mut tx, TENANT, id4, "test", None, false)
        .await
        .unwrap_err();
    assert_eq!(again.code(), tonic::Code::FailedPrecondition);
    drop(tx);
    // And a committed run cannot be retried.
    let r5 = db.start(p, RunOptions::manual()).await;
    twice(&progress, &committed(&r5.id, 3)).await;
    let mut tx = db.pool.begin().await.unwrap();
    let err = runs::retry_run(
        &mut tx,
        TENANT,
        Uuid::parse_str(&r5.id).unwrap(),
        "test",
        None,
        false,
    )
    .await
    .unwrap_err();
    assert_eq!(err.code(), tonic::Code::FailedPrecondition);
    drop(tx);
    db.close().await;
}

#[tokio::test]
async fn each_scheduled_time_starts_one_run() {
    let Some(db) = Db::open().await else { return };
    // Daily at midnight UTC, created two days ago: today's midnight is due.
    let p = db.pipeline(None, Some("0 0 * * *")).await;
    let (a, b) = tokio::join!(
        runs::start_due_runs(&db.pool, None, "schedule"),
        runs::start_due_runs(&db.pool, None, "schedule")
    );
    let started: Vec<_> = a.unwrap().into_iter().chain(b.unwrap()).collect();
    assert_eq!(started.len(), 1);
    assert_eq!(started[0].kind, "scheduled");
    assert_eq!(started[0].pipeline_id, p.to_string());
    assert!(
        runs::start_due_runs(&db.pool, None, "schedule")
            .await
            .unwrap()
            .is_empty()
    );
    db.close().await;
}

#[tokio::test]
async fn dead_letters_and_rollback_results_are_recorded_once() {
    let Some(db) = Db::open().await else { return };
    let p = db.pipeline(None, None).await;
    let run = db.start(p, RunOptions::manual()).await;
    let run_id = Uuid::parse_str(&run.id).unwrap();

    let dead = DeadLetterHandler::new(db.pool.clone());
    let mut d = delivery(
        "dlq.ingest.run.requested.acme",
        &ev::RunRequested {
            run_id: run.id.clone(),
            ..Default::default()
        },
    );
    d.headers = vec![
        (h::CONSUMER.into(), "ingest".into()),
        (h::SUBJECT.into(), "run.requested.acme".into()),
        (h::ERROR.into(), "source unreachable".into()),
        (h::DELIVERIES.into(), "5".into()),
        (h::STREAM_SEQUENCE.into(), "17".into()),
    ];
    twice(&dead, &d).await;
    assert_eq!(db.count("SELECT count(*) FROM dead_letters").await, 1);
    let row = sqlx::query("SELECT status, failed_stage FROM runs WHERE id = $1")
        .bind(run_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(row.get::<String, _>("status"), "failed");
    assert_eq!(
        row.get::<Option<String>, _>("failed_stage").as_deref(),
        Some("ingest")
    );
    assert_eq!(
        db.count("SELECT count(*) FROM alerts WHERE kind = 'dead_letter'")
            .await,
        1
    );

    // Rollback results.
    let rollbacks = RollbackResultHandler::new(db.pool.clone());
    let ok_id = Uuid::now_v7();
    let bad_id = Uuid::now_v7();
    for (id, table) in [(ok_id, "orders"), (bad_id, "customers")] {
        sqlx::query(
            "INSERT INTO rollbacks (id, tenant_id, table_name, snapshot_id, requested_by) \
             VALUES ($1, $2, $3, 5, 'test')",
        )
        .bind(id)
        .bind(TENANT)
        .bind(table)
        .execute(&db.pool)
        .await
        .unwrap();
    }
    let finished = |id: Uuid, table: &str, ok: bool| {
        delivery(
            "table.rolled_back.acme",
            &ev::RollbackFinished {
                envelope: Some(envelope(TENANT, "", &id.to_string(), "rolled_back")),
                rollback_id: id.to_string(),
                table: table.into(),
                ok,
                new_snapshot_id: if ok { 12 } else { 0 },
                rows: if ok { 40 } else { 0 },
                reason: if ok {
                    String::new()
                } else {
                    "the table did not exist".into()
                },
            },
        )
    };
    twice(&rollbacks, &finished(ok_id, "orders", true)).await;
    twice(&rollbacks, &finished(bad_id, "customers", false)).await;
    let ok = sqlx::query("SELECT status, new_snapshot_id, rows FROM rollbacks WHERE id = $1")
        .bind(ok_id)
        .fetch_one(&db.pool)
        .await
        .unwrap();
    assert_eq!(ok.get::<String, _>("status"), "done");
    assert_eq!(ok.get::<Option<i64>, _>("new_snapshot_id"), Some(12));
    assert_eq!(ok.get::<i64, _>("rows"), 40);
    assert_eq!(
        db.one::<String>("SELECT status FROM rollbacks WHERE id = $1", bad_id)
            .await,
        "failed"
    );
    assert_eq!(
        db.count("SELECT count(*) FROM alerts WHERE kind = 'rollback_failed'")
            .await,
        1
    );
    // A second rollback of a table while one is running is refused.
    let clash = sqlx::query(
        "INSERT INTO rollbacks (id, tenant_id, table_name, snapshot_id, requested_by) \
         VALUES ($1, $2, 'orders', 5, 'test'), ($3, $2, 'orders', 6, 'test')",
    )
    .bind(Uuid::now_v7())
    .bind(TENANT)
    .bind(Uuid::now_v7())
    .execute(&db.pool)
    .await;
    assert!(clash.is_err());
    db.close().await;
}

//! `POST /v1/ask` through the gateway, with a real query service, the ask
//! service and a scripted model.

use std::sync::{Arc, Mutex};

use axum::body::Body;
use cdq_ask::{Model, ModelError};
use cdq_common::internal_auth::InternalKey;
use cdq_common::tenancy::{Tenancy, TenancyMode};
use cdq_gateway::Settings;
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use serde_json::{Value, json};
use tower::ServiceExt;

const CSV: &str = "id,name,department,project_hours,join_date,status,role\n\
1,Alice,Engineering,120.5,2021-03-15,Active,Senior Developer\n\
2,Bob,Marketing,80,2022-07-01,Active,Marketing Manager\n\
3,Cara,Engineering,,2020-01-10,Inactive,Developer\n";

#[derive(Default)]
struct Scripted(Mutex<String>);

#[async_trait::async_trait]
impl Model for Scripted {
    fn label(&self) -> String {
        "scripted/test".into()
    }
    async fn complete(&self, _: &str, _: &str) -> Result<String, ModelError> {
        Ok(self.0.lock().unwrap().clone())
    }
}

struct Harness {
    app: axum::Router,
    model: Arc<Scripted>,
    _dir: tempfile::TempDir,
}

async fn harness(with_ask: bool, ask_burst: u32) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("data.csv");
    std::fs::write(&csv, CSV).unwrap();
    let key = InternalKey::random();

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let query_addr = listener.local_addr().unwrap();
    tokio::spawn(cdq_query::serve(
        cdq_query::Settings {
            grpc_addr: query_addr.to_string(),
            data_file: csv,
            memory_limit_mb: 256,
            threads: 1,
            timeout_ms: 5_000,
            personal_columns: vec!["name".into()],
            sql_max_rows: 1_000,
            data_tenant: "default".into(),
            tenant_max_concurrent: 8,
            queue_wait_ms: 2_000,
            cache_max_bytes: 16 * 1024 * 1024,
            cache_ttl_secs: 300,
        },
        key.clone(),
        listener,
        std::future::pending(),
    ));

    let model = Arc::new(Scripted::default());
    let mut ask_url = None;
    if with_ask {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        ask_url = Some(format!("http://{}", listener.local_addr().unwrap()));
        tokio::spawn(cdq_ask::serve_with_model(
            cdq_ask::Settings {
                grpc_addr: String::new(),
                query_url: format!("http://{query_addr}"),
                provider: "none".into(),
                model_url: None,
                model: None,
                api_key: None,
                model_timeout_ms: 5_000,
                grpc_timeout_ms: 5_000,
            },
            model.clone(),
            key.clone(),
            listener,
            std::future::pending(),
        ));
    }

    let settings = Settings {
        bind: "127.0.0.1:0".into(),
        legacy_api_key: Some("reader-key".into()),
        legacy_scopes: vec![cdq_common::Scope::Read],
        database_url: None,
        db_max_connections: 1,
        query_url: format!("http://{query_addr}"),
        catalog_url: None,
        quality_url: None,
        ask_url,
        agents_url: None,
        ask_rate_per_minute: 60,
        ask_rate_burst: ask_burst,
        grpc_timeout_ms: 5_000,
        allowed_origins: vec![],
        rate_per_minute: 600,
        rate_burst: 600,
        trust_proxy_headers: false,
        test_faults: false,
        tenancy: Tenancy {
            mode: TenancyMode::Single,
            default_tenant: "default".into(),
        },
        metrics_token: None,
        tenant_rate_per_minute: 0,
        tenant_rate_burst: 0,
        oidc: None,
        ui_enabled: true,
    };
    let state = cdq_gateway::build_state(settings, key).await.unwrap();
    Harness {
        app: cdq_gateway::router(state),
        model,
        _dir: dir,
    }
}

async fn ask(app: &axum::Router, body: &Value) -> (StatusCode, Value) {
    let request = Request::post("/v1/ask")
        .header("content-type", "application/json")
        .header("x-api-key", "reader-key")
        .body(Body::from(body.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (
        status,
        serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    )
}

async fn ready(h: &Harness) {
    for _ in 0..100 {
        let (status, _) = ask(
            &h.app,
            &json!({"sql": "SELECT count(*) AS n FROM employees"}),
        )
        .await;
        if status == StatusCode::OK {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("services did not start");
}

#[tokio::test]
async fn answers_questions_with_masking() {
    let h = harness(true, 100).await;
    ready(&h).await;
    *h.model.0.lock().unwrap() =
        "SELECT name, department FROM employees WHERE lower(department) = 'engineering' ORDER BY id".into();
    let (status, body) = ask(
        &h.app,
        &json!({"question": "Who works in engineering?", "limit": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["question"], "Who works in engineering?");
    assert_eq!(
        body["sql"],
        "SELECT name, department FROM employees WHERE lower(department) = 'engineering' ORDER BY id LIMIT 1000"
    );
    assert_eq!(body["columns"], json!(["name", "department"]));
    assert_eq!(
        body["data"],
        json!([{"name": "[masked]", "department": "Engineering"}])
    );
    assert_eq!(body["metadata"]["total_matches"], 2);
    assert_eq!(body["metadata"]["has_more"], true);
    assert_eq!(body["masked_columns"], json!(["name"]));
    assert_eq!(body["model"], "scripted/test");

    // Next page with the returned SQL, no model needed.
    let (status, body) = ask(
        &h.app,
        &json!({"sql": body["sql"], "limit": 1, "offset": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["has_more"], false);
    assert_eq!(body["model"], Value::Null);
}

#[tokio::test]
async fn refusals_are_422_with_a_reason_and_no_sql() {
    let h = harness(true, 100).await;
    ready(&h).await;
    *h.model.0.lock().unwrap() = "DELETE FROM employees".into();
    let (status, body) = ask(&h.app, &json!({"question": "Delete everyone"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "not_select");
    assert!(!body.to_string().contains("DELETE"));
    let (status, body) = ask(&h.app, &json!({"sql": "SELECT * FROM api_keys"})).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    assert_eq!(body["reason"], "table");
}

#[tokio::test]
async fn validates_the_body() {
    let h = harness(true, 100).await;
    for body in [
        json!({}),
        json!({"question": "a", "sql": "SELECT 1"}),
        json!({"question": "  "}),
        json!({"question": "a".repeat(501)}),
        json!({"question": "a", "limit": 0}),
        json!({"question": "a", "limit": 101}),
        json!({"question": "a", "offset": -1}),
        json!({"question": "a", "extra": true}),
    ] {
        let (status, _) = ask(&h.app, &body).await;
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "{body}");
    }
    let request = Request::post("/v1/ask")
        .header("content-type", "application/json")
        .body(Body::from(json!({"question": "a"}).to_string()))
        .unwrap();
    let response = h.app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn questions_have_their_own_rate_limit() {
    let h = harness(true, 2).await;
    *h.model.0.lock().unwrap() = "SELECT count(*) AS n FROM employees".into();
    let mut statuses = Vec::new();
    for _ in 0..4 {
        statuses.push(ask(&h.app, &json!({"question": "How many?"})).await.0);
    }
    assert!(
        statuses.contains(&StatusCode::TOO_MANY_REQUESTS),
        "{statuses:?}"
    );
}

#[tokio::test]
async fn without_the_ask_service_it_is_503_and_query_still_works() {
    let h = harness(false, 100).await;
    let (status, body) = ask(&h.app, &json!({"question": "How many?"})).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert!(body["detail"].as_str().unwrap().contains("/v1/query"));
    for _ in 0..50 {
        let request = Request::post("/v1/query")
            .header("content-type", "application/json")
            .header("x-api-key", "reader-key")
            .body(Body::from("{}"))
            .unwrap();
        let response = h.app.clone().oneshot(request).await.unwrap();
        if response.status() == StatusCode::OK {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("/v1/query did not answer");
}

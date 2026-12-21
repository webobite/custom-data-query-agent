//! Gateway tests against a real query service on a loopback port.

use std::sync::Arc;

use axum::body::Body;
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

struct Harness {
    app: axum::Router,
    _dir: tempfile::TempDir,
}

async fn harness(api_key: Option<&str>, burst: u32) -> Harness {
    let dir = tempfile::tempdir().unwrap();
    let csv = dir.path().join("data.csv");
    std::fs::write(&csv, CSV).unwrap();

    let key = InternalKey::random();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let query_settings = cdq_query::Settings {
        grpc_addr: addr.to_string(),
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
    };
    tokio::spawn(cdq_query::serve(
        query_settings,
        key.clone(),
        listener,
        std::future::pending(),
    ));

    let settings = Settings {
        bind: "127.0.0.1:0".into(),
        legacy_api_key: api_key.map(str::to_owned),
        legacy_scopes: vec![cdq_common::Scope::Read],
        database_url: None,
        db_max_connections: 1,
        query_url: format!("http://{addr}"),
        catalog_url: None,
        quality_url: None,
        ask_url: None,
        agents_url: None,
        ask_rate_per_minute: 20,
        ask_rate_burst: 5,
        grpc_timeout_ms: 5_000,
        allowed_origins: vec![],
        rate_per_minute: 60,
        rate_burst: burst,
        trust_proxy_headers: false,
        test_faults: true,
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
        app: cdq_gateway::router(Arc::clone(&state)),
        _dir: dir,
    }
}

async fn send(app: &axum::Router, req: Request<Body>) -> (StatusCode, http::HeaderMap, Value) {
    // The query service may still be starting; retry health-style failures briefly.
    let response = app.clone().oneshot(req).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    let body = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, headers, body)
}

fn post(path: &str, body: &Value, key: Option<&str>) -> Request<Body> {
    let mut b = Request::post(path).header("content-type", "application/json");
    if let Some(k) = key {
        b = b.header("x-api-key", k);
    }
    b.body(Body::from(body.to_string())).unwrap()
}

async fn wait_ready(app: &axum::Router) {
    for _ in 0..50 {
        let (status, _, _) = send(app, Request::get("/health").body(Body::empty()).unwrap()).await;
        if status == StatusCode::OK {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    }
    panic!("query service never became ready");
}

#[tokio::test]
async fn health_query_and_schema() {
    let h = harness(None, 100).await;
    wait_ready(&h.app).await;

    let (status, headers, body) =
        send(&h.app, Request::get("/health").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body, json!({"status": "ok", "records": 3}));
    assert_eq!(headers["x-content-type-options"], "nosniff");
    assert_eq!(headers["cache-control"], "no-store");
    assert!(headers.contains_key("x-request-id"));

    let q = json!({"filters": {"department": "engineering"}, "sort": {"field": "project_hours", "order": "desc"}});
    let (status, _, body) = send(&h.app, post("/query", &q, None)).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["metadata"]["total_matches"], 2);
    assert_eq!(body["data"][0]["name"], "Alice");
    assert_eq!(body["data"][1]["project_hours"], Value::Null);
    assert_eq!(body["data"][0]["join_date"], "2021-03-15");

    let (status, _, body) =
        send(&h.app, Request::get("/schema").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["records"], 3);
    assert_eq!(body["project_hours_range"]["max"], json!(120.5));
    assert_eq!(body["join_date_range"]["min"], "2020-01-10");
}

#[tokio::test]
async fn keys_limits_and_errors() {
    let h = harness(Some("test-key"), 100).await;
    wait_ready(&h.app).await;

    assert_eq!(
        send(&h.app, post("/query", &json!({}), None)).await.0,
        StatusCode::UNAUTHORIZED
    );
    let (status, _, body) = send(&h.app, post("/query", &json!({}), Some("wrong"))).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert_eq!(body, json!({"detail": "Invalid API key"}));
    assert_eq!(
        send(&h.app, post("/query", &json!({}), Some("test-key")))
            .await
            .0,
        StatusCode::OK
    );

    // The legacy key carries only `read`, so pipeline routes refuse it.
    let (status, _, _) = send(
        &h.app,
        post(
            "/v1/sources",
            &json!({"name": "x", "kind": "file"}),
            Some("test-key"),
        ),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    let (status, _, body) = send(
        &h.app,
        post("/query", &json!({"limit": 1000}), Some("test-key")),
    )
    .await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(body["detail"][0]["loc"], json!(["body", "limit"]));

    let big = json!({"search": "x".repeat(20_000)});
    let (status, _, body) = send(&h.app, post("/query", &big, Some("test-key"))).await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    assert_eq!(body, json!({"error": "Request body too large"}));

    let (status, _, body) = send(&h.app, Request::get("/nope").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body, json!({"detail": "Not Found"}));
    let (status, _, _) = send(&h.app, Request::get("/query").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);

    let fault = Request::post("/query")
        .header("x-api-key", "test-key")
        .header("x-cdq-test-fault", "panic")
        .body(Body::from("{}"))
        .unwrap();
    let (status, headers, body) = send(&h.app, fault).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert_eq!(body, json!({"error": "Internal server error"}));
    assert_eq!(headers["x-frame-options"], "DENY");

    // No catalog configured.
    let run = Request::post("/v1/pipelines/0190b8a0-0000-7000-8000-000000000000/runs")
        .header("x-api-key", "test-key")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&h.app, run).await.0, StatusCode::FORBIDDEN);

    // Starting scheduled runs needs the run scope.
    let due = Request::post("/v1/schedules/run-due")
        .header("x-api-key", "test-key")
        .body(Body::empty())
        .unwrap();
    assert_eq!(send(&h.app, due).await.0, StatusCode::FORBIDDEN);

    // Reading rejects needs only read, but no quality service is configured.
    let rejects = Request::get("/v1/tables/employees/rejects?limit=5")
        .header("x-api-key", "test-key")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&h.app, rejects).await.0,
        StatusCode::SERVICE_UNAVAILABLE
    );
    let bad_table = Request::get("/v1/tables/bad%20name/rejects")
        .header("x-api-key", "test-key")
        .body(Body::empty())
        .unwrap();
    assert_eq!(
        send(&h.app, bad_table).await.0,
        StatusCode::UNPROCESSABLE_ENTITY
    );
}

#[tokio::test]
async fn rate_limit_answers_429() {
    let h = harness(Some("k"), 2).await;
    wait_ready(&h.app).await;
    let mut codes = vec![];
    for _ in 0..4 {
        codes.push(send(&h.app, post("/query", &json!({}), Some("k"))).await);
    }
    assert_eq!(codes[0].0, StatusCode::OK);
    let limited = codes
        .iter()
        .find(|c| c.0 == StatusCode::TOO_MANY_REQUESTS)
        .expect("a 429");
    assert!(limited.1.contains_key("retry-after"));
}

#[tokio::test]
async fn missing_data_fails_closed() {
    let key = InternalKey::random();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let settings = cdq_query::Settings {
        grpc_addr: addr.to_string(),
        data_file: "/definitely/missing.csv".into(),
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
    };
    tokio::spawn(cdq_query::serve(
        settings,
        key.clone(),
        listener,
        std::future::pending(),
    ));
    let mut s = harness(None, 100).await;
    // Point a fresh gateway at the empty query service.
    let gw = Settings {
        query_url: format!("http://{addr}"),
        ..test_settings()
    };
    s.app = cdq_gateway::router(cdq_gateway::build_state(gw, key).await.unwrap());
    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
    let (status, _, body) =
        send(&s.app, Request::get("/health").body(Body::empty()).unwrap()).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, json!({"status": "unhealthy"}));
    let (status, _, body) = send(&s.app, post("/query", &json!({}), None)).await;
    assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(body, json!({"detail": "Data is not available"}));
}

fn test_settings() -> Settings {
    Settings {
        bind: "127.0.0.1:0".into(),
        legacy_api_key: None,
        legacy_scopes: vec![cdq_common::Scope::Read],
        database_url: None,
        db_max_connections: 1,
        query_url: String::new(),
        catalog_url: None,
        quality_url: None,
        ask_url: None,
        agents_url: None,
        ask_rate_per_minute: 20,
        ask_rate_burst: 5,
        grpc_timeout_ms: 5_000,
        allowed_origins: vec![],
        rate_per_minute: 60,
        rate_burst: 100,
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
    }
}

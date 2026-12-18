//! The CLI's client against a fake gateway.

use axum::{
    Json, Router,
    extract::State,
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Redirect},
    routing::{get, post},
};
use cdq_cli::{Client, Page, ServerError};
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

#[derive(Clone, Default)]
struct Seen {
    bodies: Arc<Mutex<Vec<Value>>>,
    keys: Arc<Mutex<Vec<Option<String>>>>,
}

async fn ask(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> impl IntoResponse {
    seen.keys.lock().unwrap().push(
        headers
            .get("x-api-key")
            .and_then(|v| v.to_str().ok())
            .map(String::from),
    );
    seen.bodies.lock().unwrap().push(body.clone());
    if body["question"].as_str() == Some("drop it") {
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(
                json!({"detail": "The question could not be answered safely: only SELECT", "reason": "not_select"}),
            ),
        );
    }
    let offset = body["offset"].as_u64().unwrap_or(0);
    let limit = body["limit"].as_u64().unwrap_or(20);
    let total = 3u64;
    let rows: Vec<Value> = (offset..total.min(offset + limit))
        .map(|i| json!({"id": i + 1}))
        .collect();
    let returned = rows.len() as u64;
    (
        StatusCode::OK,
        Json(json!({
            "sql": "SELECT id FROM employees ORDER BY id LIMIT 1000",
            "columns": ["id"],
            "data": rows,
            "metadata": {"total_matches": total, "returned": returned, "limit": limit, "offset": offset,
                         "has_more": offset + returned < total, "capped": false},
            "masked_columns": [],
        })),
    )
}

async fn serve() -> (String, Seen) {
    let seen = Seen::default();
    let app = Router::new()
        .route("/v1/ask", post(ask))
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route(
            "/moved",
            get(|| async { Redirect::temporary("http://example.invalid/") }),
        )
        .with_state(seen.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (format!("http://{addr}"), seen)
}

#[tokio::test]
async fn asks_and_pages_with_the_returned_sql() {
    let (url, seen) = serve().await;
    let client = Client::new(url::Url::parse(&url).unwrap(), Some("k1".into())).unwrap();
    let first = client.ask("list ids", 2).await.unwrap();
    let page = Page::of(&first).unwrap();
    assert_eq!(page.returned, 2);
    assert!(page.has_more);
    let second = client.sql(&page.sql, 2, page.next_offset()).await.unwrap();
    assert_eq!(second["data"], json!([{"id": 3}]));
    assert!(!Page::of(&second).unwrap().has_more);

    let bodies = seen.bodies.lock().unwrap().clone();
    assert_eq!(bodies[0], json!({"question": "list ids", "limit": 2}));
    assert_eq!(
        bodies[1]["sql"],
        "SELECT id FROM employees ORDER BY id LIMIT 1000"
    );
    assert_eq!(bodies[1]["offset"], 2);
    assert!(
        seen.keys
            .lock()
            .unwrap()
            .iter()
            .all(|k| k.as_deref() == Some("k1"))
    );
}

#[tokio::test]
async fn refusals_carry_the_reason() {
    let (url, _) = serve().await;
    let client = Client::new(url::Url::parse(&url).unwrap(), None).unwrap();
    let err = client.ask("drop it", 20).await.unwrap_err();
    let err = err.downcast::<ServerError>().unwrap();
    assert_eq!(err.status, 422);
    assert_eq!(err.reason.as_deref(), Some("not_select"));
    assert!(err.message.contains("only SELECT"));
}

#[tokio::test]
async fn redirects_are_not_followed() {
    let (url, _) = serve().await;
    let client = Client::new(url::Url::parse(&url).unwrap(), Some("secret".into())).unwrap();
    let err = client.get("/moved").await.unwrap_err();
    let err = err.downcast::<ServerError>().unwrap();
    assert_eq!(err.status, 307);
    assert!(client.get("/health").await.unwrap()["status"] == "ok");
}

#[tokio::test]
async fn an_unreachable_server_is_a_plain_error() {
    let client = Client::new(url::Url::parse("http://127.0.0.1:9").unwrap(), None).unwrap();
    let err = client.get("/health").await.unwrap_err().to_string();
    assert_eq!(err, "could not connect to the server");
}

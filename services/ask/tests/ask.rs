//! The ask service end to end: a real query service, and models behind
//! fake HTTP servers.

mod common;

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::extract::State;
use axum::http::HeaderMap;
use axum::routing::post;
use serde_json::{Value, json};
use tonic::Code;

#[tokio::test]
async fn answers_a_question_and_pages_with_the_returned_sql() {
    let model = Arc::new(common::Scripted::default());
    let mut h = common::start(model.clone()).await;
    common::ready(&mut h).await;

    model.set("```sql\nSELECT department, count(*) AS employees FROM employees GROUP BY department ORDER BY employees DESC, department;\n```");
    let answer = h
        .question("How many people work in each department?", false)
        .await
        .unwrap();
    assert_eq!(answer.model, "scripted/test");
    assert!(answer.sql.ends_with("LIMIT 1000"), "{}", answer.sql);
    assert_eq!(answer.columns, vec!["department", "employees"]);
    let rows = common::rows(&answer);
    assert_eq!(
        rows[0],
        json!({"department": "Engineering", "employees": 11})
    );
    assert_eq!(answer.total_rows as usize, rows.len());

    // The prompt names the masked column and holds the question once.
    let prompts = model.prompts.lock().unwrap().clone();
    let (system, user) = prompts.last().unwrap();
    assert!(system.contains("- name VARCHAR (personal data"));
    assert!(system.contains("values: 'Engineering'"));
    assert!(user.contains("How many people work in each department?"));

    // Paging through the returned SQL needs no model.
    let request = h.request(
        cdq_contracts::ask::v1::AskRequest {
            question: None,
            sql: Some(answer.sql.clone()),
            limit: 1,
            offset: 1,
        },
        false,
    );
    let page = h.client.ask(request).await.unwrap().into_inner();
    assert_eq!(page.model, "");
    assert_eq!(common::rows(&page).len(), 1);
    assert_eq!(page.total_rows, answer.total_rows);
}

#[tokio::test]
async fn refuses_bad_requests() {
    let model = Arc::new(common::Scripted::default());
    let mut h = common::start(model.clone()).await;
    common::ready(&mut h).await;
    // A model that declines is a refusal, not an error.
    model.set("REFUSE");
    let status = h.question("delete every row", false).await.unwrap_err();
    assert_eq!(status.code(), Code::FailedPrecondition);
    assert_eq!(
        status
            .metadata()
            .get(cdq_sqlguard::REFUSAL_METADATA)
            .unwrap(),
        "not_select"
    );
    let status = h.question("   ", false).await.unwrap_err();
    assert_eq!(status.code(), Code::InvalidArgument);
    let request = h.request(
        cdq_contracts::ask::v1::AskRequest {
            question: Some("a".into()),
            sql: Some("SELECT 1".into()),
            limit: 10,
            offset: 0,
        },
        false,
    );
    assert_eq!(
        h.client.ask(request).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    let request = h.request(
        cdq_contracts::ask::v1::AskRequest {
            question: Some("a".into()),
            sql: None,
            limit: 0,
            offset: 0,
        },
        false,
    );
    assert_eq!(
        h.client.ask(request).await.unwrap_err().code(),
        Code::InvalidArgument
    );
    // A token for another audience is refused.
    let mut request = tonic::Request::new(cdq_contracts::ask::v1::AskRequest {
        question: Some("a".into()),
        sql: None,
        limit: 10,
        offset: 0,
    });
    request = h.key.attach(request, &common::ctx(false), "query").unwrap();
    assert_eq!(
        h.client.ask(request).await.unwrap_err().code(),
        Code::Unauthenticated
    );
}

#[tokio::test]
async fn no_model_leaves_the_sql_path_working() {
    let mut h = common::start(Arc::new(cdq_ask::NoModel)).await;
    common::ready(&mut h).await;
    let status = h.question("How many employees?", false).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    let answer = h
        .sql("SELECT count(*) AS n FROM employees", false)
        .await
        .unwrap();
    assert_eq!(common::rows(&answer), vec![json!({"n": 20})]);
}

/// Each call the fake model got: its authorization header and body.
type Calls = Arc<Mutex<Vec<(Option<String>, Value)>>>;

#[derive(Clone, Default)]
struct Seen(Calls);

async fn ollama(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    seen.0.lock().unwrap().push((auth, body));
    Json(
        json!({"message": {"role": "assistant", "content": "SELECT count(*) AS n FROM employees WHERE lower(status) = 'active'"}}),
    )
}

async fn openai(
    State(seen): State<Seen>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Json<Value> {
    let auth = headers
        .get("authorization")
        .and_then(|v| v.to_str().ok())
        .map(String::from);
    seen.0.lock().unwrap().push((auth, body));
    Json(
        json!({"choices": [{"message": {"role": "assistant", "content": "SELECT max(project_hours) AS most FROM employees"}}]}),
    )
}

async fn fake_server(seen: Seen) -> String {
    let app = axum::Router::new()
        .route("/api/chat", post(ollama))
        .route("/v1/chat/completions", post(openai))
        .with_state(seen);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{addr}")
}

#[tokio::test]
async fn talks_to_ollama_and_openai_compatible_servers() {
    let seen = Seen::default();
    let base = fake_server(seen.clone()).await;
    let timeout = std::time::Duration::from_secs(5);

    let ollama =
        cdq_ask::HttpModel::new(cdq_ask::Api::Ollama, &base, "llama3", None, timeout).unwrap();
    let mut h = common::start(Arc::new(ollama)).await;
    common::ready(&mut h).await;
    let answer = h
        .question("How many active employees?", false)
        .await
        .unwrap();
    assert_eq!(answer.model, "ollama/llama3");
    assert_eq!(common::rows(&answer), vec![json!({"n": 18})]);
    {
        let seen = seen.0.lock().unwrap();
        let (auth, body) = seen.last().unwrap();
        assert!(auth.is_none());
        assert_eq!(body["model"], "llama3");
        assert_eq!(body["stream"], false);
        assert_eq!(body["messages"][0]["role"], "system");
    }

    let openai = cdq_ask::HttpModel::new(
        cdq_ask::Api::OpenAi,
        &format!("{base}/v1"),
        "some-model",
        Some("test-key".into()),
        timeout,
    )
    .unwrap();
    let mut h = common::start(Arc::new(openai)).await;
    common::ready(&mut h).await;
    let answer = h.question("Most project hours?", false).await.unwrap();
    assert_eq!(answer.model, "openai-compatible/some-model");
    assert_eq!(common::rows(&answer), vec![json!({"most": 200})]);
    let seen = seen.0.lock().unwrap();
    let (auth, body) = seen.last().unwrap();
    assert_eq!(auth.as_deref(), Some("Bearer test-key"));
    assert_eq!(body["temperature"], 0);
}

#[tokio::test]
async fn an_unreachable_model_is_unavailable() {
    let model = cdq_ask::HttpModel::new(
        cdq_ask::Api::Ollama,
        "http://127.0.0.1:9",
        "llama3",
        None,
        std::time::Duration::from_secs(2),
    )
    .unwrap();
    let mut h = common::start(Arc::new(model)).await;
    common::ready(&mut h).await;
    let status = h.question("How many employees?", false).await.unwrap_err();
    assert_eq!(status.code(), Code::Unavailable);
    assert!(!status.message().contains("127.0.0.1"));
}

#[test]
fn settings_build_the_right_model() {
    let mut s = cdq_ask::Settings {
        grpc_addr: String::new(),
        query_url: String::new(),
        provider: "ollama".into(),
        model_url: None,
        model: None,
        api_key: None,
        model_timeout_ms: 1_000,
        grpc_timeout_ms: 1_000,
    };
    assert_eq!(s.build_model().unwrap().label(), "ollama/llama3");
    s.provider = "openai".into();
    assert!(s.build_model().is_err());
    s.model_url = Some("https://models.example/v1".into());
    s.model = Some("m".into());
    assert_eq!(s.build_model().unwrap().label(), "openai-compatible/m");
    s.model_url = Some("https://user:pw@models.example/v1".into());
    assert!(s.build_model().is_err());
    s.provider = "none".into();
    assert_eq!(s.build_model().unwrap().label(), "none");
    s.provider = "other".into();
    assert!(s.build_model().is_err());
}

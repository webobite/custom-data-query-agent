//! A real query service over the sample data, an ask service in front of it
//! and a scripted model, all on loopback ports.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

use cdq_ask::{Model, ModelError};
use cdq_common::Scope;
use cdq_common::internal_auth::{AuthContext, InternalKey};
use cdq_contracts::ask::v1::ask_service_client::AskServiceClient;
use tonic::transport::Channel;

/// The sample data the Python server ships with.
pub fn sample_csv() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../mcp-server-python/data/sample_data.csv")
}

/// A model that answers whatever it was told to and keeps every prompt.
#[derive(Default)]
pub struct Scripted {
    pub reply: Mutex<String>,
    pub prompts: Mutex<Vec<(String, String)>>,
}

impl Scripted {
    pub fn set(&self, reply: &str) {
        *self.reply.lock().unwrap() = reply.to_string();
    }
}

#[async_trait::async_trait]
impl Model for Scripted {
    fn label(&self) -> String {
        "scripted/test".into()
    }
    async fn complete(&self, system: &str, user: &str) -> Result<String, ModelError> {
        self.prompts
            .lock()
            .unwrap()
            .push((system.to_string(), user.to_string()));
        Ok(self.reply.lock().unwrap().clone())
    }
}

pub struct Harness {
    pub client: AskServiceClient<Channel>,
    pub key: InternalKey,
}

pub async fn start(model: Arc<dyn Model>) -> Harness {
    let key = InternalKey::random();
    let query_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let query_addr = query_listener.local_addr().unwrap();
    let query_settings = cdq_query::Settings {
        grpc_addr: query_addr.to_string(),
        data_file: sample_csv(),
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
        query_listener,
        std::future::pending(),
    ));

    let ask_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ask_addr = ask_listener.local_addr().unwrap();
    let settings = cdq_ask::Settings {
        grpc_addr: ask_addr.to_string(),
        query_url: format!("http://{query_addr}"),
        provider: "none".into(),
        model_url: None,
        model: None,
        api_key: None,
        model_timeout_ms: 5_000,
        grpc_timeout_ms: 5_000,
    };
    tokio::spawn(cdq_ask::serve_with_model(
        settings,
        model,
        key.clone(),
        ask_listener,
        std::future::pending(),
    ));

    // Wait for both services to answer.
    let channel = tonic::transport::Endpoint::from_shared(format!("http://{ask_addr}"))
        .unwrap()
        .connect_lazy();
    let client = AskServiceClient::new(channel);
    Harness { client, key }
}

pub fn ctx(admin: bool) -> AuthContext {
    let mut scopes = vec![Scope::Read];
    if admin {
        scopes.push(Scope::Admin);
    }
    AuthContext {
        tenant_id: "default".into(),
        subject: "test-key".into(),
        scopes,
    }
}

impl Harness {
    pub fn request<T>(&self, message: T, admin: bool) -> tonic::Request<T> {
        self.key
            .attach(tonic::Request::new(message), &ctx(admin), cdq_ask::AUDIENCE)
            .unwrap()
    }

    pub async fn question(
        &mut self,
        question: &str,
        admin: bool,
    ) -> Result<cdq_contracts::ask::v1::AskResponse, tonic::Status> {
        let request = self.request(
            cdq_contracts::ask::v1::AskRequest {
                question: Some(question.into()),
                sql: None,
                limit: 100,
                offset: 0,
            },
            admin,
        );
        self.client
            .ask(request)
            .await
            .map(tonic::Response::into_inner)
    }

    pub async fn sql(
        &mut self,
        sql: &str,
        admin: bool,
    ) -> Result<cdq_contracts::ask::v1::AskResponse, tonic::Status> {
        let request = self.request(
            cdq_contracts::ask::v1::AskRequest {
                question: None,
                sql: Some(sql.into()),
                limit: 100,
                offset: 0,
            },
            admin,
        );
        self.client
            .ask(request)
            .await
            .map(tonic::Response::into_inner)
    }
}

/// Retries the first call until the services are up.
pub async fn ready(h: &mut Harness) {
    for _ in 0..100 {
        if h.sql("SELECT count(*) AS n FROM employees", true)
            .await
            .is_ok()
        {
            return;
        }
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
    panic!("services did not start");
}

/// Reads the rows of an answer.
pub fn rows(answer: &cdq_contracts::ask::v1::AskResponse) -> Vec<serde_json::Value> {
    serde_json::from_slice(&answer.rows_json).unwrap()
}

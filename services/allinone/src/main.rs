//! `cdq-allinone`: every service in one process.
//!
//! The query and ask services, and the catalog and quality services when
//! `DATABASE_URL` is set, listen on loopback ports that only this process
//! knows, with a random internal
//! signing key that never leaves it. The gateway serves HTTP on `PORT` and
//! talks to them exactly as it does when they run apart, so the same code is
//! tested both ways. With `NATS_URL` set too, the ingest and lake writer
//! services run here as well, so the whole pipeline fits in one container.
//! With `AGENTS_API_KEY` set too (a key made with `--scopes read,repair`),
//! the repair agents run here and call this gateway with that key.
//!
//! This keeps a free host (one small machine) practical: one container, the
//! same environment variables as the Python server, nothing else to run.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

use std::future::Future;

use cdq_common::internal_auth::InternalKey;
use tokio::net::TcpListener;
use tokio::sync::watch;

fn stopped(rx: &watch::Receiver<bool>) -> impl Future<Output = ()> + Send + 'static {
    let mut rx = rx.clone();
    async move {
        let _ = rx.wait_for(|stop| *stop).await;
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("allinone");
    cdq_common::telemetry::serve_metrics_from_env()?;
    let key = InternalKey::random();
    let (stop_tx, stop_rx) = watch::channel(false);
    let mut tasks = tokio::task::JoinSet::new();

    // Query service on a private loopback port.
    let query_listener = TcpListener::bind("127.0.0.1:0").await?;
    let query_addr = query_listener.local_addr()?;
    let query_settings = cdq_query::Settings::from_env()?;
    tasks.spawn(cdq_query::serve(
        query_settings,
        key.clone(),
        query_listener,
        stopped(&stop_rx),
    ));

    let mut gateway_settings = cdq_gateway::Settings::from_env()?;
    gateway_settings.query_url = format!("http://{query_addr}");

    // Ask service, always: without a model (ASK_MODEL_PROVIDER=none, or a
    // model that cannot be reached) questions answer 503 and everything
    // else, the SQL path of /v1/ask included, keeps working.
    let mut ask_settings = cdq_ask::Settings::from_env()?;
    ask_settings.query_url = format!("http://{query_addr}");
    let ask_listener = TcpListener::bind("127.0.0.1:0").await?;
    gateway_settings.ask_url = Some(format!("http://{}", ask_listener.local_addr()?));
    // A bad model setting turns questions off rather than stopping the server.
    let model = ask_settings.build_model().unwrap_or_else(|err| {
        tracing::error!(error = %format!("{err:#}"), "ask model settings are invalid; questions are off");
        std::sync::Arc::new(cdq_ask::NoModel)
    });
    tracing::info!(model = %model.label(), "ask service starting");
    tasks.spawn(cdq_ask::serve_with_model(
        ask_settings,
        model,
        key.clone(),
        ask_listener,
        stopped(&stop_rx),
    ));

    // Catalog, only with a database.
    if gateway_settings.database_url.is_some() {
        let catalog_settings = cdq_catalog::Settings::from_env()?;
        let catalog_listener = TcpListener::bind("127.0.0.1:0").await?;
        gateway_settings.catalog_url = Some(format!("http://{}", catalog_listener.local_addr()?));
        tasks.spawn(cdq_catalog::serve(
            catalog_settings,
            key.clone(),
            catalog_listener,
            stopped(&stop_rx),
        ));
        let quality_settings = cdq_quality::Settings::from_env()?;
        let quality_listener = TcpListener::bind("127.0.0.1:0").await?;
        gateway_settings.quality_url = Some(format!("http://{}", quality_listener.local_addr()?));
        tasks.spawn(cdq_quality::serve(
            quality_settings,
            key.clone(),
            quality_listener,
            stopped(&stop_rx),
        ));
        if cdq_common::config::env_opt("NATS_URL").is_some() {
            tasks.spawn(cdq_ingest::serve(
                cdq_ingest::Settings::from_env()?,
                stopped(&stop_rx),
            ));
            tasks.spawn(cdq_lakewriter::serve(
                cdq_lakewriter::Settings::from_env()?,
                stopped(&stop_rx),
            ));
        } else {
            tracing::info!("NATS_URL is not set: pipeline runs wait until it is");
        }
        // Repair agents (Phase 4), only with a key made for them. They call
        // this process's own gateway with it.
        if cdq_common::config::env_opt("AGENTS_API_KEY").is_some() {
            let mut agents_settings = cdq_agents::Settings::from_env()?;
            let port = gateway_settings
                .bind
                .rsplit(':')
                .next()
                .unwrap_or("8000")
                .to_string();
            agents_settings.gateway_url = format!("http://127.0.0.1:{port}");
            let agents_listener = TcpListener::bind("127.0.0.1:0").await?;
            gateway_settings.agents_url = Some(format!("http://{}", agents_listener.local_addr()?));
            tasks.spawn(cdq_agents::serve(
                agents_settings,
                key.clone(),
                agents_listener,
                stopped(&stop_rx),
            ));
        }
    } else {
        tracing::info!("DATABASE_URL is not set: pipelines and per-user keys are off");
    }

    let listener = TcpListener::bind(&gateway_settings.bind).await?;
    tracing::info!(addr = %gateway_settings.bind, "all-in-one gateway listening");
    tasks.spawn(cdq_gateway::serve(
        gateway_settings,
        key,
        listener,
        stopped(&stop_rx),
    ));

    // Stop everything on a signal, or when any service ends on its own.
    let result = tokio::select! {
        () = cdq_common::shutdown::signal() => Ok(()),
        Some(done) = tasks.join_next() => match done {
            Ok(Ok(())) => Err(anyhow::anyhow!("a service stopped unexpectedly")),
            Ok(Err(err)) => Err(err),
            Err(err) => Err(err.into()),
        },
    };
    let _ = stop_tx.send(true);
    let drain = async { while tasks.join_next().await.is_some() {} };
    if tokio::time::timeout(std::time::Duration::from_secs(10), drain)
        .await
        .is_err()
    {
        tracing::warn!("services did not stop within 10 seconds");
    }
    cdq_common::telemetry::shutdown();
    result
}

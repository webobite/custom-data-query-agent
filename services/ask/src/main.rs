//! `cdq-ask`: runs the ask service on its own.

use cdq_common::internal_auth::InternalKey;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("ask");
    cdq_common::telemetry::serve_metrics_from_env()?;
    let settings = cdq_ask::Settings::from_env()?;
    let key = InternalKey::from_env()?;
    let listener = tokio::net::TcpListener::bind(&settings.grpc_addr).await?;
    tracing::info!(addr = %settings.grpc_addr, model = %settings.model_label(), "ask service listening");
    let result = cdq_ask::serve(settings, key, listener, cdq_common::shutdown::signal()).await;
    cdq_common::telemetry::shutdown();
    result
}

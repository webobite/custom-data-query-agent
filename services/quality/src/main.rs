//! `cdq-quality`: runs the quality service on its own.

use cdq_common::internal_auth::InternalKey;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("quality");
    let settings = cdq_quality::Settings::from_env()?;
    let key = InternalKey::from_env()?;
    let listener = tokio::net::TcpListener::bind(&settings.grpc_addr).await?;
    tracing::info!(addr = %settings.grpc_addr, "quality service listening");
    cdq_quality::serve(settings, key, listener, cdq_common::shutdown::signal()).await
}

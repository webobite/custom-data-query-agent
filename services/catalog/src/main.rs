//! `cdq-catalog`: runs the catalog service on its own.

use cdq_common::internal_auth::InternalKey;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("catalog");
    let settings = cdq_catalog::Settings::from_env()?;
    let key = InternalKey::from_env()?;
    let listener = tokio::net::TcpListener::bind(&settings.grpc_addr).await?;
    tracing::info!(addr = %settings.grpc_addr, "catalog service listening");
    cdq_catalog::serve(settings, key, listener, cdq_common::shutdown::signal()).await
}

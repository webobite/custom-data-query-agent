//! `cdq-query`: runs the query service on its own.

use cdq_common::internal_auth::InternalKey;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("query");
    let settings = cdq_query::Settings::from_env()?;
    let key = InternalKey::from_env()?;
    let listener = tokio::net::TcpListener::bind(&settings.grpc_addr).await?;
    tracing::info!(addr = %settings.grpc_addr, "query service listening");
    cdq_query::serve(settings, key, listener, cdq_common::shutdown::signal()).await
}

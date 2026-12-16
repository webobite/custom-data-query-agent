//! `cdq-ingest`: runs the ingest service on its own.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("ingest");
    cdq_common::telemetry::serve_metrics_from_env()?;
    let settings = cdq_ingest::Settings::from_env()?;
    let result = cdq_ingest::serve(settings, cdq_common::shutdown::signal()).await;
    cdq_common::telemetry::shutdown();
    result
}

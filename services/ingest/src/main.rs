//! `cdq-ingest`: runs the ingest service on its own.

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("ingest");
    let settings = cdq_ingest::Settings::from_env()?;
    cdq_ingest::serve(settings, cdq_common::shutdown::signal()).await
}

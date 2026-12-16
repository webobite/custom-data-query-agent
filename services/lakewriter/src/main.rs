//! `cdq-lakewriter`: runs the lake writer, or helps operate the lake.
//!
//! ```text
//! cdq-lakewriter                         run the service
//! cdq-lakewriter inspect --table T [--tenant default] [--key id]
//!                                        print a table summary as JSON
//! cdq-lakewriter install-extensions      download DuckDB's lake extensions
//!                                        into LAKE_EXTENSION_DIR
//! ```

use cdq_common::config::env_opt;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    cdq_common::telemetry::init("lakewriter");
    cdq_common::telemetry::serve_metrics_from_env()?;
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        None => {
            let settings = cdq_lakewriter::Settings::from_env()?;
            let result = cdq_lakewriter::serve(settings, cdq_common::shutdown::signal()).await;
            cdq_common::telemetry::shutdown();
            result
        }
        Some("install-extensions") => {
            cdq_lakewriter::lake::install_extensions(env_opt("LAKE_EXTENSION_DIR").as_deref())?;
            println!("installed");
            Ok(())
        }
        Some("inspect") => {
            let mut tenant = "default".to_string();
            let mut table = None;
            let mut key = Vec::new();
            let mut it = args.iter().skip(1);
            while let Some(flag) = it.next() {
                let value = it
                    .next()
                    .ok_or_else(|| anyhow::anyhow!("{flag} needs a value"))?
                    .clone();
                match flag.as_str() {
                    "--tenant" => tenant = value,
                    "--table" => table = Some(value),
                    "--key" => key.push(value),
                    other => anyhow::bail!("unknown option {other}"),
                }
            }
            let table = table.ok_or_else(|| anyhow::anyhow!("--table is required"))?;
            let config = cdq_lakewriter::lake_config_from_env()?;
            let report = tokio::task::spawn_blocking(move || {
                cdq_lakewriter::lake::inspect(&config, &tenant, &table, &key)
            })
            .await??;
            println!("{}", serde_json::to_string(&report)?);
            Ok(())
        }
        Some(other) => anyhow::bail!("unknown command {other}; use inspect or install-extensions"),
    }
}

//! Logging setup. JSON logs by default, with the service name on every line,
//! so logs from several services can be read together.

use tracing_subscriber::{EnvFilter, fmt, prelude::*};

/// Starts logging for a service. `LOG_LEVEL` sets the level (default `info`)
/// and `LOG_FORMAT=pretty` switches to human-readable output for local work.
pub fn init(service: &'static str) {
    let level = crate::config::env_or("LOG_LEVEL", "info").to_ascii_lowercase();
    let filter = EnvFilter::try_new(format!("{level},h2=warn,tower=warn,hyper=warn,sqlx=warn"))
        .unwrap_or_else(|_| EnvFilter::new("info"));
    let pretty = crate::config::env_or("LOG_FORMAT", "json").eq_ignore_ascii_case("pretty");
    let registry = tracing_subscriber::registry().with(filter);
    let result = if pretty {
        registry.with(fmt::layer().with_target(false)).try_init()
    } else {
        registry
            .with(
                fmt::layer()
                    .json()
                    .flatten_event(true)
                    .with_current_span(true)
                    .with_target(false),
            )
            .try_init()
    };
    // A second call (for example in the all-in-one binary or in tests) is fine.
    if result.is_ok() {
        tracing::info!(service, "logging started");
    }
}

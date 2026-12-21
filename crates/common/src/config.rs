//! Small helpers for reading settings from the environment.
//!
//! Every setting a service reads is listed in its own `Settings` type and in
//! `docs/configuration.md`. Providers (Postgres host, NATS host, later the
//! object store and the model) are chosen by URL and settings only, so moving
//! from Render or Synadia to AWS or GCP changes configuration, not code.

use std::str::FromStr;

/// Reads a string setting, or `None` when it is unset or blank.
pub fn env_opt(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Reads a string setting with a default.
pub fn env_or(name: &str, default: &str) -> String {
    env_opt(name).unwrap_or_else(|| default.to_string())
}

/// Reads a true/false setting. `1`, `true`, `yes` and `on` count as true.
pub fn env_flag(name: &str, default: bool) -> bool {
    match env_opt(name) {
        None => default,
        Some(v) => matches!(v.to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"),
    }
}

/// Reads and parses a setting, failing with a clear message when it does not parse.
pub fn env_parse<T>(name: &str, default: T) -> anyhow::Result<T>
where
    T: FromStr,
    T::Err: std::fmt::Display,
{
    match env_opt(name) {
        None => Ok(default),
        Some(v) => v
            .parse::<T>()
            .map_err(|e| anyhow::anyhow!("setting {name} is not valid: {e}")),
    }
}

/// Splits a comma-separated setting into trimmed, non-empty items.
pub fn env_list(name: &str) -> Vec<String> {
    env_opt(name)
        .map(|v| {
            v.split(',')
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flag_defaults_when_unset() {
        assert!(env_flag("CDQ_TEST_UNSET_FLAG_X", true));
        assert!(!env_flag("CDQ_TEST_UNSET_FLAG_X", false));
    }
}

//! Single-team or multi-tenant mode, chosen by the `TENANCY_MODE` setting.
//!
//! Every table, event and (later) lake path carries a tenant id from day one.
//! In single-team mode every key belongs to one tenant, `DEFAULT_TENANT`
//! (default `default`). In multi-tenant mode the tenant comes from the key's
//! record. It never comes from a request body.

use std::fmt;
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TenancyMode {
    Single,
    Multi,
}

impl FromStr for TenancyMode {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "single" | "single-team" | "single_team" => Ok(Self::Single),
            "multi" | "multi-tenant" | "multi_tenant" => Ok(Self::Multi),
            other => Err(format!(
                "unknown tenancy mode {other:?}; use single or multi"
            )),
        }
    }
}

impl fmt::Display for TenancyMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Single => "single",
            Self::Multi => "multi",
        })
    }
}

/// Tenancy settings shared by the gateway and the services.
#[derive(Debug, Clone)]
pub struct Tenancy {
    pub mode: TenancyMode,
    pub default_tenant: String,
}

impl Tenancy {
    pub fn from_env() -> anyhow::Result<Self> {
        let mode = crate::config::env_parse("TENANCY_MODE", TenancyMode::Single)?;
        let default_tenant = crate::config::env_or("DEFAULT_TENANT", "default");
        anyhow::ensure!(
            is_valid_tenant_id(&default_tenant),
            "DEFAULT_TENANT must be 1 to 63 lower-case letters, digits or dashes"
        );
        Ok(Self {
            mode,
            default_tenant,
        })
    }
}

/// Tenant ids appear in NATS subjects and storage prefixes, so they are kept
/// to a safe alphabet: lower-case letters, digits and dashes.
pub fn is_valid_tenant_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 63
        && !id.starts_with('-')
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_modes() {
        assert_eq!(
            "single".parse::<TenancyMode>().unwrap(),
            TenancyMode::Single
        );
        assert_eq!(
            "Multi-Tenant".parse::<TenancyMode>().unwrap(),
            TenancyMode::Multi
        );
        assert!("both".parse::<TenancyMode>().is_err());
    }

    #[test]
    fn tenant_ids_are_subject_safe() {
        assert!(is_valid_tenant_id("default"));
        assert!(is_valid_tenant_id("acme-01"));
        assert!(!is_valid_tenant_id(""));
        assert!(!is_valid_tenant_id("a.b"));
        assert!(!is_valid_tenant_id("a>"));
        assert!(!is_valid_tenant_id("Acme"));
        assert!(!is_valid_tenant_id("-x"));
    }
}

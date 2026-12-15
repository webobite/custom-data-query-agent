//! Pieces every service shares.

pub mod config;
pub mod db;
pub mod internal_auth;
pub mod shutdown;
pub mod telemetry;
pub mod tenancy;

pub use internal_auth::{AuthContext, Scope};
pub use tenancy::TenancyMode;

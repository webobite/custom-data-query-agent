//! Pieces every service shares.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]

pub mod config;
pub mod db;
pub mod faults;
pub mod grpc;
pub mod internal_auth;
pub mod pipeline;
pub mod shutdown;
pub mod telemetry;
pub mod tenancy;

pub use internal_auth::{AuthContext, Scope};
pub use tenancy::TenancyMode;

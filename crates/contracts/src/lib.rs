//! Generated protobuf types and gRPC stubs for every service.
//!
//! The `.proto` files under `proto/` are the source of truth. CI runs
//! `buf lint` and `buf breaking` on them, so a change that would break another
//! service fails the build.

#![doc(
    html_logo_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg",
    html_favicon_url = "https://raw.githubusercontent.com/webobite/pipewright/main/docs/assets/logo.svg"
)]
#![allow(clippy::all, missing_docs)]

pub mod query {
    pub mod v1 {
        tonic::include_proto!("cdq.query.v1");
    }
}

pub mod catalog {
    pub mod v1 {
        tonic::include_proto!("cdq.catalog.v1");
    }
}

pub mod events {
    pub mod v1 {
        tonic::include_proto!("cdq.events.v1");
    }
}

pub mod quality {
    pub mod v1 {
        tonic::include_proto!("cdq.quality.v1");
    }
}

pub mod ask {
    pub mod v1 {
        tonic::include_proto!("cdq.ask.v1");
    }
}

pub mod agents {
    pub mod v1 {
        tonic::include_proto!("cdq.agents.v1");
    }
}

pub use prost;
pub use prost_types;

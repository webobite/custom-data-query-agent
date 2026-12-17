//! Compiles the .proto files with protox, a protobuf compiler written in
//! Rust, so building the workspace needs no protoc install.

use std::path::PathBuf;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let root = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../proto");
    let files = [
        "cdq/query/v1/query.proto",
        "cdq/catalog/v1/catalog.proto",
        "cdq/events/v1/events.proto",
        "cdq/quality/v1/quality.proto",
        "cdq/ask/v1/ask.proto",
        "cdq/agents/v1/agents.proto",
    ];
    for file in &files {
        println!("cargo:rerun-if-changed={}", root.join(file).display());
    }
    let descriptors = protox::compile(files, [&root])?;
    tonic_prost_build::configure()
        .build_server(true)
        .build_client(true)
        .compile_fds(descriptors)?;
    Ok(())
}

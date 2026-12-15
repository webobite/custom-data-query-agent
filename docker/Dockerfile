# syntax=docker/dockerfile:1.7
#
# One Dockerfile for every Rust service. Pick one with --build-arg SERVICE=...
#   allinone (default), gateway, query, catalog
#
#   docker build -f docker/Dockerfile --build-arg SERVICE=gateway -t cdq-gateway .
#
# Behind a TLS-inspecting proxy, pass its CA as a build secret:
#   --secret id=ca,src=/path/to/ca.crt

ARG RUST_VERSION=1.94
FROM rust:${RUST_VERSION}-bookworm AS build
ARG SERVICE=allinone
WORKDIR /src
COPY Cargo.toml Cargo.lock buf.yaml ./
COPY proto ./proto
COPY crates ./crates
COPY services ./services
RUN --mount=type=secret,id=ca,required=false \
    --mount=type=cache,target=/usr/local/cargo/registry \
    --mount=type=cache,target=/src/target \
    if [ -f /run/secrets/ca ]; then export CARGO_HTTP_CAINFO=/run/secrets/ca; fi; \
    cargo build --release --locked -p "cdq-${SERVICE}" --bin "cdq-${SERVICE}" \
    && install -D "target/release/cdq-${SERVICE}" /out/service

# distroless/cc has the C and C++ runtimes DuckDB needs, no shell and no
# package manager, and runs as an unprivileged user.
FROM gcr.io/distroless/cc-debian12:nonroot
WORKDIR /app
COPY --from=build /out/service /app/service
COPY mcp-server-python/data /app/data
ENV DATA_FILE_PATH=/app/data/sample_data.csv \
    PORT=8000 \
    LOG_FORMAT=json
USER nonroot
EXPOSE 8000
ENTRYPOINT ["/app/service"]

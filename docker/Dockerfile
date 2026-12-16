# syntax=docker/dockerfile:1.7
#
# One Dockerfile for every Rust service. Pick one with --build-arg SERVICE=...
#   allinone (default), gateway, query, ask, catalog, ingest, quality, lakewriter,
#   agents
#
#   docker build -f docker/Dockerfile --build-arg SERVICE=gateway -t cdq-gateway .
#
# Behind a TLS-inspecting proxy, pass its CA as a build secret:
#   --secret id=ca,src=/path/to/ca.crt

ARG RUST_VERSION=1.95
FROM rust:${RUST_VERSION}-bookworm AS build
ARG SERVICE=allinone
ARG TARGETARCH
# Must match the DuckDB version the duckdb crate bundles (see .cargo/config.toml).
ARG DUCKDB_VERSION=v2.0.1
WORKDIR /src
# The lake writer loads DuckDB's ducklake, postgres and httpfs extensions.
# They are fetched here so the running service never downloads code.
RUN mkdir -p /out/extensions /out/data \
    && if [ "$SERVICE" = lakewriter ] || [ "$SERVICE" = allinone ]; then \
         arch="linux_${TARGETARCH:-amd64}"; \
         dir="/out/extensions/${DUCKDB_VERSION}/${arch}"; mkdir -p "$dir"; \
         for ext in ducklake postgres_scanner httpfs; do \
           curl -fsSL "https://extensions.duckdb.org/${DUCKDB_VERSION}/${arch}/${ext}.duckdb_extension.gz" \
             | gunzip > "$dir/${ext}.duckdb_extension" || exit 1; \
         done; \
       fi
COPY Cargo.toml Cargo.lock buf.yaml ./
COPY .cargo ./.cargo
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
COPY --from=build /out/extensions /app/duckdb-extensions
COPY --from=build --chown=65532:65532 /out/data /data
COPY mcp-server-python/data /app/data
# FILE_SOURCE_ROOT is the only folder file sources may read. STORAGE_URL is
# where staged batches and lake files go; mount a volume there, or point it
# at a bucket (s3://... or gs://...).
ENV DATA_FILE_PATH=/app/data/sample_data.csv \
    FILE_SOURCE_ROOT=/app/data \
    STORAGE_URL=/data \
    LAKE_EXTENSION_DIR=/app/duckdb-extensions \
    PORT=8000 \
    LOG_FORMAT=json
USER nonroot
EXPOSE 8000
ENTRYPOINT ["/app/service"]

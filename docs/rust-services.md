# Rust services

The Rust rebuild runs beside the Python server in this repository. Phase 0
adds the foundations: a gateway that serves the same API as the Python
server, a query service, a catalog for sources and pipelines, NATS events
through an outbox, and the all-in-one binary. The Python server stays the
deployed one until the Rust gateway has passed the parity check in CI and you
choose to switch.

## Layout

```
proto/cdq/                 gRPC and event contracts (checked by buf in CI)
crates/contracts           generated Rust code for the contracts
crates/common              settings, logging, tenancy, internal tokens, database setup
crates/outbox              transactional outbox, relay to NATS JetStream, processed-event table
services/query             DuckDB over the data file; gRPC only
services/catalog           sources, pipelines and run records in Postgres; publishes run.requested.<tenant>
services/gateway           the only public service: HTTP API, API keys, scopes, rate limits
services/allinone          every service in one process
parity/                    runs the unchanged Python test suite against the Rust services
docker/Dockerfile          one image recipe for every service (--build-arg SERVICE=...)
docker-compose.yml         local Postgres, NATS and the services
```

## How the pieces talk

Only the gateway is reachable from outside. After it checks a caller's API
key, it signs a 60-second token (HMAC-SHA256) that names the tenant, the
caller and the scopes, and sends it with each gRPC call. The query and
catalog services refuse any call without a valid token for their own name,
so reaching them directly does nothing. Every service needs the same
`INTERNAL_TOKEN_SECRET`; the all-in-one binary makes a random one at start.

When a run is requested, the catalog writes the run row and the
`run.requested.<tenant>` event in one database transaction. A relay then
publishes the event to the NATS stream `CDQ_RUNS` with the event id as the
message id, so a resend inside two minutes is dropped by NATS. Consumers
record each event id they handle, so a repeat is skipped. Nothing listens
for these events until Phase 1.

## Run it locally

Without a database (same as the Python server):

```bash
cargo run --bin cdq-allinone          # http://localhost:8000
curl localhost:8000/health
```

With Postgres and NATS:

```bash
cp .env.example .env                  # set INTERNAL_TOKEN_SECRET (openssl rand -hex 32)
docker compose up --build             # gateway on http://localhost:8000
docker compose exec gateway /app/service keys create --user you --scopes read,run,admin
```

Run the tests:

```bash
cargo test --workspace
# The outbox test needs Postgres and NATS:
docker compose up -d postgres nats
TEST_DATABASE_URL=postgres://cdq:cdq-local-only@localhost:5432/cdq \
TEST_NATS_URL=nats://localhost:4222 cargo test -p cdq-outbox
# The Python suite against Rust (needs the Python dev requirements):
cargo build --bins && parity/run.sh split && parity/run.sh allinone
```

## API

The gateway serves the Python server's routes unchanged, so the current CLI
works with it: `GET /`, `GET /health`, `GET /schema`, `POST /query`.

New routes:

| Route | Scope | What it does |
| --- | --- | --- |
| `GET /ready` | none | 200 when data is loaded and the database answers |
| `POST /v1/query`, `GET /v1/schema` | read | Same as `/query` and `/schema` |
| `POST /v1/sources` | admin | Register a source: `{"name", "kind": "file"\|"s3"\|"postgres"\|"rest", "settings": {...}}` (no secrets in settings) |
| `POST /v1/pipelines` | admin | Register a pipeline: `{"name", "source_id", "target_table", "write_mode": "append"\|"merge"\|"replace", "primary_key": [...]}` |
| `POST /v1/pipelines/{id}/runs` | run | Request a run; answers 202 with the run record |
| `GET /v1/runs/{id}` | read | A run record |

Keys are sent as `X-API-Key: ...` or `Authorization: Bearer ...`.

## API keys

* `API_KEY` keeps working as before. It acts for the default tenant with the
  scopes in `LEGACY_KEY_SCOPES` (default `read`).
* With `DATABASE_URL` set, each person gets their own key:
  `cdq-gateway keys create --user NAME --scopes read,run,admin [--tenant T] [--label L]`.
  The key is printed once; only an Argon2 hash is stored. `keys list` and
  `keys revoke KEY_ID` manage them. A revoked key stops working within 60
  seconds. Key creation and revocation, and source and pipeline changes, are
  written to `gateway.audit_log`.
* With neither set, the server is open for reading only, as the Python server
  was without `API_KEY`.

## Settings

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `INTERNAL_TOKEN_SECRET` | gateway, query, catalog | required apart | Shared signing secret, at least 32 bytes. Not needed for the all-in-one binary |
| `PORT`, `BIND_ADDR` | gateway, all-in-one | `8000`, `0.0.0.0` | HTTP listen address |
| `API_KEY` | gateway | not set | Legacy shared key |
| `LEGACY_KEY_SCOPES` | gateway | `read` | Scopes for `API_KEY` |
| `DATABASE_URL` | gateway, catalog | not set | Postgres. Each service uses its own schema (`gateway`, `catalog`) and runs its migrations at start |
| `DB_MAX_CONNECTIONS` | gateway, catalog | `5` | Pool size |
| `NATS_URL` | catalog | not set | NATS server. Without it, events wait in the outbox |
| `NATS_CREDS_FILE` or `NATS_CREDS` | catalog | not set | NATS credentials (a Synadia Cloud `.creds` file or its contents) |
| `QUERY_GRPC_URL`, `CATALOG_GRPC_URL` | gateway | `http://127.0.0.1:50051`, not set | Where the services are. Without a catalog, pipeline routes answer 503 |
| `QUERY_GRPC_ADDR`, `CATALOG_GRPC_ADDR` | query, catalog | `0.0.0.0:50051`, `0.0.0.0:50052` | gRPC listen addresses |
| `DATA_FILE_PATH` | query | `mcp-server-python/data/sample_data.csv` | CSV to serve (the image sets `/app/data/sample_data.csv`) |
| `QUERY_TIMEOUT_MS`, `QUERY_MEMORY_LIMIT_MB`, `QUERY_THREADS` | query | `10000`, `512`, `2` | DuckDB limits |
| `TENANCY_MODE` | all | `single` | `single` or `multi`. In single mode every key belongs to `DEFAULT_TENANT` |
| `DEFAULT_TENANT` | all | `default` | Lower-case letters, digits and dashes |
| `RATE_LIMIT_PER_MINUTE`, `RATE_LIMIT_BURST` | gateway | `300`, `100` | Per key, or per address without a key. Answers 429 with `Retry-After` |
| `TRUST_PROXY_HEADERS` | gateway | `false` | Use `X-Forwarded-For` for rate limits; only behind a proxy that sets it (Render does) |
| `ALLOWED_ORIGINS` | gateway | empty | CORS origins |
| `LOG_LEVEL`, `LOG_FORMAT` | all | `info`, `pretty` | `LOG_FORMAT=json` for hosts that collect logs |
| `CDQ_ENABLE_TEST_FAULTS` | gateway | `false` | Only for the parity tests. Never in production |

## Setup that is yours to do

Nothing in Phase 0 needs a paid service or a new account, and nothing has
been created for you. When you want the database and events on a host:

1. **Postgres.** Render's free Postgres works for now (it is deleted 30 days
   after creation unless you upgrade). Put its internal URL in `DATABASE_URL`
   on the services that need it. Moving to GCP Cloud SQL or AWS RDS later
   means changing only `DATABASE_URL`.
2. **NATS.** The Synadia Cloud free plan works. Create the account yourself,
   download a user's `.creds` file, and give its contents to the catalog as
   the `NATS_CREDS` secret, with `NATS_URL=tls://connect.ngs.global`.
3. **Secrets.** Generate `INTERNAL_TOKEN_SECRET` with `openssl rand -hex 32`
   and store it, `DATABASE_URL` and `NATS_CREDS` only as host or GitHub
   secrets, never in the repository.

Deployment (`deploy.yml`, `render.yaml`) still builds and ships the Python
server. Switching Render to the Rust image is a separate, deliberate step
once the parity check is green.

# Rust services

The Rust rebuild runs beside the Python server in this repository. Phase 0
adds the foundations: a gateway that serves the same API as the Python
server, a query service, a catalog for sources and pipelines, NATS events
through an outbox, and the all-in-one binary. The Python server stays the
deployed one until the Rust gateway has passed the parity check in CI and you
choose to switch.

Phase 1 adds the pipeline itself, files first: an ingest service that reads a
source, a quality service that checks every row, and a lake writer that
commits the passing rows to DuckLake tables (Parquet files in a folder or a
bucket, with the table versions kept in Postgres). Each step talks to the
next through NATS events, and each one is safe to stop at any moment.

## Layout

```
proto/cdq/                 gRPC and event contracts (checked by buf in CI)
crates/contracts           generated Rust code for the contracts
crates/common              settings, logging, tenancy, internal tokens, database setup
crates/outbox              transactional outbox, relay to NATS JetStream, consumers, processed-event table
crates/storage             one object store API for a local folder, S3 or GCS
crates/connectors          the Connector trait; the files and S3 connector (CSV and Parquet)
services/query             DuckDB over the data file; gRPC only
services/catalog           sources, pipelines, schedules and run records; publishes run.requested.<tenant>
services/ingest            reads a source and stages the rows as Parquet
services/quality           types and checks the rows (Polars), keeps rejected rows
services/lakewriter        commits passing rows to DuckLake, once per run
services/gateway           the only public service: HTTP API, API keys, scopes, rate limits
services/allinone          every service in one process
parity/                    runs the unchanged Python test suite against the Rust services
pipelines/sample/          the sample CSV as the first pipeline
e2e/run.sh                 the Phase 1 end-to-end check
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
record each event id they handle, so a repeat is skipped.

### A pipeline run

```
gateway -> catalog --run.requested--> ingest --batch.staged--> quality --batch.passed--> lakewriter
              ^                                                                             |
              +------------------------- batch.committed / run.failed ----------------------+
```

1. **Catalog** writes the run and a `run.requested` event that carries the
   whole pipeline spec (source, columns, checks, write mode), so the other
   services need no access to the catalog's tables.
2. **Ingest** builds the source's connector, reads the rows (CSV columns are
   read as text) and writes them to `<tenant>/staging/<run>/raw.parquet` in
   storage, then records the read and sends `batch.staged`.
3. **Quality** turns each column into its declared type, runs the checks as
   Polars expressions and keeps up to 1000 failing rows in `quality.rejects`
   with the checks they failed. If more than `max_reject_fraction` of the rows
   fail (default 0, so any failure), the run fails and nothing reaches the
   lake. Otherwise it writes `passed.parquet` and sends `batch.passed`.
4. **Lake writer** commits the passing rows to `lake.<tenant>.<table>` as one
   DuckLake snapshot tagged with the run id, then sends `batch.committed`.
   `merge` updates rows with the same key and adds new ones, `append` adds,
   `replace` swaps the table's contents.
5. **Catalog** follows the events and moves the run to `staged`, `checked`,
   `committed` or `failed`. A run never moves backwards.

### Why a run lands exactly once

* Each service writes its result and its next event in one Postgres
  transaction, and records the incoming event id there too. A repeated event
  finds the id and is acknowledged without doing the work again.
* Event ids come from the run id and the step, so a step that is redone after
  a crash sends the same id, and NATS drops the copy.
* The lake writer checks for a snapshot tagged with the run before writing,
  so a crash after the lake commit but before its own records does not write
  twice.
* A message is acknowledged only after the work is saved. If a service stops
  first, NATS delivers the message again after `EVENT_ACK_WAIT_SECS`.
* A message that keeps failing is retried with growing pauses; on the last
  delivery (`EVENT_MAX_DELIVER`) the run is marked failed with the reason.

`e2e/run.sh` proves this by stopping each service at seven points mid-run
and checking that every run still lands once.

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
# The lake writer test needs the DuckDB extensions:
LAKE_EXTENSION_DIR=/tmp/duckext cargo run -p cdq-lakewriter -- install-extensions
CDQ_LAKE_TESTS=1 LAKE_EXTENSION_DIR=/tmp/duckext cargo test -p cdq-lakewriter
# The end-to-end check (a fresh NATS each time; it resets the database schemas):
docker compose up -d postgres nats
DATABASE_URL=postgres://cdq:cdq-local-only@localhost:5432/cdq \
LAKE_EXTENSION_DIR=/tmp/duckext e2e/run.sh
```

### The sample pipeline

`pipelines/sample/` turns `mcp-server-python/data/sample_data.csv` into the
`employees` table: typed columns, merged on `id`, with checks that `id` and
`name` are present, `status` is `active` or `on_leave` and `project_hours` is
not negative. With the compose stack running and `LEGACY_KEY_SCOPES=read,run,admin`
in `.env`:

```bash
CDQ_API_KEY=your-api-key pipelines/sample/create.sh
curl -H "X-API-Key: your-api-key" localhost:8000/v1/runs/RUN_ID
docker compose exec lakewriter /app/service inspect --table employees --key id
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
| `POST /v1/pipelines` | admin | Register a pipeline: `{"name", "source_id", "target_table", "write_mode": "append"\|"merge"\|"replace", "primary_key": [...], "schedule": "cron", "columns": {...}, "checks": [...], "max_reject_fraction": 0.0}` |
| `POST /v1/pipelines/{id}/runs` | run | Request a run; answers 202 with the run record |
| `GET /v1/runs/{id}` | read | A run record: status, rows read, loaded and rejected, the error and the lake snapshot |
| `GET /v1/tables/{table}/rejects?run_id=&limit=` | read | Rejected rows with the checks they failed (newest first, at most 1000) |
| `POST /v1/schedules/run-due` | run | Starts every scheduled pipeline whose cron time has come; each due time starts at most one run |

### Pipeline settings

* **Source settings.** `file`: `{"path": "relative/to/FILE_SOURCE_ROOT.csv"}`.
  `s3`: `{"url": "s3://bucket/key.csv"}` or `gs://...`. Both take `"format":
  "csv"|"parquet"`, `"delimiter"` and `"has_header"`. Postgres and REST
  sources arrive in a later phase and are refused for now.
* **Columns.** Name to type: `string`, `bigint`, `double`, `boolean`, `date`,
  `timestamp`. A value that does not convert fails the `type(column)` check.
  Columns not listed are dropped. With no columns at all, every column is
  kept as text.
* **Checks.** `{"check": "not_null", "column": "id"}`, `unique`,
  `accepted_values` (with `"values": [...]`), `range` (with `"min"` and/or
  `"max"`), `max_length` (with `"max"`). A `merge` pipeline also checks that
  its key is present and unique.
* **Schedule.** A five-field cron expression in UTC. The GitHub workflow
  `scheduled-runs.yml` calls `/v1/schedules/run-due` every 15 minutes; a
  missed time runs once when the next call comes.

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
| `INTERNAL_TOKEN_SECRET` | gateway, query, catalog, quality | required apart | Shared signing secret, at least 32 bytes. Not needed for the all-in-one binary |
| `PORT`, `BIND_ADDR` | gateway, all-in-one | `8000`, `0.0.0.0` | HTTP listen address |
| `API_KEY` | gateway | not set | Legacy shared key |
| `LEGACY_KEY_SCOPES` | gateway | `read` | Scopes for `API_KEY` |
| `DATABASE_URL` | gateway, catalog, ingest, quality, lakewriter | not set (required for the pipeline services) | Postgres. Each service uses its own schema and runs its migrations at start |
| `DB_MAX_CONNECTIONS` | gateway, catalog | `5` | Pool size |
| `NATS_URL` | catalog, ingest, quality, lakewriter | not set (required for the pipeline services) | NATS server. Without it, the catalog's events wait in the outbox |
| `NATS_CREDS_FILE` or `NATS_CREDS` | same | not set | NATS credentials (a Synadia Cloud `.creds` file or its contents) |
| `QUERY_GRPC_URL`, `CATALOG_GRPC_URL`, `QUALITY_GRPC_URL` | gateway | `http://127.0.0.1:50051`, not set, not set | Where the services are. Without a catalog, pipeline routes answer 503; without quality, the rejects route does |
| `QUERY_GRPC_ADDR`, `CATALOG_GRPC_ADDR`, `QUALITY_GRPC_ADDR` | query, catalog, quality | `0.0.0.0:50051`, `0.0.0.0:50052`, `0.0.0.0:50053` | gRPC listen addresses |
| `STORAGE_URL` | ingest, quality, lakewriter | `.cdq/storage` (image: `/data`) | Staged batches and lake files: a folder, `s3://bucket/prefix` or `gs://bucket/prefix`. All three services must point at the same place |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_DEFAULT_REGION`, `AWS_ENDPOINT` | same, for `s3://` | not set | S3 credentials (or an instance role). `AWS_ENDPOINT` for S3-compatible stores |
| `GOOGLE_APPLICATION_CREDENTIALS` or `GOOGLE_SERVICE_ACCOUNT` | same, for `gs://` | not set | GCS service account for storage |
| `LAKE_GCS_HMAC_KEY_ID`, `LAKE_GCS_HMAC_SECRET` | lakewriter, for `gs://` | not set | DuckDB reads and writes GCS through HMAC keys |
| `LAKE_CATALOG` | lakewriter | `.cdq/lake/catalog.ducklake` | `postgres` (use `DATABASE_URL`), a `postgres://` URL, or a local file. Use Postgres for anything shared |
| `LAKE_METADATA_SCHEMA` | lakewriter | `lake_catalog` | Postgres schema for the DuckLake catalog |
| `LAKE_EXTENSION_DIR` | lakewriter | DuckDB's default (image: `/app/duckdb-extensions`) | Where the ducklake, postgres and httpfs extensions are. The image ships them; `cdq-lakewriter install-extensions` fetches them |
| `FILE_SOURCE_ROOT` | ingest | not set (image: `/app/data`) | The only folder `file` sources may read. Without it, `file` sources are refused |
| `SOURCE_MAX_BYTES` | ingest | `536870912` | Largest source file accepted |
| `EVENT_ACK_WAIT_SECS`, `EVENT_MAX_DELIVER` | ingest, quality, lakewriter, catalog | `30`, `8` | How long a message may be worked on before it is delivered again, and how many tries before the run fails |
| `DATA_FILE_PATH` | query | `mcp-server-python/data/sample_data.csv` | CSV to serve (the image sets `/app/data/sample_data.csv`) |
| `QUERY_TIMEOUT_MS`, `QUERY_MEMORY_LIMIT_MB`, `QUERY_THREADS` | query | `10000`, `512`, `2` | DuckDB limits |
| `TENANCY_MODE` | all | `single` | `single` or `multi`. In single mode every key belongs to `DEFAULT_TENANT` |
| `DEFAULT_TENANT` | all | `default` | Lower-case letters, digits and dashes |
| `RATE_LIMIT_PER_MINUTE`, `RATE_LIMIT_BURST` | gateway | `300`, `100` | Per key, or per address without a key. Answers 429 with `Retry-After` |
| `TRUST_PROXY_HEADERS` | gateway | `false` | Use `X-Forwarded-For` for rate limits; only behind a proxy that sets it (Render does) |
| `ALLOWED_ORIGINS` | gateway | empty | CORS origins |
| `LOG_LEVEL`, `LOG_FORMAT` | all | `info`, `pretty` | `LOG_FORMAT=json` for hosts that collect logs |
| `CDQ_ENABLE_TEST_FAULTS`, `CDQ_TEST_CRASH_AT` | gateway, pipeline services | `false`, not set | Only for the parity and end-to-end tests. Never in production |

## Setup that is yours to do

Nothing in Phase 0 or Phase 1 needs a paid service or a new account, and
nothing has been created for you. When you want the database and events on a
host:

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
4. **Storage for the lake.** A local folder works for trying it out but is
   lost when a free Render service restarts. For anything you keep, create
   a bucket yourself:
   * AWS: an S3 bucket and an IAM user or role limited to it. Set
     `STORAGE_URL=s3://bucket/cdq` and the `AWS_*` secrets on ingest,
     quality and lakewriter.
   * GCP: a GCS bucket and a service account limited to it, plus an HMAC key
     for that account (DuckDB needs it). Set `STORAGE_URL=gs://bucket/cdq`,
     `GOOGLE_SERVICE_ACCOUNT` (the JSON) and `LAKE_GCS_HMAC_KEY_ID` /
     `LAKE_GCS_HMAC_SECRET`.
5. **Lake catalog.** Set `LAKE_CATALOG=postgres` on the lake writer so table
   versions live in the same Postgres (schema `lake_catalog`).
6. **Scheduled runs.** In the repository settings, add the variable
   `CDQ_GATEWAY_URL` (the gateway's public address) and the secret
   `CDQ_RUN_API_KEY` (a key made with `keys create --scopes run`). Until both
   exist, the `Scheduled pipeline runs` workflow does nothing.
7. **Render.** The free plan sleeps idle web services and has no background
   workers, so ingest, quality and the lake writer cannot run there for free.
   The all-in-one binary runs every service in one web service when it has
   `DATABASE_URL` and `NATS_URL`; that is the free way to try the pipeline on
   Render. A scheduled call wakes it.

Deployment (`deploy.yml`, `render.yaml`) still builds and ships the Python
server. Switching Render to the Rust image is a separate, deliberate step
once the parity check is green.

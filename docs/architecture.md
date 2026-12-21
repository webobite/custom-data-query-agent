# Architecture

The system is a set of small Rust services. One of them, the gateway, is
public. The rest talk to it over gRPC, and the pipeline steps talk to each
other through NATS JetStream events. Each service can run as many copies as
it needs, or all of them can run in one process.

## Services

| Service | Binary | Talks over | What it does |
| --- | --- | --- | --- |
| Gateway | `cdq-gateway` | HTTP in, gRPC out | The only public service. Checks API keys and sign-in tokens, applies scopes and rate limits, serves the web UI, and forwards each call to the right service. Also manages API keys (`cdq-gateway keys ...`) |
| Query | `cdq-query` | gRPC | Runs filter queries and checked SQL with DuckDB, read-only, with per-tenant concurrency limits and a result cache |
| Ask | `cdq-ask` | gRPC | Builds a prompt from the schema, has a model write SQL, checks it with the SQL guard and runs it through the query service |
| Catalog | `cdq-catalog` | gRPC, NATS | Stores sources, pipelines, config versions, schedules and run records. Starts runs, scheduled runs and retries; records dead letters and raises alerts |
| Ingest | `cdq-ingest` | NATS | Reads a source through its connector and stages the rows as Parquet |
| Quality | `cdq-quality` | gRPC, NATS | Types each column and runs the checks with Polars; keeps rejected rows |
| Lake writer | `cdq-lakewriter` | NATS | Commits passing rows to a DuckLake table once per run; runs table rollbacks |
| Agents | `cdq-agents` | gRPC, NATS, HTTP | The repair agents. Listen for failed runs, investigate, try fixes on copies, and call the gateway with their own key |
| All-in-one | `cdq-allinone` | HTTP | Every service in one process, for one small machine or a free host |

Shared code lives in `crates/`:

| Crate | What it holds |
| --- | --- |
| `contracts` | Rust code generated from the gRPC and event contracts in `proto/cdq/` |
| `common` | Settings, logging and tracing, tenancy, internal tokens, gRPC client setup, database setup |
| `outbox` | The transactional outbox, the relay to NATS JetStream, event consumers and the processed-event table |
| `storage` | One object store API over a local folder, Amazon S3 or Google Cloud Storage |
| `connectors` | The `Connector` trait and the file, S3/GCS, Postgres and REST connectors |
| `sqlguard` | Parses model-written SQL and refuses anything but a safe `SELECT` |
| `cli` | `cdq`, the command-line client |
| `loadtest` | `cdq-load`, the load tester used by `loadtest/run-stage1.sh` |

## Contracts

The gRPC services and the event payloads are defined as Protocol Buffers in
`proto/cdq/{query,ask,catalog,quality,agents,events}/v1`. CI runs `buf lint`
and a breaking-change check against the base branch on every pull request, so
a change that would break a running copy of another service fails the build.

## How a call reaches a service

Only the gateway is reachable from outside. After it checks the caller's API
key or sign-in token, it signs a 60-second token (HMAC-SHA256) that names the
tenant, the caller and the scopes, and sends it with each gRPC call. Each
service refuses any call without a valid token for its own name, so reaching
a service directly does nothing. Every service shares the same
`INTERNAL_TOKEN_SECRET`; the all-in-one binary makes a random one at start
that never leaves the process.

Callers of a gRPC service look its name up every `GRPC_DNS_REFRESH_SECS` (15)
and spread calls over every address it returns, so a new copy takes load as
soon as it starts. A comma-separated list of URLs works too.

## A pipeline run

```
gateway -> catalog --run.requested--> ingest --batch.staged--> quality --batch.passed--> lakewriter
              ^                                                                             |
              +------------------------- batch.committed / run.failed ----------------------+
```

1. **Catalog** writes the run and a `run.requested.<tenant>` event in one
   database transaction. The event carries the whole pipeline spec (source,
   columns, checks, write mode), so the other services need no access to the
   catalog's tables.
2. **Ingest** builds the source's connector, reads the rows (CSV columns are
   read as text) and writes them to `<tenant>/staging/<run>/raw.parquet` in
   storage, then records the read and sends `batch.staged`.
3. **Quality** turns each column into its declared type, runs the checks as
   Polars expressions and keeps up to 1000 failing rows in `quality.rejects`
   with the checks they failed. If more than `max_reject_fraction` of the rows
   fail (default 0, so any failure), the run fails and nothing reaches the
   lake. Otherwise it writes `passed.parquet` and sends `batch.passed`. A batch
   that passes with more than `QUALITY_DEGRADED_FRACTION` rejected also sends
   `checks.degraded` for the repair agents.
4. **Lake writer** commits the passing rows to `lake.<tenant>.<table>` as one
   DuckLake snapshot tagged with the run id, then sends `batch.committed`.
   `merge` updates rows with the same key and adds new ones, `append` adds,
   and `replace` swaps the table's contents.
5. **Catalog** follows the events and moves the run to `staged`, `checked`,
   `committed` or `failed`. A run never moves backwards.

A relay publishes outbox events to the NATS stream `CDQ_RUNS`, with the event
id as the message id, so NATS drops a resend inside two minutes.

## Why a run lands exactly once

- Each service writes its result and its next event in one Postgres
  transaction, and records the incoming event id there too. A repeated event
  finds the id and is acknowledged without doing the work again.
- Event ids come from the run id and the step, so a step that is redone after
  a crash sends the same id, and NATS drops the copy.
- The lake writer checks for a snapshot tagged with the run before writing,
  so a crash after the lake commit but before its own records doesn't write
  twice.
- A message is acknowledged only after the work is saved. If a service stops
  first, NATS delivers the message again after `EVENT_ACK_WAIT_SECS`.
- A message that keeps failing is retried with growing pauses. On the last
  delivery (`EVENT_MAX_DELIVER`) it is copied to the dead-letter stream and
  the run is marked failed with the reason.

`e2e/run.sh` proves this by stopping each service at seven points mid-run and
checking that every run still lands once.

## Data and storage

- **Postgres** holds each service's own schema (gateway keys and audit log,
  catalog, quality rejects, lake writer records, agents' incidents and
  ledger). Each service runs its own migrations at start.
- **Object storage** (`STORAGE_URL`) holds staged batches and the lake's
  Parquet files. Every key starts with the tenant id. Ingest, quality and the
  lake writer must point at the same place.
- **The DuckLake catalog** (`LAKE_CATALOG`) records which files make up each
  table version. Use Postgres for anything shared.
- **The query service** reads the CSV at `DATA_FILE_PATH` into an in-memory
  DuckDB database at start. It does not read the lake tables yet.

## Tenancy

`TENANCY_MODE` is `single` (the default) or `multi`. In single mode every key
belongs to `DEFAULT_TENANT`. In multi mode each key, and each sign-in token
through its `tenant` claim, belongs to one tenant, and every record, event
subject and storage key carries the tenant id.

On top of each key's limits, each tenant has its own:

- the gateway limits all of one tenant's requests together
  (`TENANT_RATE_LIMIT_PER_MINUTE`);
- the query service runs at most `QUERY_TENANT_MAX_CONCURRENT` queries per
  tenant at once per copy; a query that waits longer than
  `QUERY_QUEUE_WAIT_MS` for a slot gets 429;
- the query service serves its data file only to `QUERY_DATA_TENANT`;
- the query service's result cache (for `/v1/query` and `/v1/ask` SQL, kept
  `QUERY_CACHE_TTL_SECS`) is keyed by tenant, data version and the exact
  request, and never shares answers between tenants or between admin and
  masked views. The data version is a hash of the data file for now;
- the repair agents have daily limits per tenant.

## Running each service on its own

Every service is stateless apart from Postgres, NATS and storage, so each can
run several copies. The stage 1 layout in `deploy/` runs two gateway and two
query copies and one of each other service, with KEDA rules that scale each
service on its own signal: gateway and query on CPU and requests, ask on
questions waiting for the model (`cdq_ask_model_inflight`), and ingest and
quality on their NATS backlog. See [Deployment](deployment.md).

## Design choices

- **One image, many services.** `docker/Dockerfile` builds any service with
  `--build-arg SERVICE=...`, so every service ships the same way.
- **The all-in-one binary** runs the same services over loopback gRPC with
  the same code paths, so it is tested the same way as the split layout.
- **Legacy routes stay.** The gateway keeps the Python server's `/query` and
  `/schema` routes, because the parity check runs the original Python tests
  against them.
- **No agent framework.** The repair agents reuse the ask service's model
  client instead of adding an agent framework. The model's only job is to rank
  a short list, and fewer dependencies keep the licence and advisory checks
  simple.

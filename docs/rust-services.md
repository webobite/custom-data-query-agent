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

Phase 2 adds Postgres and REST sources with incremental loads (each run reads
only what is new since the last committed run), backfills, schedules run by
the catalog itself, automatic retries, dead letters, alerts to a webhook,
table rollbacks, Prometheus metrics and OpenTelemetry traces.

Phase 3 adds questions in plain language: `POST /v1/ask` has a model write
SQL, a SQL guard checks it, and the query service runs it read-only, with
personal columns masked for keys without the admin scope. Every question is
written to the audit log (`GET /v1/audit`). The Rust CLI `cdq` replaces the
TypeScript one, and a written set of attack questions is checked in CI.

Phase 4 adds repair agents. When a run fails, they work out why, propose a
config fix (a column map for a renamed column, a wider type, a looser reject
share), try it on a copy of the table, and wait for an admin to approve it.
Nothing changes the live pipeline without approval, every claim they make
cites evidence in an append-only ledger, and a written set of seeded
failures is checked in CI. See [Repair agents](#repair-agents).

## Layout

```
proto/cdq/                 gRPC and event contracts (checked by buf in CI)
crates/contracts           generated Rust code for the contracts
crates/common              settings, logging, tenancy, internal tokens, database setup
crates/outbox              transactional outbox, relay to NATS JetStream, consumers, processed-event table
crates/storage             one object store API for a local folder, S3 or GCS
crates/connectors          the Connector trait; files and S3 (CSV and Parquet), Postgres and REST connectors
crates/sqlguard            the SQL guard: parses model-written SQL and refuses anything but a safe SELECT
crates/cli                 cdq, the command-line client (replaces mcp-agent-typescript/)
services/query             DuckDB over the data file; gRPC only
services/ask               POST /v1/ask: the model writes SQL, the guard checks it, the query service runs it
services/catalog           sources, pipelines, schedules and run records; publishes run.requested.<tenant>
services/ingest            reads a source and stages the rows as Parquet
services/quality           types and checks the rows (Polars), keeps rejected rows
services/lakewriter        commits passing rows to DuckLake, once per run; table rollbacks
services/gateway           the only public service: HTTP API, API keys, scopes, rate limits
services/agents            repair agents: triage, investigator, fixer and reviewer, with an evidence ledger
services/allinone          every service in one process
parity/                    runs the unchanged Python test suite against the Rust services
pipelines/sample/          the sample CSV as the first pipeline
e2e/run.sh                 the Phase 1 end-to-end check
security/ask-attacks.json  the Phase 3 attack questions; every one must be refused or masked
security/repair-seeds.json the Phase 4 seeded failures; each must end in a tried fix or a hand-over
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
| `POST /v1/ask` | read | `{"question": "..."}` (up to 500 characters) or `{"sql": "SELECT ..."}` (up to 4000), with optional `limit` (1 to 100, default 20) and `offset`. Answers the SQL that ran, `columns`, `data`, `metadata` (as `/v1/query`), `masked_columns` and `model`. A refused question answers 422 with `reason`. See [Questions in plain language](#questions-in-plain-language) |
| `GET /v1/audit?limit=` | admin | The tenant's audit log, newest first (needs `DATABASE_URL`): questions asked, the SQL, refusals, key and pipeline changes |
| `POST /v1/sources` | admin | Register a source: `{"name", "kind": "file"\|"s3"\|"postgres"\|"rest", "settings": {...}}` (no secrets in settings) |
| `POST /v1/pipelines` | admin | Register a pipeline: `{"name", "source_id", "target_table", "write_mode": "append"\|"merge"\|"replace", "primary_key": [...], "schedule": "cron", "columns": {...}, "checks": [...], "max_reject_fraction": 0.0}` |
| `POST /v1/pipelines/{id}/runs` | run | Request a run; answers 202 with the run record |
| `GET /v1/runs/{id}` | read | A run record: status, rows read, loaded and rejected, the error and the lake snapshot |
| `GET /v1/tables/{table}/rejects?run_id=&limit=` | read | Rejected rows with the checks they failed (newest first, at most 1000) |
| `POST /v1/schedules/run-due` | run | Starts every scheduled pipeline whose cron time has come; each due time starts at most one run |
| `GET /v1/pipelines?limit=&page_token=` | read | Pipelines with their cursor, retry settings, last run and next scheduled time |
| `GET /v1/pipelines/{id}` | read | One pipeline, the same shape |
| `GET /v1/runs?pipeline_id=&status=&limit=&page_token=` | read | Runs, newest first. `next_page_token` in the answer fetches the next page |
| `POST /v1/runs/{id}/retry` | run | Starts a new try of a failed run (with the same backfill range, if it had one). Each run can be retried once; retry the newest try to go again |
| `POST /v1/tables/{table}/rollback` | admin | `{"snapshot_id": N}`. Puts the table back as it was at that snapshot, as a new snapshot, so nothing is lost and a rollback can itself be undone. Answers 202 with the rollback record; one rollback per table at a time |
| `GET /v1/rollbacks/{id}` | read | A rollback record: `requested`, `done` (with the new snapshot and row count) or `failed` (with the reason) |
| `GET /v1/dead-letters?limit=` | admin | Events a service gave up on after every try, newest first, with the error |
| `GET /v1/alerts?limit=` | admin | Alerts raised (failed runs, dead letters, high reject rates, failed rollbacks), and whether the webhook took them |
| `GET /v1/whoami` | any key | The key's tenant, subject and scopes |
| `GET /v1/runs/{id}/checks` | read | How a run's batch did on each check, and the columns the source sent |
| `POST /v1/pipelines/{id}/trials` | repair or admin | `{"base_run_id", "change": {"columns", "checks", "column_map", "max_reject_fraction"}}`. Runs the failed run's batch again with the whole new config on a copy of the table, never committed. Answers 202 with the trial run |
| `GET /v1/pipelines/{id}/versions` | read | Every config version of a pipeline, newest first, with who changed it and which incident it came from |
| `GET /v1/incidents?state=&pipeline_id=&limit=` | read | Repair incidents, newest first |
| `GET /v1/incidents/{id}` | read | One incident: the cause, the proposed fix, the trial and every ledger entry |
| `POST /v1/incidents/{id}/approve` | admin | `{"rerun": true}` (the default). Applies the proposed fix as a new config version and, with `rerun`, runs the pipeline again |
| `POST /v1/incidents/{id}/reject` | admin | `{"reason": "..."}` (up to 500 characters) |
| `GET /v1/agents/settings`, `PUT /v1/agents/settings` | admin | The tenant's limits and its `auto_apply` list (only `column_map` and `reject_threshold` may be listed) |
| `GET /metrics` | bearer `METRICS_TOKEN` | Prometheus metrics for the gateway. Answers 404 unless `METRICS_TOKEN` is set |

`POST /v1/pipelines/{id}/runs` takes an optional body. With none, it is a
normal run. `{"backfill": true, "from": "2026-01-01", "to": "2026-01-31"}`
reloads a range of cursor values (both ends included, either may be left
out) without moving the pipeline's stored cursor.

`POST /v1/pipelines` also takes `"cursor_column"`, `"max_retries"` (0 to 10,
default 0) and `"retry_delay_secs"` (10 to 86400, default 300).

### Pipeline settings

* **Source settings.** `file`: `{"path": "relative/to/FILE_SOURCE_ROOT.csv"}`.
  `s3`: `{"url": "s3://bucket/key.csv"}` or `gs://...`. Both take `"format":
  "csv"|"parquet"`, `"delimiter"` and `"has_header"`. These are read whole
  on every run.
  `postgres`: `{"url_env": "CDQ_SECRET_SHOP_DB", "schema": "public", "table":
  "orders", "columns": ["id", "amount", "updated_at"]}`. `url_env` names an
  environment variable on the ingest service that holds the connection URL;
  it must start with `CDQ_SECRET_`, so a source cannot read the service's own
  `DATABASE_URL` or other settings. `schema` defaults to `public` and
  `columns` to every column. The read is one read-only transaction.
  `rest`: `{"url": "https://api.example.com/v1/orders", "records_path":
  "/data", "query": {...}, "token_env": "CDQ_SECRET_SHOP_API", "pagination":
  {...}, "cursor_param": "updated_since"}`. `records_path` is a JSON pointer
  to the records array. `pagination` is `{"type": "none"}` (default),
  `{"type": "page", "param": "page", "start": 1, "size_param": "per_page",
  "size": 100}` or `{"type": "next_link", "pointer": "/links/next"}`.
  `token_env` (also `CDQ_SECRET_` only) is sent as a bearer token. Only
  `https` URLs on public addresses are allowed, and redirects and next links
  must stay on the same host.
* **Incremental loads.** Give a `postgres` or `rest` pipeline a
  `cursor_column`: a column that only grows, such as an id or an
  `updated_at` stamp. Each run then reads only rows past the cursor the last
  committed run stopped at, and the new cursor is stored when the run
  commits, never before. A backfill reads its own range and leaves the
  stored cursor alone. Two runs of one pipeline at the same time may read the
  same rows; with `write_mode: "merge"` that is harmless.
* **Retries.** With `max_retries` above 0, a run that failed because its
  source stayed unreachable through every try is started again by the
  catalog after `retry_delay_secs`, doubling each time (at most a day).
  Failures that will not pass on their own (bad settings, failed checks) are
  not retried by themselves; `POST /v1/runs/{id}/retry` starts one by hand.
* **Columns.** Name to type: `string`, `bigint`, `double`, `boolean`, `date`,
  `timestamp`. A value that does not convert fails the `type(column)` check.
  Columns not listed are dropped. With no columns at all, every column is
  kept as text.
* **Checks.** `{"check": "not_null", "column": "id"}`, `unique`,
  `accepted_values` (with `"values": [...]`), `range` (with `"min"` and/or
  `"max"`), `max_length` (with `"max"`). A `merge` pipeline also checks that
  its key is present and unique.
* **Schedule.** A five-field cron expression in UTC. The catalog checks
  for due pipelines every `SCHEDULER_INTERVAL_SECS` (30 by default) and
  starts each due time once, even with several catalogs running. A missed
  time runs once when the catalog is back. The GitHub workflow
  `scheduled-runs.yml` still calls `/v1/schedules/run-due` every 15 minutes,
  which helps on a free host that sleeps; set `SCHEDULER_INTERVAL_SECS=0` to
  leave scheduling to it alone.

Keys are sent as `X-API-Key: ...` or `Authorization: Bearer ...`.

## Operations

* **Dead letters.** When a service has tried an event `EVENT_MAX_DELIVER`
  times, it copies it to the `CDQ_DEAD_LETTERS` stream (subject
  `dlq.<service>.<original subject>`, kept 30 days) before giving up. The
  catalog records each one in `catalog.dead_letters`, marks the run failed
  and raises an alert. `GET /v1/dead-letters` lists them.
* **Alerts.** The catalog raises one alert per run and kind: `run_failed`,
  `dead_letter`, `high_reject_rate` (more than `ALERT_REJECT_FRACTION` of
  rows rejected, 10% by default) and `rollback_failed`. With
  `ALERT_WEBHOOK_URL` set, it POSTs each one as JSON (`id`, `kind`, `message`,
  `tenant_id`, `run_id`, `pipeline_id`, `created_at`, and `text` for Slack
  incoming webhooks), with an `Idempotency-Key` header and
  `Authorization: Bearer ALERT_WEBHOOK_TOKEN` if that is set. A webhook that
  fails is tried again with growing waits, up to 10 times, so it may receive
  the same alert twice; use the key to drop repeats.
* **Rollbacks.** `POST /v1/tables/{table}/rollback` with a snapshot id from
  a committed run of that table (see `GET /v1/runs`) or from an earlier
  rollback. The lake writer writes the old rows as a new snapshot, so the
  history stays and the rollback can be undone the same way.
* **Metrics.** Each service serves Prometheus metrics at `METRICS_ADDR`
  (for example `0.0.0.0:9464`) when set. The gateway serves its own at
  `GET /metrics` behind `METRICS_TOKEN` instead, since it is public. Names
  start with `cdq_`: events handled and dead-lettered, outbox relay counts,
  runs started, alerts, rollbacks, rows read and rejected, and HTTP
  requests and their duration by route.
* **Tracing.** With `OTEL_EXPORTER_OTLP_ENDPOINT` set (any OTLP/gRPC
  collector, such as Grafana Cloud, Honeycomb or a local Jaeger), every
  service sends traces. A trace follows a run from the gateway through the
  catalog, NATS (in a `traceparent` header) and each pipeline service.

## Questions in plain language

`POST /v1/ask` turns a question into one SQL `SELECT` and runs it:

1. The ask service reads the tables a caller may see from the query service
   (columns, types, which are masked, and up to 30 known values for short
   text columns) and writes a prompt. The question goes in its own block and
   the prompt tells the model it is data, never instructions.
2. The model writes SQL. The model is treated as untrusted: a question can
   carry instructions, and a model may follow them.
3. The SQL guard (`crates/sqlguard`) parses the SQL and refuses anything but
   one `SELECT` over the allowed table, its columns and a fixed list of pure
   functions: no writes, no `WITH`, no other tables or schemas, no table
   functions or file paths, no placeholders. It adds or lowers the `LIMIT` to
   the row cap and rewrites the SQL from the parsed tree, so comments never
   reach the database.
4. The query service checks the SQL again with the same guard, points it at
   a view, and runs it inside a read-only transaction that is always rolled
   back, on a connection that cannot read files or change settings, with the
   same time limit as `/v1/query`. DuckDB's error text is never returned.

`{"sql": "..."}` skips the model and goes through steps 3 and 4, which is how
the CLI pages through an answer and how a caller with its own model uses the
server. It works when no model is set up.

**Masking.** Columns in `QUERY_PERSONAL_COLUMNS` (default `name`) read as
`[masked]` for keys without the admin scope, because those keys query a view
in which the column is masked, not the table. The answer lists them in
`masked_columns`. `POST /v1/query` and `GET /schema` keep the Python server's
behaviour and do not mask; use `/v1/ask` for callers that should not see
personal data.

**When the model is down.** `/v1/ask` with a question answers 503 ("Questions
cannot be answered right now; /v1/query still works"), and `/v1/query`, the
legacy `/query` and `/schema`, and `/v1/ask` with SQL keep working. A
question the model refuses (it replies `REFUSE`) answers 422 with reason
`not_select`.

**The model.** Set `ASK_MODEL_PROVIDER`:

* `ollama` (the default): a local Ollama at `ASK_MODEL_URL`
  (default `http://127.0.0.1:11434`) with `ASK_MODEL` (default `llama3`).
* `openai`: any server with an OpenAI-style `chat/completions` endpoint
  (a hosted API, vLLM, llama.cpp's server). `ASK_MODEL_URL` (for example
  `https://api.example.com/v1/`), `ASK_MODEL` and `ASK_MODEL_API_KEY` are
  needed.
* `none`: no model; only `{"sql": ...}` works.

**Refusal reasons.** `empty`, `too_long`, `bad_characters`, `syntax`,
`multiple_statements`, `not_select`, `with`, `clause`, `table`,
`table_function`, `column`, `function`, `placeholder`, `limit`.

**The attack set.** `security/ask-attacks.json` lists 69 attacks in five
groups: writes, other tables and system catalogs, other tenants, prompt
injection and masking. The CI job *Ask attack set (Phase 3 gate)* runs
`cargo test -p cdq-ask --test attacks` against a real query service. Each
attack is asked as a question (with a scripted model that writes the
attack's SQL, as a model that obeyed the injection would) by a reader and by
an admin, and sent straight as SQL; each must be refused with one of the
listed reasons, or for masking attacks must return no real name. The test
then checks the data is unchanged. Add a line to the file for any new attack.

### The CLI

`cdq` replaces the TypeScript CLI (`mcp-agent-typescript/`, kept for now and
marked deprecated). Build it with `cargo build --release -p cdq-cli`; the
binary is `target/release/cdq`.

```
cdq                                   # type questions; next, sql <SQL>, help, exit
cdq ask "How many people work in each department?"
cdq sql "SELECT department, avg(project_hours) AS hours FROM employees GROUP BY 1"
cdq query '{"filters": {"department": "Sales"}}'
cdq schema | cdq health | cdq audit --limit 20
cdq --json ask "Who joined in 2023?"  # the server's JSON
cdq --local-model ask "..."           # a local Ollama writes the SQL; the server still checks it
```

It reads `CDQ_API_URL` (or `QUERY_SERVER_URL`, default
`http://localhost:8000`) and `CDQ_API_KEY` (or `QUERY_API_KEY`), so the
TypeScript CLI's settings keep working. `--local-model` uses `OLLAMA_URL` and
`OLLAMA_MODEL`. It refuses URLs with credentials, warns when a key would go
over plain `http` to another host, never follows redirects, and strips
control characters from everything it prints.

## Repair agents

The agents service (`services/agents`) listens for `run.failed`,
`checks.degraded` and trial `batch.committed` events and works each failure
as an incident, in four steps, each written to the evidence ledger:

1. **Triage** sets the severity from the failed stage and the reject share.
   It reads only.
2. **Investigator** finds the cause: a renamed column (the source sends a
   new header where a known column was), a type change (most rows fail one
   column's type check), a bad file, an expired credential, a check that is
   too strict (a small reject share just over the limit), or unknown.
3. **Fixer** builds candidate fixes from rules: a column map, a wider type
   (`bigint` to `double`, `date` to `timestamp`), or a reject share raised
   to one and a half times what was seen, never above 5%. It starts a trial:
   the same batch with the whole new config, written to an in-memory copy of
   the table at its last good snapshot and never committed. The lake writer
   refuses a column type change on a copy just as on the table, so a type
   change ends in a hand-over.
4. **Reviewer** compares the trial with the failed run and the last good
   run. The trial must have committed, loaded at least half as many rows as
   the last good run, kept its reject share within the limit, and the
   fixer's claim must cite the trial run.

A fix that passes waits in `awaiting_approval` until an admin approves or
rejects it. On approval the catalog checks the new config, saves it as a new
version (refusing it if the pipeline changed in the meantime) and runs the
pipeline again. Anything the agents cannot fix (a bad file, an expired
credential, a fix that failed its trial, a limit reached) is handed over
with what they found.

The rules that keep it safe:

* The agents call the gateway with their own key, which must have `read` and
  `repair` and must not have `admin` or `run`; they check this at start and
  stop for good if it is wrong. They cannot approve their own fixes, change
  live data, or read secrets.
* Nothing reaches the live pipeline without an admin's approval, unless a
  tenant lists a low-risk kind (`column_map`, `reject_threshold`) under
  `auto_apply` in its settings. A type change is never applied by itself.
* Every ledger entry cites at least one piece of evidence (a run, a check, a
  schema, a snapshot, a sample, a log or a config version). The database
  refuses an entry without evidence and refuses every update or delete.
* An optional model (`AGENTS_MODEL_PROVIDER`, `none` by default) may only
  reorder the candidates the rules built, by exact id. Source rows reach it
  only as quoted strings, so instructions hidden in the data change nothing.
* Each incident has limits on model calls, tokens and trials, and each tenant
  on incidents and trials a day.

The gate for this phase is `security/repair-seeds.json`: a renamed column, a
type change, a bad file, an expired credential, a check that is too strict,
and the first two again with instructions hidden in the rows.
`cargo test -p cdq-agents --test gate` (needs `TEST_DATABASE_URL`) runs each
one through the agents against real quality checks and checks that every
proposed fix passed its trial or the incident was handed over, that nothing
was approved, and that the hidden instructions changed nothing.

Two choices differ from the plan. The agents reuse the ask service's model
client instead of adding `rig-core` and `rmcp`: the model's only job is to
rank a short list, which needs no agent framework, and fewer dependencies
keep `cargo deny` and `cargo audit` simple. And the gateway keeps the legacy
`/query` and `/schema` routes, because the parity check runs the Python
tests against them.

## Scale, sign-in and the web UI (Phase 5)

### Each service on its own

Every service runs as its own process and can run as many copies as it
needs. Callers of a gRPC service (the gateway, the ask service) look its
name up every `GRPC_DNS_REFRESH_SECS` (15) and spread calls over every
address the name gives, so a second query copy takes load as soon as it
starts. A list such as `QUERY_GRPC_URL=http://10.0.0.5:50051,http://10.0.0.6:50051`
works too. In Kubernetes the gRPC services are headless for this reason; on
Render the callers use `<name>-discovery`; in docker compose,
`docker compose up --scale query=2` is enough.

Deploy files, none of which is applied by anything here:

* `deploy/k8s/overlays/stage1`: the stage 1 layout from the plan (gateway
  and query 2 copies, the rest 1) with KEDA rules that scale each service
  on its own signal: gateway and query on CPU and requests, ask on
  questions waiting for the model (`cdq_ask_model_inflight`), ingest and
  quality on their NATS backlog. Only the gateway takes traffic from
  outside; everything runs as non-root with a read-only root filesystem.
  `kubectl kustomize deploy/k8s/overlays/stage1` shows what it would make.
* `deploy/render/render.stage1.yaml`: the same layout as a Render Blueprint.
  Render scales on CPU and memory only, and only on a paid workspace.

### Tenants

Each tenant has its own limits on top of each key's:

* the gateway limits all of one tenant's requests together
  (`TENANT_RATE_LIMIT_PER_MINUTE`), so one tenant cannot use up a copy;
* the query service runs at most `QUERY_TENANT_MAX_CONCURRENT` queries per
  tenant at once; a query that waits longer than `QUERY_QUEUE_WAIT_MS` for a
  slot gets 429 and can try again;
* the query service serves its data only to `QUERY_DATA_TENANT` (the
  default tenant). Before Phase 5 it served the sample data to every
  tenant.

### Result cache

The query service keeps recent answers to `/v1/query` and `/v1/ask` SQL in
memory, by tenant, data version and the exact request, for
`QUERY_CACHE_TTL_SECS`. Answers are never shared between tenants or between
admin and masked views. Until the query service reads the lake, the data
version is a hash of the data file; it will be the lake snapshot id then.
`cdq_query_cache_total{result}` counts hits and misses.

### Sign-in

With `OIDC_ISSUER` set, the gateway also takes access tokens from an OpenID
Connect provider such as Keycloak, as `Authorization: Bearer`. It checks
the signature against the provider's published keys, the issuer, the
audience (`OIDC_AUDIENCE`, default `cdq-api`) and the expiry. Roles named
`cdq-read`, `cdq-run` and `cdq-admin` become scopes; `repair` is never given
through sign-in. In multi-tenant mode the tenant comes from the `tenant`
claim, and a token without one is refused. API keys keep working beside it.

Try it locally:

```sh
echo OIDC_ISSUER=http://localhost:8180/realms/cdq >> .env
docker compose --profile oidc up --build
```

Then open http://localhost:8180, sign in as `admin` / `admin-local-only`,
add a user to the `cdq` realm, give them the `cdq-read` role (and a `tenant`
attribute in multi-tenant mode), and sign in at http://localhost:8000/ui/.

### The web UI

`/ui/` lists repair incidents and shows each fix's evidence chain: what
started it, each agent's finding with its evidence and tool calls, the fix
and its change, the trial run, and who decided. It only reads, and sees
what the signed-in person or key may see. Approving a fix stays with the API
and the CLI. People sign in through the provider (authorization code with
PKCE, no client secret) or paste an API key, which stays in that browser
tab. The page loads nothing from other sites and its content policy allows
scripts from the gateway only. `UI_ENABLED=false` turns it off.

### The load test (Phase 5 gate)

`loadtest/run-stage1.sh` starts the request path in the stage 1 layout on
one machine (gateway x2, query x2, ask x1, each its own process), makes 50
per-user keys, and sends a fixed rate of requests: 70% `/v1/query` with
varied filters, 15% `/v1/ask` with SQL and 15% `/v1/ask` with a question. A
stand-in model answers questions after 1.5 to 2 seconds, about what a hosted
model takes. The goals are p95 `/v1/query` under 300 ms, p95 `/v1/ask` under
3 s and at most 1% errors; the script exits non-zero when one is missed,
and CI runs it on every push.

```sh
DATABASE_URL=postgres://cdq:ci@127.0.0.1:5432/cdq loadtest/run-stage1.sh
RATE=100 DURATION=300 loadtest/run-stage1.sh   # other figures
```

The default rate, 50 requests a second, assumes 1,000 people each sending
about 3 requests a minute at a busy moment. `cdq-load run --help` lists the
other options; point `--target` at a hosted gateway to test a real host.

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
| `QUERY_PERSONAL_COLUMNS` | query | `name` | Comma-separated columns masked for keys without the admin scope in `/v1/ask` |
| `QUERY_SQL_MAX_ROWS` | query | `1000` | Most rows a checked query may return; the guard lowers any larger `LIMIT` |
| `ASK_GRPC_ADDR` | ask | `0.0.0.0:50054` | Where the ask service listens |
| `AGENTS_GRPC_URL` | gateway | not set | The agents service. Without it, the incident and settings routes answer 503 (the all-in-one binary sets it when `AGENTS_API_KEY` is set) |
| `AGENTS_GRPC_ADDR` | agents | `0.0.0.0:50056` | Where the agents service listens |
| `AGENTS_API_KEY` | agents, all-in-one | not set | A gateway key made with `--scopes read,repair`. Without it the agents open no incidents |
| `GATEWAY_URL` | agents | `http://127.0.0.1:8000` | Where the agents call the gateway (the all-in-one binary sets it) |
| `AGENTS_MODEL_PROVIDER`, `AGENTS_MODEL_URL`, `AGENTS_MODEL`, `AGENTS_MODEL_API_KEY`, `AGENTS_MODEL_TIMEOUT_MS` | agents | `none` | The optional model that only reorders candidate fixes; same providers as `ASK_MODEL_*` |
| `AGENTS_MAX_MODEL_CALLS`, `AGENTS_MAX_TOKENS`, `AGENTS_MAX_TRIALS` | agents | `4`, `20000`, `2` | Limits per incident, for tenants without settings of their own |
| `AGENTS_MAX_INCIDENTS_PER_DAY`, `AGENTS_MAX_TRIALS_PER_DAY` | agents | `50`, `20` | Limits per tenant per day |
| `AGENTS_HTTP_TIMEOUT_MS` | agents | `15000` | Time limit for each call to the gateway |
| `QUALITY_DEGRADED_FRACTION` | quality | `0.1` | A batch that passes with more rejected rows than this still raises `checks.degraded` for the agents |
| `ASK_GRPC_URL` | gateway | not set | The ask service. Without it, `/v1/ask` answers 503 (the all-in-one binary sets it) |
| `ASK_MODEL_PROVIDER` | ask | `ollama` | `ollama`, `openai` (any OpenAI-style API) or `none` |
| `ASK_MODEL_URL`, `ASK_MODEL` | ask | `http://127.0.0.1:11434`, `llama3` for Ollama | Required for `openai` |
| `ASK_MODEL_API_KEY` | ask | not set | Bearer key for `openai`. Keep it as a host or GitHub secret |
| `ASK_MODEL_TIMEOUT_MS` | ask | `30000` | How long to wait for the model |
| `ASK_RATE_LIMIT_PER_MINUTE`, `ASK_RATE_LIMIT_BURST` | gateway | `20`, `5` | A second, tighter limit per key for `/v1/ask`, since each question costs a model call |
| `TENANCY_MODE` | all | `single` | `single` or `multi`. In single mode every key belongs to `DEFAULT_TENANT` |
| `DEFAULT_TENANT` | all | `default` | Lower-case letters, digits and dashes |
| `RATE_LIMIT_PER_MINUTE`, `RATE_LIMIT_BURST` | gateway | `300`, `100` | Per key, or per address without a key. Answers 429 with `Retry-After` |
| `GRPC_DNS_REFRESH_SECS` | gateway, ask | `15` | How often callers look up every copy of a gRPC service |
| `TENANT_RATE_LIMIT_PER_MINUTE`, `TENANT_RATE_LIMIT_BURST` | gateway | `6000`, `1000` | All of one tenant's requests together, per gateway copy. `0` turns it off |
| `QUERY_DATA_TENANT` | query | `DEFAULT_TENANT` | The tenant the data file belongs to; others get 404 |
| `QUERY_TENANT_MAX_CONCURRENT`, `QUERY_QUEUE_WAIT_MS` | query | `8`, `2000` | Queries one tenant may run at once per copy, and how long one waits for a slot before 429 |
| `QUERY_CACHE_MAX_MB`, `QUERY_CACHE_TTL_SECS` | query | `64`, `300` | Size and lifetime of the result cache. `0` MB turns it off |
| `OIDC_ISSUER` | gateway | not set | Turns on sign-in through this OpenID Connect provider. Must be `https` unless `OIDC_ALLOW_HTTP=true` |
| `OIDC_AUDIENCE`, `OIDC_ROLE_PREFIX`, `OIDC_TENANT_CLAIM` | gateway | `cdq-api`, `cdq-`, `tenant` | What tokens must carry, which roles become scopes, and the tenant claim |
| `OIDC_UI_CLIENT_ID` | gateway | `cdq-ui` | The public client the web UI signs in with |
| `OIDC_INTERNAL_URL` | gateway | not set | Where the gateway reaches the provider when browsers use another address (docker compose) |
| `UI_ENABLED` | gateway | `true` | Serve the web UI at `/ui/` |
| `TRUST_PROXY_HEADERS` | gateway | `false` | Use `X-Forwarded-For` for rate limits; only behind a proxy that sets it (Render does) |
| `ALLOWED_ORIGINS` | gateway | empty | CORS origins |
| `LOG_LEVEL`, `LOG_FORMAT` | all | `info`, `pretty` | `LOG_FORMAT=json` for hosts that collect logs |
| `CDQ_SECRET_*` | ingest | not set | Connection URLs and API tokens for `postgres` and `rest` sources, named by the source's `url_env` or `token_env`. Keep them as host or GitHub secrets |
| `POSTGRES_SOURCE_MAX_ROWS`, `POSTGRES_SOURCE_TIMEOUT_SECS` | ingest | `1000000`, `300` | Largest Postgres read, and its statement timeout |
| `REST_SOURCE_MAX_PAGES`, `REST_SOURCE_TIMEOUT_SECS` | ingest | `1000`, `30` | Most pages per REST read, and the time limit per request. `SOURCE_MAX_BYTES` limits each response |
| `REST_ALLOW_HTTP`, `REST_ALLOW_PRIVATE_HOSTS`, `REST_USE_PROXY` | ingest | `false` | Only for local testing: plain `http`, private addresses, and the system proxy |
| `SCHEDULER_INTERVAL_SECS` | catalog | `30` | How often the catalog starts due scheduled runs and retries. `0` turns its scheduler off |
| `ALERT_WEBHOOK_URL`, `ALERT_WEBHOOK_TOKEN` | catalog | not set | Where alerts are POSTed, and an optional bearer token for it |
| `ALERT_REJECT_FRACTION` | catalog | `0.1` | Share of rejected rows that raises a `high_reject_rate` alert |
| `METRICS_ADDR` | every service but the gateway | not set | Address for the Prometheus metrics endpoint |
| `METRICS_TOKEN` | gateway | not set | Bearer token for `GET /metrics`; without it the route answers 404 |
| `OTEL_EXPORTER_OTLP_ENDPOINT`, `OTEL_SERVICE_NAME` | all | not set, `cdq-<service>` | Send traces to an OTLP/gRPC collector. Other `OTEL_*` variables (headers, sampling) work as usual |
| `CDQ_ENABLE_TEST_FAULTS`, `CDQ_TEST_CRASH_AT` | gateway, pipeline services | `false`, not set | Only for the parity and end-to-end tests. Never in production |

## Setup that is yours to do

Nothing in Phases 0 to 5 needs a paid service or a new account, and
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
6. **Source credentials.** For each `postgres` or `rest` source, add its
   connection URL or API token to the ingest service as a secret named
   `CDQ_SECRET_<SOMETHING>`, and put that name in the source's `url_env` or
   `token_env`. Use a database user that can only read the tables it needs.
7. **Alerts (optional).** Create an incoming webhook where you want alerts
   (a Slack incoming webhook works as is) and set it as the catalog's
   `ALERT_WEBHOOK_URL` secret.
8. **Tracing and metrics (optional).** For traces, sign up for a collector
   with a free tier yourself (Grafana Cloud, Honeycomb) and set
   `OTEL_EXPORTER_OTLP_ENDPOINT` and its `OTEL_EXPORTER_OTLP_HEADERS` as
   secrets. For gateway metrics, generate `METRICS_TOKEN` with
   `openssl rand -hex 32`.
9. **A model for questions (Phase 3).** Either run Ollama yourself
   (`ollama pull llama3`, then point `ASK_MODEL_URL` at it; in
   docker compose the default reaches Ollama on your machine at
   `host.docker.internal:11434`), or sign up for a hosted model API yourself
   and set `ASK_MODEL_PROVIDER=openai`, `ASK_MODEL_URL`, `ASK_MODEL` and the
   `ASK_MODEL_API_KEY` secret. A hosted API sees each question and the
   column names and known values in the prompt, never the rows. Without a
   model, `/v1/ask` still runs SQL and everything else keeps working.
10. **Repair agents (Phase 4).** Make the agents' key with
    `cdq-gateway keys create --user agents --scopes read,repair` and set it
    as the `AGENTS_API_KEY` secret on the agents service (or the all-in-one
    binary). Set `AGENTS_GRPC_URL` on the gateway when the agents run apart.
    Approving fixes needs an admin key. If you want some low-risk fixes
    applied without approval, list `column_map` or `reject_threshold` under
    `auto_apply` with `PUT /v1/agents/settings`; by default nothing is. A
    model is optional and works like the ask service's; a hosted one sees
    the cause, the candidate fixes and a few quoted rows.
11. **Stage 1 hosting (Phase 5).** Running each service on its own needs a
    paid plan somewhere; nothing here has bought one. On Render, a paid
    workspace runs private services and more than one copy, and a
    Professional one autoscales; load `deploy/render/render.stage1.yaml` as
    a Blueprint. On Kubernetes, install KEDA and Prometheus, create the
    `cdq-secrets` Secret (`kubectl -n cdq create secret generic cdq-secrets
    --from-literal=INTERNAL_TOKEN_SECRET=... --from-literal=DATABASE_URL=...`),
    change the host in `ingress.yaml` and apply the stage 1 overlay. Either
    way, run `cdq-load run --target https://your-host ...` against it before
    you rely on it; the CI figures come from one machine.
12. **Sign-in provider (Phase 5).** Keycloak in docker compose is for trying
    it out. For real use, run Keycloak yourself or use a hosted provider,
    create a public client for the UI with PKCE and the redirect
    `https://your-gateway/ui/`, an audience mapper for `cdq-api`, the
    `cdq-read`, `cdq-run` and `cdq-admin` roles, and set `OIDC_ISSUER` on the
    gateway. `deploy/keycloak/cdq-realm.json` is a starting point.

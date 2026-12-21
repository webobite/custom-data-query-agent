# Configuration

Every setting is an environment variable. Nothing secret lives in the code or
in the repository. `.env.example` lists the ones docker compose reads; copy it
to `.env` and never commit `.env`.

The settings are grouped by area below. "Used by" names the services that
read each one; the all-in-one binary reads all of them.

What each service needs to start (dotted lines are optional):

```mermaid
flowchart LR
    secret["INTERNAL_TOKEN_SECRET"]
    pg[("DATABASE_URL")]
    nats[("NATS_URL")]
    store[("STORAGE_URL")]
    model["ASK_MODEL_* /<br/>AGENTS_MODEL_*"]
    gateway --> secret
    gateway -.->|"keys, audit"| pg
    query --> secret
    ask --> secret
    ask --> model
    catalog --> secret & pg & nats
    quality --> secret & pg & nats & store
    ingest --> pg & nats & store
    lakewriter --> pg & nats & store
    agents --> secret & pg & nats
    agents -.->|"optional"| model
```

## Core

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `INTERNAL_TOKEN_SECRET` | gateway, query, ask, catalog, quality, agents | required when they run apart | Shared signing secret for internal calls, at least 32 bytes (`openssl rand -hex 32`). The all-in-one binary makes its own |
| `PORT`, `BIND_ADDR` | gateway, all-in-one | `8000`, `0.0.0.0` | HTTP listen address |
| `TENANCY_MODE` | all | `single` | `single` or `multi`. In single mode every key belongs to `DEFAULT_TENANT` |
| `DEFAULT_TENANT` | all | `default` | Lower-case letters, digits and dashes |
| `DATABASE_URL` | gateway, catalog, ingest, quality, lakewriter, agents | not set (required for the pipeline services) | Postgres. Each service uses its own schema and runs its migrations at start |
| `DB_MAX_CONNECTIONS` | same | `5` | Pool size |
| `NATS_URL` | catalog, ingest, quality, lakewriter, agents | not set (required for the pipeline services) | NATS server. Without it, the catalog's events wait in the outbox |
| `NATS_CREDS_FILE` or `NATS_CREDS` | same | not set | NATS credentials (a Synadia Cloud `.creds` file, or its contents) |
| `LOG_LEVEL` | all | `info` | Log level |
| `LOG_FORMAT` | all | `json` | `pretty` for readable local logs (docker compose sets it) |

## Service addresses

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `QUERY_GRPC_URL` | gateway, ask | `http://127.0.0.1:50051` | The query service. A comma-separated list of URLs works too |
| `CATALOG_GRPC_URL` | gateway | not set | The catalog. Without it, pipeline routes answer 503 |
| `QUALITY_GRPC_URL` | gateway | not set | The quality service. Without it, the rejects route answers 503 |
| `ASK_GRPC_URL` | gateway | not set | The ask service. Without it, `/v1/ask` answers 503 (the all-in-one binary sets it) |
| `AGENTS_GRPC_URL` | gateway | not set | The agents service. Without it, the incident and agent settings routes answer 503 (the all-in-one binary sets it when `AGENTS_API_KEY` is set) |
| `QUERY_GRPC_ADDR`, `CATALOG_GRPC_ADDR`, `QUALITY_GRPC_ADDR`, `ASK_GRPC_ADDR`, `AGENTS_GRPC_ADDR` | each service | `0.0.0.0:50051`, `:50052`, `:50053`, `:50054`, `:50056` | gRPC listen addresses |
| `GRPC_DNS_REFRESH_SECS` | gateway, ask | `15` | How often callers look up every copy of a gRPC service |
| `GRPC_TIMEOUT_MS` | gateway, ask | `15000` | Deadline for each internal gRPC call |
| `GATEWAY_URL` | agents | `http://127.0.0.1:8000` | Where the agents call the gateway (the all-in-one binary sets it) |

## Gateway access

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `API_KEY` | gateway | not set | Legacy shared key |
| `LEGACY_KEY_SCOPES` | gateway | `read` | Scopes for `API_KEY` |
| `RATE_LIMIT_PER_MINUTE`, `RATE_LIMIT_BURST` | gateway | `300`, `100` | Per key, or per address without a key. Answers 429 with `Retry-After` |
| `TENANT_RATE_LIMIT_PER_MINUTE`, `TENANT_RATE_LIMIT_BURST` | gateway | `6000`, `1000` | All of one tenant's requests together, per gateway copy. `0` turns it off |
| `ASK_RATE_LIMIT_PER_MINUTE`, `ASK_RATE_LIMIT_BURST` | gateway | `20`, `5` | A second, tighter limit per key for `/v1/ask` |
| `TRUST_PROXY_HEADERS` | gateway | `false` | Use `X-Forwarded-For` for rate limits; only behind a proxy that sets it (Render does) |
| `ALLOWED_ORIGINS` | gateway | empty | Comma-separated CORS origins |
| `METRICS_TOKEN` | gateway | not set | Bearer token for `GET /metrics`; without it the route answers 404 |
| `UI_ENABLED` | gateway | `true` | Serve the web UI at `/ui/` |
| `OIDC_ISSUER` | gateway | not set | Turns on sign-in through this OpenID Connect provider |
| `OIDC_ALLOW_HTTP` | gateway | `false` | Allow a plain `http` issuer, for local Keycloak only |
| `OIDC_AUDIENCE`, `OIDC_ROLE_PREFIX`, `OIDC_TENANT_CLAIM` | gateway | `cdq-api`, `cdq-`, `tenant` | What tokens must carry, which roles become scopes, and the tenant claim |
| `OIDC_UI_CLIENT_ID` | gateway | `cdq-ui` | The public client the web UI signs in with |
| `OIDC_INTERNAL_URL` | gateway | not set | Where the gateway reaches the provider when browsers use another address (docker compose) |

## Query service

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `DATA_FILE_PATH` | query | `mcp-server-python/data/sample_data.csv` | CSV to serve (the image sets `/app/data/sample_data.csv`) |
| `QUERY_TIMEOUT_MS`, `QUERY_MEMORY_LIMIT_MB`, `QUERY_THREADS` | query | `10000`, `512`, `2` | DuckDB limits |
| `QUERY_PERSONAL_COLUMNS` | query | `name` | Comma-separated columns masked for keys without the `admin` scope in `/v1/ask` |
| `QUERY_SQL_MAX_ROWS` | query | `1000` | Most rows a checked query may return; the guard lowers any larger `LIMIT` |
| `QUERY_DATA_TENANT` | query | `DEFAULT_TENANT` | The tenant the data file belongs to; others get 404 |
| `QUERY_TENANT_MAX_CONCURRENT`, `QUERY_QUEUE_WAIT_MS` | query | `8`, `2000` | Queries one tenant may run at once per copy, and how long one waits for a slot before 429 |
| `QUERY_CACHE_MAX_MB`, `QUERY_CACHE_TTL_SECS` | query | `64`, `300` | Size and lifetime of the result cache. `0` MB turns it off |

## Questions (ask service)

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `ASK_MODEL_PROVIDER` | ask | `ollama` | `ollama`, `openai` (any OpenAI-style API) or `none` |
| `ASK_MODEL_URL`, `ASK_MODEL` | ask | `http://127.0.0.1:11434`, `llama3` for Ollama | Required for `openai` |
| `ASK_MODEL_API_KEY` | ask | not set | Bearer key for `openai`. Keep it as a host or GitHub secret |
| `ASK_MODEL_TIMEOUT_MS` | ask | `30000` | How long to wait for the model |

## Pipeline services

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `STORAGE_URL` | ingest, quality, lakewriter | `.cdq/storage` (image: `/data`) | Staged batches and lake files: a folder, `s3://bucket/prefix` or `gs://bucket/prefix`. All three must point at the same place |
| `AWS_ACCESS_KEY_ID`, `AWS_SECRET_ACCESS_KEY`, `AWS_SESSION_TOKEN`, `AWS_REGION` or `AWS_DEFAULT_REGION`, `AWS_ENDPOINT` | same, for `s3://` | not set | S3 credentials (or an instance role). `AWS_ENDPOINT` for S3-compatible stores |
| `GOOGLE_SERVICE_ACCOUNT` or `GOOGLE_APPLICATION_CREDENTIALS` | same, for `gs://` | not set | GCS service account for storage |
| `LAKE_GCS_HMAC_KEY_ID`, `LAKE_GCS_HMAC_SECRET` | lakewriter, for `gs://` | not set | DuckDB reads and writes GCS through HMAC keys |
| `LAKE_CATALOG` | lakewriter | `.cdq/lake/catalog.ducklake` | `postgres` (uses `DATABASE_URL`), a `postgres://` URL, or a local file. Use Postgres for anything shared |
| `LAKE_METADATA_SCHEMA` | lakewriter | `lake_catalog` | Postgres schema for the DuckLake catalog |
| `LAKE_EXTENSION_DIR` | lakewriter | DuckDB's default (image: `/app/duckdb-extensions`) | Where the ducklake, postgres and httpfs extensions are. The image ships them; `cdq-lakewriter install-extensions` fetches them |
| `FILE_SOURCE_ROOT` | ingest | not set (image: `/app/data`) | The only folder `file` sources may read. Without it, `file` sources are refused |
| `SOURCE_MAX_BYTES` | ingest | `536870912` (512 MB) | Largest source file, or REST response, accepted |
| `CDQ_SECRET_*` | ingest | not set | Connection URLs and API tokens for `postgres` and `rest` sources, named by a source's `url_env` or `token_env` |
| `POSTGRES_SOURCE_MAX_ROWS`, `POSTGRES_SOURCE_TIMEOUT_SECS` | ingest | `1000000`, `300` | Largest Postgres read, and its statement timeout |
| `REST_SOURCE_MAX_PAGES`, `REST_SOURCE_TIMEOUT_SECS` | ingest | `1000`, `30` | Most pages per REST read, and the time limit per request |
| `REST_ALLOW_HTTP`, `REST_ALLOW_PRIVATE_HOSTS`, `REST_USE_PROXY` | ingest | `false` | Only for local testing: plain `http`, private addresses, and the system proxy |
| `EVENT_ACK_WAIT_SECS`, `EVENT_MAX_DELIVER` | catalog, ingest, quality, lakewriter, agents | `30`, `8` | How long a message may be worked on before it is delivered again, and how many tries before the run fails |
| `QUALITY_DEGRADED_FRACTION` | quality | `0.1` | A batch that passes with more rejected rows than this still raises `checks.degraded` for the agents |
| `SCHEDULER_INTERVAL_SECS` | catalog | `30` | How often the catalog starts due scheduled runs and retries. `0` turns its scheduler off |
| `ALERT_WEBHOOK_URL`, `ALERT_WEBHOOK_TOKEN` | catalog | not set | Where alerts are POSTed, and an optional bearer token for it |
| `ALERT_REJECT_FRACTION` | catalog | `0.1` | Share of rejected rows that raises a `high_reject_rate` alert |

## Repair agents

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `AGENTS_API_KEY` | agents, all-in-one | not set | A gateway key made with `--scopes read,repair`. Without it the agents open no incidents |
| `AGENTS_MODEL_PROVIDER`, `AGENTS_MODEL_URL`, `AGENTS_MODEL`, `AGENTS_MODEL_API_KEY`, `AGENTS_MODEL_TIMEOUT_MS` | agents | `none`, not set, not set, not set, `30000` | The optional model that only reorders candidate fixes; same providers as `ASK_MODEL_*` |
| `AGENTS_MAX_MODEL_CALLS`, `AGENTS_MAX_TOKENS`, `AGENTS_MAX_TRIALS` | agents | `4`, `20000`, `2` | Limits per incident, for tenants without settings of their own |
| `AGENTS_MAX_INCIDENTS_PER_DAY`, `AGENTS_MAX_TRIALS_PER_DAY` | agents | `50`, `20` | Limits per tenant per day |
| `AGENTS_HTTP_TIMEOUT_MS` | agents | `15000` | Time limit for each call to the gateway |

## Metrics and tracing

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `METRICS_ADDR` | every service but the gateway | not set | Address for the Prometheus metrics endpoint, such as `0.0.0.0:9464` |
| `OTEL_EXPORTER_OTLP_ENDPOINT` (or `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT`) | all | not set | Send traces to an OTLP/gRPC collector. Other `OTEL_*` variables (headers, sampling) work as usual |
| `OTEL_SERVICE_NAME` | all | `cdq-<service>` | The service name on traces |

## Test only

| Variable | Used by | Default | Purpose |
| --- | --- | --- | --- |
| `CDQ_ENABLE_TEST_FAULTS`, `CDQ_TEST_CRASH_AT` | gateway, pipeline services | `false`, not set | Only for the parity and end-to-end tests. Never in production |
| `TEST_DATABASE_URL`, `TEST_NATS_URL`, `CDQ_LAKE_TESTS` | tests | not set | Turn on the tests that need Postgres, NATS or the DuckDB lake extensions |

# API reference

The gateway is the only public service. It listens on `PORT` (8000).

```mermaid
flowchart LR
    req["Request"] --> who{"Who is calling?"}
    who -->|"Per-user key"| hash["Argon2 hash check"]
    who -->|"Shared API_KEY"| legacy["Scopes from LEGACY_KEY_SCOPES"]
    who -->|"OIDC token"| oidc["Signature, issuer,<br/>audience, expiry"]
    who -->|"Bad key"| e401["401"]
    hash & legacy & oidc --> scope{"Has the route's scope?"}
    scope -->|"No"| e403["403"]
    scope -->|"Yes"| limit{"Within key and<br/>tenant limits?"}
    limit -->|"No"| e429["429 + Retry-After"]
    limit -->|"Yes"| call["Signed internal gRPC call<br/>to the right service"]
```

## Authentication

Send a key as `X-API-Key: ...` or `Authorization: Bearer ...`. With
`OIDC_ISSUER` set, the gateway also takes access tokens from an OpenID Connect
provider as `Authorization: Bearer ...` (see [Sign-in](sign-in-and-ui.md)).

There are three ways keys work:

- **Per-user keys** (with `DATABASE_URL` set). Each person gets their own key:

  ```bash
  cdq-gateway keys create --user NAME --scopes read,run,admin [--tenant T] [--label L]
  cdq-gateway keys list [--tenant T]
  cdq-gateway keys revoke KEY_ID
  ```

  In the Docker image the binary is `/app/service`, so use
  `docker compose exec gateway /app/service keys create ...`. A key is printed
  once and only an Argon2 hash is stored. A revoked key stops working within
  60 seconds. Key creation and revocation, and source and pipeline changes,
  are written to the audit log.
- **The shared `API_KEY`**, as in the Python server. It acts for the default
  tenant with the scopes in `LEGACY_KEY_SCOPES` (default `read`).
- **No key at all**, when neither `API_KEY` nor `DATABASE_URL` is set. The
  server is then open for reading only.

### Scopes

| Scope | Allows |
| --- | --- |
| `read` | Query data, read schemas, runs, rejects, incidents and pipeline versions |
| `run` | Start runs, retries and due scheduled runs |
| `admin` | Register sources and pipelines, roll back tables, approve or reject fixes, read the audit log, dead letters and alerts, see unmasked personal columns |
| `repair` | Only for the repair agents: read run and check records and start trial runs on copies. Never given through sign-in |

### Limits

Each key (or each address, without a key) is limited to
`RATE_LIMIT_PER_MINUTE` requests (300, burst 100), and each tenant to
`TENANT_RATE_LIMIT_PER_MINUTE` (6000, burst 1000) per gateway copy.
`POST /v1/ask` has a second, tighter limit per key (`ASK_RATE_LIMIT_PER_MINUTE`,
20, burst 5), since each question costs a model call. Over a limit, the
gateway answers 429 with `Retry-After`.

## Routes

### Health and legacy routes

The gateway serves the Python server's routes unchanged, so older clients keep
working.

| Route | Scope | What it does |
| --- | --- | --- |
| `GET /` | none | `{"message": "Custom Data Query Server is running."}` |
| `GET /health` | none | `{"status": "ok", "records": N}` |
| `GET /ready` | none | 200 when data is loaded and the database answers |
| `GET /schema` | read | Columns, known values and ranges of the data file |
| `POST /query` | read | `{filters, ranges, search, sort, limit, offset}`; unknown fields answer 422 |
| `GET /metrics` | bearer `METRICS_TOKEN` | Prometheus metrics for the gateway. Answers 404 unless `METRICS_TOKEN` is set |

### Data

| Route | Scope | What it does |
| --- | --- | --- |
| `POST /v1/query`, `GET /v1/schema` | read | The same as `/query` and `/schema` |
| `POST /v1/ask` | read | `{"question": "..."}` (up to 500 characters) or `{"sql": "SELECT ..."}` (up to 4000), with optional `limit` (1 to 100, default 20) and `offset`. Answers the SQL that ran, `columns`, `data`, `metadata`, `masked_columns` and `model`. A refused question answers 422 with `reason`. See [Questions](ask.md) |
| `GET /v1/audit?limit=` | admin | The tenant's audit log, newest first: questions asked, the SQL, refusals, key and pipeline changes. Needs `DATABASE_URL` |
| `GET /v1/whoami` | any key | The key's tenant, subject and scopes |

### Sources, pipelines and runs

| Route | Scope | What it does |
| --- | --- | --- |
| `POST /v1/sources` | admin | Register a source: `{"name", "kind": "file"\|"s3"\|"postgres"\|"rest", "settings": {...}}`. Settings hold no secrets |
| `POST /v1/pipelines` | admin | Register a pipeline (body below) |
| `GET /v1/pipelines?limit=&page_token=` | read | Pipelines with their cursor, retry settings, last run and next scheduled time |
| `GET /v1/pipelines/{id}` | read | One pipeline, the same shape |
| `GET /v1/pipelines/{id}/versions` | read | Every config version, newest first, with who changed it and which incident it came from |
| `POST /v1/pipelines/{id}/runs` | run | Request a run; answers 202 with the run record. Optional body for a backfill (below) |
| `GET /v1/runs?pipeline_id=&status=&limit=&page_token=` | read | Runs, newest first. `next_page_token` fetches the next page |
| `GET /v1/runs/{id}` | read | A run: status, rows read, loaded and rejected, the error and the lake snapshot |
| `GET /v1/runs/{id}/checks` | read | How the run's batch did on each check, and the columns the source sent |
| `POST /v1/runs/{id}/retry` | run | Start a new try of a failed run (with the same backfill range, if it had one). Each run can be retried once; retry the newest try to go again |
| `GET /v1/tables/{table}/rejects?run_id=&limit=` | read | Rejected rows with the checks they failed (newest first, at most 1000) |
| `POST /v1/schedules/run-due` | run | Start every scheduled pipeline whose cron time has come; each due time starts at most one run |

### Operations

| Route | Scope | What it does |
| --- | --- | --- |
| `POST /v1/tables/{table}/rollback` | admin | `{"snapshot_id": N}`. Puts the table back as it was at that snapshot, as a new snapshot, so nothing is lost and a rollback can itself be undone. Answers 202; one rollback per table at a time |
| `GET /v1/rollbacks/{id}` | read | `requested`, `done` (with the new snapshot and row count) or `failed` (with the reason) |
| `GET /v1/dead-letters?limit=` | admin | Events a service gave up on after every try, newest first, with the error |
| `GET /v1/alerts?limit=` | admin | Alerts raised, and whether the webhook took them |

### Repair agents

| Route | Scope | What it does |
| --- | --- | --- |
| `GET /v1/incidents?state=&pipeline_id=&limit=` | read | Repair incidents, newest first |
| `GET /v1/incidents/{id}` | read | One incident: the cause, the proposed fix, the trial and every ledger entry |
| `POST /v1/incidents/{id}/approve` | admin | `{"rerun": true}` (the default). Applies the proposed fix as a new config version and, with `rerun`, runs the pipeline again |
| `POST /v1/incidents/{id}/reject` | admin | `{"reason": "..."}` (up to 500 characters) |
| `POST /v1/pipelines/{id}/trials` | repair or admin | `{"base_run_id", "change": {"columns", "checks", "column_map", "max_reject_fraction"}}`. Runs the failed run's batch again with the new config on a copy of the table, never committed. Answers 202 |
| `GET /v1/agents/settings`, `PUT /v1/agents/settings` | admin | The tenant's agent limits and its `auto_apply` list (only `column_map` and `reject_threshold` may be listed) |

### Web UI

`GET /ui/` serves the read-only incidents page (see [the web UI](sign-in-and-ui.md#the-web-ui)).
`UI_ENABLED=false` turns it off.

## Request bodies

### Register a pipeline

```json
{
  "name": "orders",
  "source_id": "SOURCE_ID",
  "target_table": "orders",
  "write_mode": "merge",
  "primary_key": ["id"],
  "columns": {"id": "bigint", "amount": "double", "updated_at": "timestamp"},
  "checks": [{"check": "not_null", "column": "id"}],
  "max_reject_fraction": 0.0,
  "schedule": "0 * * * *",
  "cursor_column": "updated_at",
  "max_retries": 3,
  "retry_delay_secs": 300
}
```

`write_mode` is `append`, `merge` or `replace`. `max_retries` is 0 to 10
(default 0) and `retry_delay_secs` 10 to 86400 (default 300). See
[Pipelines](pipelines.md) for sources, column types, checks and schedules.

### Backfill

`POST /v1/pipelines/{id}/runs` with no body is a normal run. With
`{"backfill": true, "from": "2026-01-01", "to": "2026-01-31"}` it reloads a
range of cursor values (both ends included, either may be left out) without
moving the pipeline's stored cursor.

## Errors

Errors are JSON with a short message (`detail`, or `error` for a bad
request) and never include internal error text from DuckDB or the database.
The codes: 400 (bad request), 401 (no or bad key), 403 (missing scope), 404
(not found, or another tenant's data), 409 (a conflict, such as a rollback
already running or a pipeline that changed since a fix was proposed), 413
(body too large), 422 (invalid body or a refused question), 429 (a rate or
concurrency limit), 503 (a service the route needs isn't configured, or the
model is down), 504 (an internal call timed out).

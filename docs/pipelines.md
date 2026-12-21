# Pipelines and operations

A pipeline reads one source, types and checks the rows, and writes the rows
that pass to one lake table. This page covers how to describe sources and
pipelines, and how to watch and fix runs. For the routes, see the
[API reference](api.md). For how a run moves between services, see
[Architecture](architecture.md#a-pipeline-run).

```mermaid
flowchart LR
    src["Source<br/>file, s3/gs, postgres, rest"] --> read["ingest reads<br/>(only rows past the cursor)"]
    read --> types["quality: turn columns<br/>into their types"]
    types --> checks["quality: run the checks"]
    checks -.->|"failing rows"| rejects[("quality.rejects")]
    checks --> share{"Rejected share above<br/>max_reject_fraction?"}
    share -->|"Yes"| fail["Run fails;<br/>nothing reaches the lake"]
    share -->|"No"| write["lakewriter:<br/>append, merge or replace"]
    write --> table[("New snapshot of<br/>lake.tenant.table")]
```

## Sources

Register a source with `POST /v1/sources` and a `kind`:

| Kind | Settings | How it reads |
| --- | --- | --- |
| `file` | `{"path": "relative/to/FILE_SOURCE_ROOT.csv"}` | Whole file on every run. Only files under `FILE_SOURCE_ROOT` on the ingest service; without it, `file` sources are refused |
| `s3` | `{"url": "s3://bucket/key.csv"}` or `gs://...` | Whole object on every run, with the storage credentials |
| `postgres` | `{"url_env": "CDQ_SECRET_SHOP_DB", "schema": "public", "table": "orders", "columns": [...]}` | One read-only transaction; incremental with a cursor |
| `rest` | `{"url": "https://...", "records_path": "/data", "query": {...}, "token_env": "CDQ_SECRET_SHOP_API", "pagination": {...}, "cursor_param": "updated_since"}` | Page by page; incremental with a cursor |

- `file` and `s3` also take `"format": "csv"|"parquet"`, `"delimiter"` and
  `"has_header"`.
- **Secrets never go in settings.** `url_env` and `token_env` name an
  environment variable on the ingest service that holds the connection URL or
  token. The name must start with `CDQ_SECRET_`, so a source can't read the
  service's own `DATABASE_URL` or other settings.
- `postgres`: `schema` defaults to `public` and `columns` to every column.
  Reads stop at `POSTGRES_SOURCE_MAX_ROWS` and `POSTGRES_SOURCE_TIMEOUT_SECS`.
- `rest`: `records_path` is a JSON pointer to the records array. `pagination`
  is `{"type": "none"}` (default), `{"type": "page", "param": "page", "start":
  1, "size_param": "per_page", "size": 100}` or `{"type": "next_link",
  "pointer": "/links/next"}`. `token_env` is sent as a bearer token. Only
  `https` URLs on public addresses are allowed, and redirects and next links
  must stay on the same host. Reads stop at `REST_SOURCE_MAX_PAGES`, and each
  response at `SOURCE_MAX_BYTES`.

## Pipelines

### Columns

A map of column name to type: `string`, `bigint`, `double`, `boolean`,
`date` or `timestamp`. A value that doesn't convert fails the
`type(column)` check. Columns not listed are dropped. With no columns at all,
every column is kept as text.

### Checks

| Check | Extra fields |
| --- | --- |
| `{"check": "not_null", "column": "id"}` | |
| `unique` | |
| `accepted_values` | `"values": [...]` |
| `range` | `"min"` and/or `"max"` |
| `max_length` | `"max"` |

A `merge` pipeline also checks that its key is present and unique. If more
than `max_reject_fraction` of the rows fail (default 0), the run fails and
nothing reaches the lake.

### Write modes

- `append` adds the rows.
- `merge` updates rows with the same `primary_key` and adds new ones.
- `replace` swaps the table's contents.

### Incremental loads

Give a `postgres` or `rest` pipeline a `cursor_column`: a column that only
grows, such as an id or an `updated_at` stamp. Each run then reads only rows
past the cursor where the last committed run stopped, and the new cursor is
stored when the run commits, never before. A backfill reads its own range and
leaves the stored cursor alone. Two runs of one pipeline at the same time may
read the same rows; with `write_mode: "merge"` that is harmless.

### Schedules

`schedule` is a five-field cron expression in UTC. The catalog checks for due
pipelines every `SCHEDULER_INTERVAL_SECS` (30) and starts each due time once,
even with several catalogs running. A missed time runs once when the catalog
is back.

The GitHub workflow `scheduled-runs.yml` also calls `/v1/schedules/run-due`
every 15 minutes, which helps on a free host that sleeps. Set
`SCHEDULER_INTERVAL_SECS=0` to leave scheduling to it alone.

### Retries

With `max_retries` above 0, a run that failed because its source stayed
unreachable through every try is started again by the catalog after
`retry_delay_secs`, doubling each time (at most a day). Failures that won't
pass on their own (bad settings, failed checks) are not retried by
themselves; `POST /v1/runs/{id}/retry` starts one by hand.

## Looking at results

- `GET /v1/runs/{id}` shows a run's status, row counts, error and snapshot.
- `GET /v1/runs/{id}/checks` shows how the batch did on each check.
- `GET /v1/tables/{table}/rejects` lists rejected rows with the checks they
  failed.
- `cdq-lakewriter inspect --table T [--tenant default] [--key id]` prints a
  lake table's rows.

## Operations

```mermaid
flowchart TD
    ev["A service takes an event"] --> saved{"Work saved?"}
    saved -->|"Yes"| ack["Acknowledge"]
    saved -->|"No"| again["NATS delivers it again<br/>after EVENT_ACK_WAIT_SECS"]
    again --> last{"Last try?<br/>(EVENT_MAX_DELIVER)"}
    last -->|"No"| ev
    last -->|"Yes"| dlq["Copy to CDQ_DEAD_LETTERS"]
    dlq --> failed["Run marked failed"]
    failed --> alert["Alert raised;<br/>webhook POST if set"]
    failed --> retry{"Source unreachable and<br/>max_retries left?"}
    retry -->|"Yes"| auto["Catalog starts a new try after<br/>retry_delay_secs, doubling"]
    retry -->|"No"| hand["Retry by hand:<br/>POST /v1/runs/id/retry"]
```

### Dead letters

When a service has tried an event `EVENT_MAX_DELIVER` times (8), it copies it
to the `CDQ_DEAD_LETTERS` stream (subject `dlq.<service>.<original subject>`,
kept 30 days) before giving up. The catalog records each one, marks the run
failed and raises an alert. `GET /v1/dead-letters` lists them.

### Alerts

The catalog raises one alert per run and kind:

- `run_failed`
- `dead_letter`
- `high_reject_rate`, when more than `ALERT_REJECT_FRACTION` (10%) of rows
  are rejected
- `rollback_failed`

With `ALERT_WEBHOOK_URL` set, it POSTs each one as JSON (`id`, `kind`,
`message`, `tenant_id`, `run_id`, `pipeline_id`, `created_at`, and `text` for
Slack incoming webhooks), with an `Idempotency-Key` header and
`Authorization: Bearer ALERT_WEBHOOK_TOKEN` if that is set. A webhook that
fails is tried again with growing waits, up to 10 times, so it may receive the
same alert twice; use the key to drop repeats. `GET /v1/alerts` lists them.

### Rollbacks

`POST /v1/tables/{table}/rollback` with a snapshot id from a committed run of
that table (see `GET /v1/runs`) or from an earlier rollback. The lake writer
writes the old rows as a new snapshot, so the history stays and the rollback
can be undone the same way.

### Metrics

Each service serves Prometheus metrics at `METRICS_ADDR` (for example
`0.0.0.0:9464`) when set. The gateway serves its own at `GET /metrics` behind
`METRICS_TOKEN` instead, since it is public. Names start with `cdq_`: events
handled and dead-lettered, outbox relay counts, runs started, alerts,
rollbacks, rows read and rejected, model calls in flight, cache hits and
misses (`cdq_query_cache_total{result}`), and HTTP requests and their
duration by route.

### Tracing

With `OTEL_EXPORTER_OTLP_ENDPOINT` set (any OTLP/gRPC collector, such as
Grafana Cloud, Honeycomb or a local Jaeger), every service sends traces. A
trace follows a run from the gateway through the catalog, NATS (in a
`traceparent` header) and each pipeline service.

### Logs

Logs are JSON by default, with the service name on every line.
`LOG_FORMAT=pretty` gives readable output for local work (docker compose sets
it), and `LOG_LEVEL` sets the level.

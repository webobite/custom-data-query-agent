# Deployment and CI/CD

## CI workflows

Everything lives in `.github/workflows`. Every action is pinned to a full
commit SHA, and Dependabot keeps the pins and the Cargo, pip, npm and Docker
dependencies current, once a week.

```mermaid
flowchart LR
    pr["Push or pull request"] --> rust["rust.yml"]
    pr --> ci["ci.yml (legacy apps)"]
    pr --> codeql["codeql.yml"]
    pr --> rustdoc["rustdoc.yml"]
    rustdoc -->|"on main, when turned on"| pages["API docs on GitHub Pages"]
    main["Push to main"] --> ci
    ci -->|"passes"| deploy["deploy.yml"]
    deploy --> ghcr["Python server image<br/>to GHCR"]
    ghcr --> render["Render deploy hook"]
    render --> health["Wait for /health"]
    cron["Every 15 minutes"] --> sched["scheduled-runs.yml"]
    sched -->|"POST /v1/schedules/run-due"| gw["Hosted gateway"]
```

### `rust.yml` (pushes to `main`, every pull request)

| Job | What it checks |
| --- | --- |
| Format and clippy | `cargo fmt --check` and `cargo clippy -D warnings` |
| Tests (per crate) | `cargo test` for each crate, with Postgres and NATS where needed |
| Pipeline end to end | `e2e/run.sh`: runs land exactly once when services stop at seven points mid-run |
| Load test at the stage 1 target | `loadtest/run-stage1.sh` (below) |
| Deploy files and web UI | Renders the Kubernetes overlay, parses the Render Blueprint and Keycloak realm, checks docker compose with and without the sign-in profile, and checks the UI script parses |
| Ask attack set | `cargo test -p cdq-ask --test attacks` (see [Questions](ask.md#the-attack-set)) |
| Repair agents seeded failures | `cargo test -p cdq-agents --test gate` (see [Repair agents](repair-agents.md#the-seeded-failures-ci-gate)) |
| Python tests against Rust | `parity/run.sh split` and `parity/run.sh allinone`: the original Python suite against the Rust gateway |
| Licenses and advisories | `cargo deny check` and `cargo audit --deny warnings` |
| Protobuf lint and breaking changes | `buf lint` and a breaking-change check against the base branch |
| Container | Builds the all-in-one image, smoke tests it, and checks it ships the DuckDB lake extensions |

### `ci.yml` (the legacy apps)

Ruff, pytest and `pip-audit` for `mcp-server-python`; type-check, build,
tests and `npm audit` for `mcp-agent-typescript`; and a Docker build and smoke
test of the Python server image.

### `codeql.yml`

Static security analysis for Python, TypeScript and Rust on pushes to `main`,
pull requests and once a week.

### `rustdoc.yml`

Builds the API docs for every workspace crate with
`cargo doc --workspace --no-deps`, with `RUSTDOCFLAGS=-D warnings` so a broken
doc link or bad HTML in a doc comment fails the build. It adds a landing page
that lists every crate (`.github/scripts/rustdoc-index.sh`). On `main` it can
publish the docs to GitHub Pages; that stays off until you turn it on (step 14
below), and until then the deploy job is skipped.

### `deploy.yml`

After CI passes on a push to `main` (or by hand), it publishes the **Python
server** image to `ghcr.io/<owner>/pipewright/query-server`,
triggers a Render deploy through the `RENDER_DEPLOY_HOOK_URL` secret, and
waits for `/health` at the `RENDER_SERVICE_URL` variable. Without the secret
it publishes the image and skips the deploy. `render.yaml` describes that
free Render web service.

Moving the deployment to the Rust image is a separate, deliberate step: point
the workflow and the Blueprint at `docker/Dockerfile` with
`SERVICE=allinone` (or use the stage 1 layout below).

### `scheduled-runs.yml`

Every 15 minutes it calls `POST /v1/schedules/run-due` on the gateway. It
needs the repository variable `CDQ_GATEWAY_URL` and the secret
`CDQ_RUN_API_KEY` (a key with the `run` scope). Until both exist, it does
nothing and passes.

## Images

`docker/Dockerfile` builds any service: `--build-arg SERVICE=gateway` (or
`query`, `ask`, `catalog`, `ingest`, `quality`, `lakewriter`, `agents`,
`allinone`). The binary is `/app/service`, it runs as a non-root user, logs
JSON, and ships the sample data at `/app/data` and the DuckDB lake extensions
at `/app/duckdb-extensions`.

## Hosting options

### One machine: the all-in-one binary

`cdq-allinone` runs every service in one process, which fits a free or small
host. It serves the query API with no other settings. With `DATABASE_URL` and
`NATS_URL` it runs the whole pipeline too, and with `AGENTS_API_KEY` the
repair agents. On a free Render web service, the scheduled-runs workflow wakes
it.

### Stage 1: each service on its own

```mermaid
flowchart TB
    internet["Internet"] --> ingress["Ingress / Render web service"]
    ingress --> gw1["gateway"] & gw2["gateway"]
    subgraph scaled["Private services, each scaled on its own signal"]
        q1["query"]
        q2["query"]
        ask["ask<br/>(model calls waiting)"]
        catalog["catalog"]
        ingest["ingest<br/>(NATS backlog)"]
        quality["quality<br/>(NATS backlog)"]
        lakewriter["lakewriter"]
        agents["agents"]
    end
    gw1 & gw2 --> q1 & q2 & ask & catalog & quality & agents
    ask --> q1 & q2
    pg[("Postgres")]
    nats[("NATS")]
    bucket[("Bucket")]
    catalog & ingest & quality & lakewriter & agents --> nats
    ingest & quality & lakewriter --> bucket
    catalog & ingest & quality & lakewriter & agents & gw1 & gw2 --> pg
```

These deploy files exist, but nothing in this repository applies them:

- **Kubernetes:** `deploy/k8s/overlays/stage1` runs two gateway and two query
  copies and one of each other service, with KEDA rules that scale each
  service on its own signal (gateway and query on CPU and requests, ask on
  questions waiting for the model, ingest and quality on their NATS backlog).
  Only the gateway takes traffic from outside, and everything runs as non-root
  with a read-only root filesystem. `kubectl kustomize
  deploy/k8s/overlays/stage1` shows what it would make.
- **Render:** `deploy/render/render.stage1.yaml` is the same layout as a
  Blueprint. Render scales on CPU and memory only, and needs a paid workspace
  for private services and more than one copy (a Professional one for
  autoscaling). Services reach each other at `<name>-discovery`.

## The load test (stage 1 gate)

`loadtest/run-stage1.sh` starts the request path in the stage 1 layout on one
machine (gateway x2, query x2, ask x1, each its own process), makes 50
per-user keys, and sends a fixed rate of requests: 70% `/v1/query` with varied
filters, 15% `/v1/ask` with SQL, and 15% `/v1/ask` with a question. A stand-in
model answers questions after 1.5 to 2 seconds, about what a hosted model
takes. The goals are p95 `/v1/query` under 300 ms, p95 `/v1/ask` under 3 s and
at most 1% errors; the script exits non-zero when one is missed.

```sh
DATABASE_URL=postgres://cdq:ci@127.0.0.1:5432/cdq loadtest/run-stage1.sh
RATE=100 DURATION=300 loadtest/run-stage1.sh   # other figures
```

The default rate, 50 requests a second, assumes 1,000 people each sending
about 3 requests a minute at a busy moment. `cdq-load run --help` lists the
options; point `--target` at a hosted gateway to test a real host.

## Setup that is yours to do

Nothing in this repository needs a paid service or a new account, and nothing
has been created for you. When you want to host it:

1. **Postgres.** Render's free Postgres works to start (it is deleted 30 days
   after creation unless you upgrade). Put its internal URL in `DATABASE_URL`
   on the services that need it. Moving to GCP Cloud SQL or AWS RDS later
   means changing only `DATABASE_URL`.
2. **NATS.** The Synadia Cloud free plan works. Create the account, download a
   user's `.creds` file, and give its contents to the services as the
   `NATS_CREDS` secret, with `NATS_URL=tls://connect.ngs.global`.
3. **Secrets.** Generate `INTERNAL_TOKEN_SECRET` with `openssl rand -hex 32`.
   Store it, `DATABASE_URL` and `NATS_CREDS` only as host or GitHub secrets,
   never in the repository.
4. **Storage for the lake.** A local folder works for trying it out but is
   lost when a free Render service restarts. For anything you keep, create a
   bucket:
   - AWS: an S3 bucket and an IAM user or role limited to it. Set
     `STORAGE_URL=s3://bucket/cdq` and the `AWS_*` secrets on ingest, quality
     and the lake writer.
   - GCP: a GCS bucket and a service account limited to it, plus an HMAC key
     for that account (DuckDB needs it). Set `STORAGE_URL=gs://bucket/cdq`,
     `GOOGLE_SERVICE_ACCOUNT` (the JSON) and `LAKE_GCS_HMAC_KEY_ID` /
     `LAKE_GCS_HMAC_SECRET`.
5. **Lake catalog.** Set `LAKE_CATALOG=postgres` on the lake writer, so table
   versions live in the same Postgres (schema `lake_catalog`).
6. **Source credentials.** For each `postgres` or `rest` source, add its
   connection URL or API token to the ingest service as a secret named
   `CDQ_SECRET_<SOMETHING>`, and put that name in the source's `url_env` or
   `token_env`. Use a database user that can only read the tables it needs.
7. **Scheduled runs.** In the repository settings, add the variable
   `CDQ_GATEWAY_URL` (the gateway's public address) and the secret
   `CDQ_RUN_API_KEY` (a key made with `keys create --scopes run`).
8. **A model for questions.** Run Ollama yourself (`ollama pull llama3`, then
   point `ASK_MODEL_URL` at it), or sign up for a hosted model API and set
   `ASK_MODEL_PROVIDER=openai`, `ASK_MODEL_URL`, `ASK_MODEL` and the
   `ASK_MODEL_API_KEY` secret. Without a model, `/v1/ask` still runs SQL and
   everything else keeps working.
9. **Repair agents.** Make their key with
   `cdq-gateway keys create --user agents --scopes read,repair`, set it as
   `AGENTS_API_KEY` on the agents service, and set `AGENTS_GRPC_URL` on the
   gateway. By default no fix is applied without approval.
10. **Sign-in provider.** See [Sign-in](sign-in-and-ui.md#for-real-use).
11. **Alerts (optional).** Create an incoming webhook (a Slack incoming
    webhook works as is) and set it as the catalog's `ALERT_WEBHOOK_URL`
    secret.
12. **Tracing and metrics (optional).** Sign up for a collector with a free
    tier (Grafana Cloud, Honeycomb) and set `OTEL_EXPORTER_OTLP_ENDPOINT` and
    its `OTEL_EXPORTER_OTLP_HEADERS` as secrets. For gateway metrics, generate
    `METRICS_TOKEN` with `openssl rand -hex 32`.
13. **Stage 1 hosting.** Running each service on its own needs a paid plan
    somewhere. On Render, load `deploy/render/render.stage1.yaml` as a
    Blueprint in a paid workspace. On Kubernetes, install KEDA and Prometheus,
    create the `cdq-secrets` Secret
    (`kubectl -n cdq create secret generic cdq-secrets --from-literal=INTERNAL_TOKEN_SECRET=... --from-literal=DATABASE_URL=...`),
    change the host in `ingress.yaml` and apply the stage 1 overlay. Either
    way, run `cdq-load run --target https://your-host ...` against it before
    you rely on it; the CI figures come from one machine.
14. **API docs on GitHub Pages (optional).** In the repository settings, set
    **Pages > Build and deployment > Source** to **GitHub Actions**, then add
    the Actions variable `RUSTDOC_PAGES` with the value `true`. The next push
    to `main` publishes the docs at `https://webobite.github.io/pipewright/`.

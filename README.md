<p align="center">
  <img src="docs/assets/logo.svg" width="140" alt="Pipewright logo: a hex nut holding a pipe with data flowing through it">
</p>

# Pipewright

Pipewright is a data pipeline and query service written in Rust. (A wright
is a builder.) It loads data from files, buckets, Postgres databases and REST
APIs, checks every row, stores the result as versioned tables, and lets people
ask questions about the data in plain language. Every question becomes one SQL
`SELECT` that a SQL guard checks before it runs read-only.

> Pipewright was called custom-data-query-agent until December 2026. The `cdq`
> prefix on its binaries, crates and settings comes from that name and stays
> as it is, so existing setups keep working.

The services are small Rust programs that talk over gRPC and NATS. They run
as separate processes that scale on their own, or together as one binary on a
single small machine. The database, storage, model and tenancy mode are all
chosen by configuration.

## What it does

- **Pipelines.** Register a source and a pipeline, and each run reads the
  source, types and checks the rows, and commits the passing rows to a
  [DuckLake](https://ducklake.select/) table (Parquet files, with the table
  versions kept in Postgres). Runs land exactly once, even when a service
  stops part way.
- **Incremental loads and schedules.** Postgres and REST sources read only
  what is new since the last committed run. Pipelines run on a cron schedule,
  retry when a source is unreachable, and can backfill a range.
- **Questions in plain language.** `POST /v1/ask` has a model (a local Ollama
  or any OpenAI-style API) write SQL. The SQL guard refuses anything but a
  safe `SELECT`, personal columns are masked for non-admin keys, and every
  question is written to an audit log.
- **Repair agents.** When a run fails, agents find the cause (a renamed
  column, a type change, a check that is too strict), try a config fix on a
  copy of the table, and wait for an admin to approve it. Every claim they
  make cites evidence in an append-only ledger.
- **Operations.** Dead letters, alerts to a webhook, table rollbacks,
  Prometheus metrics and OpenTelemetry traces.
- **Access.** Per-user API keys with scopes, sign-in through an OpenID
  Connect provider such as Keycloak, single-team or multi-tenant mode, and
  rate limits per key and per tenant.
- **Web UI.** `/ui/` shows repair incidents and the evidence behind each fix.

## Architecture

```mermaid
flowchart LR
    client["cdq CLI, curl, web UI<br/>(API keys or sign-in tokens)"]
    model["Ollama or an<br/>OpenAI-style API"]

    subgraph cdq["Pipewright"]
        gateway["gateway<br/>public HTTP API"]
        ask["ask"]
        query["query<br/>DuckDB, read-only"]
        catalog["catalog"]
        quality["quality"]
        agents["agents"]
        ingest["ingest"]
        lakewriter["lakewriter"]
    end

    nats[("NATS JetStream")]
    pg[("Postgres")]
    lake[("DuckLake tables<br/>Parquet + Postgres catalog")]

    client -->|HTTP| gateway
    gateway -->|gRPC| ask
    gateway -->|gRPC| query
    gateway -->|gRPC| catalog
    gateway -->|gRPC| quality
    gateway -->|gRPC| agents
    ask -->|gRPC| query
    ask -->|HTTP| model
    agents -->|HTTP, own key| gateway

    catalog -->|outbox events| nats
    nats --> ingest
    nats --> quality
    nats --> lakewriter
    nats --> agents
    lakewriter --> lake
    catalog --- pg
```

A pipeline run moves through the services like this:

```mermaid
flowchart LR
    catalog -->|run.requested| ingest
    ingest -->|batch.staged| quality
    quality -->|batch.passed| lakewriter
    lakewriter -->|batch.committed| catalog
    ingest -.->|run.failed| catalog
    quality -.->|run.failed| catalog
    lakewriter -.->|run.failed| catalog
```

Only the gateway is reachable from outside. It checks the caller, then signs
a short-lived internal token for each gRPC call. Pipeline steps hand work to
each other through NATS events written with a transactional outbox. See
[Architecture](docs/architecture.md) for the full picture.

| Service | What it does |
| --- | --- |
| `gateway` | The public HTTP API: API keys, sign-in, scopes, rate limits, the web UI |
| `query` | Runs filters and checked SQL with DuckDB, with per-tenant limits and a result cache |
| `ask` | Turns a question into SQL with a model, checks it with the SQL guard, runs it through `query` |
| `catalog` | Sources, pipelines, schedules, runs, retries, alerts and dead letters |
| `ingest` | Reads a source through its connector and stages the rows as Parquet |
| `quality` | Types the columns, runs the checks with Polars, keeps rejected rows |
| `lakewriter` | Commits passing rows to DuckLake once per run; table rollbacks |
| `agents` | Repair agents: triage, investigator, fixer and reviewer |
| `allinone` | Every service in one process, for one small machine |

## Quick start

You need Rust 1.95 or newer. Docker is needed for the full stack.

Run everything in one process, with no database (it serves the sample data):

```bash
cargo run --bin cdq-allinone            # http://localhost:8000
curl localhost:8000/health
```

The first build takes a few minutes. The
[Local setup walkthrough](docs/local-setup.md) shows what each step should
print, with screenshots, and which warnings are safe to ignore.

Run the full stack with Postgres, NATS and every service:

```bash
cp .env.example .env                    # set INTERNAL_TOKEN_SECRET (openssl rand -hex 32)
docker compose up --build               # gateway on http://localhost:8000
docker compose exec gateway /app/service keys create --user you --scopes read,run,admin
```

Load the sample pipeline and ask a question with the CLI:

```bash
CDQ_API_KEY=your-key pipelines/sample/create.sh
cargo build --release -p cdq-cli
CDQ_API_KEY=your-key target/release/cdq ask "How many people work in each department?"
```

Questions need a model. With none set up, `cdq sql "SELECT ..."` and
`POST /v1/query` still work. See [Getting started](docs/getting-started.md)
for every way to run it, the tests, and the sample pipeline.

## Documentation

| Page | What it covers |
| --- | --- |
| [Local setup walkthrough](docs/local-setup.md) | The quickest first run, step by step with screenshots: build, health check, first query |
| [Getting started](docs/getting-started.md) | Running locally, the sample pipeline, running the tests |
| [Architecture](docs/architecture.md) | Services, contracts, events, exactly-once runs, tenancy and scaling |
| [API reference](docs/api.md) | Authentication, scopes, API keys and every route |
| [Pipelines and operations](docs/pipelines.md) | Sources, columns, checks, schedules, retries, alerts, rollbacks, metrics |
| [Questions and the CLI](docs/ask.md) | `POST /v1/ask`, the SQL guard, masking, models, the `cdq` CLI |
| [Repair agents](docs/repair-agents.md) | How failed runs are diagnosed and fixed, and the safety rules |
| [Sign-in and the web UI](docs/sign-in-and-ui.md) | OpenID Connect, Keycloak locally, the `/ui/` page |
| [Configuration](docs/configuration.md) | Every environment variable, with defaults |
| [Deployment and CI/CD](docs/deployment.md) | Workflows, hosting options, the load test, setup that is yours to do |
| [Security](docs/security.md) | Trust boundaries, secrets, attack sets and dependency checks |
| [Legacy Python server and TypeScript CLI](docs/legacy.md) | The original app, still in the repository |
| [API docs (rustdoc)](https://webobite.github.io/pipewright/) | Every crate's types and functions, generated from the code; live once GitHub Pages is turned on (see [Deployment](docs/deployment.md#rustdocyml)) |

## Status

All six phases of the Rust rebuild (0 to 5) are on `main`. Two things are
still to come:

- **Deployment still ships the Python server.** The `Deploy` workflow and
  `render.yaml` build `mcp-server-python`. Moving Render to the Rust image is
  a separate step. See [Deployment](docs/deployment.md).
- **The query service still serves one CSV file** (`DATA_FILE_PATH`).
  Pipelines write to DuckLake tables, but `/v1/query` and `/v1/ask` don't read
  those tables yet. Use `cdq-lakewriter inspect` to look at a lake table.

## Repository layout

| Path | What it holds |
| --- | --- |
| `proto/cdq/` | gRPC and event contracts (checked by buf in CI) |
| `crates/` | Shared libraries: contracts, common, outbox, storage, connectors, sqlguard, the `cdq` CLI, the load tester |
| `services/` | gateway, query, ask, catalog, ingest, quality, lakewriter, agents, allinone |
| `docker/`, `docker-compose.yml` | One image recipe for every service, and the local stack |
| `deploy/` | Kubernetes stage 1 overlay with KEDA, Render Blueprint, Keycloak realm |
| `pipelines/sample/` | The sample CSV as a first pipeline |
| `e2e/`, `parity/`, `loadtest/` | End-to-end check, Python suite against Rust, stage 1 load test |
| `security/` | Attack questions and seeded failures checked in CI |
| `mcp-server-python/` | The original FastAPI server (still the deployed one) |
| `mcp-agent-typescript/` | The original TypeScript CLI (deprecated) |

## Contributing

See [CONTRIBUTING.md](CONTRIBUTING.md) for how to build, test and open a pull
request.

## License

MIT. See [LICENSE](LICENSE).

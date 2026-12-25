# Getting started

This page shows the ways to run the services on your own machine, how to load
the sample pipeline, and how to run the tests.

## What you need

- Rust 1.95 or newer (`rustup toolchain install stable`)
- Docker with Compose, for Postgres, NATS and the full stack
- Optional: [Ollama](https://ollama.com/) with `ollama pull llama3`, so
  `POST /v1/ask` can answer questions in plain language
- Optional: Python 3.12 and `jq`, for the parity check and the sample script

## Three ways to run it

```mermaid
flowchart TD
    start{"What do you want to try?"}
    start -->|"Query the sample data"| one["1. cargo run --bin cdq-allinone"]
    start -->|"The whole pipeline"| two["2. docker compose up --build"]
    start -->|"Work on one service"| three["3. Each binary with cargo,<br/>Postgres and NATS from compose"]
    one -->|"add DATABASE_URL"| db["+ API keys, audit log,<br/>catalog, quality"]
    db -->|"add NATS_URL"| nats["+ ingest and lakewriter:<br/>the whole pipeline"]
    nats -->|"add AGENTS_API_KEY"| agents["+ repair agents"]
```

### 1. One process, no database

```bash
cargo run --bin cdq-allinone          # http://localhost:8000
curl localhost:8000/health
curl -X POST localhost:8000/v1/query -H 'Content-Type: application/json' \
  -d '{"filters": {"department": "Engineering"}}'
```

The all-in-one binary starts the gateway, query and ask services in one
process with a random internal signing key. It serves the sample CSV
(`mcp-server-python/data/sample_data.csv`) read-only, like the original Python
server. Without `API_KEY` or `DATABASE_URL` it is open for reading only.
For what each command should print, with screenshots, see the
[Local setup walkthrough](local-setup.md).

Add settings to turn on more of the system in the same process:

| Add | And you get |
| --- | --- |
| `DATABASE_URL` | Per-user API keys, the audit log, the catalog and the quality service |
| `NATS_URL` too | The whole pipeline: ingest and the lake writer run in the process as well |
| `AGENTS_API_KEY` too | The repair agents, calling this gateway with that key |

### 2. The full stack in Docker

```bash
cp .env.example .env                  # set INTERNAL_TOKEN_SECRET (openssl rand -hex 32)
docker compose up --build             # gateway on http://localhost:8000
docker compose exec gateway /app/service keys create --user you --scopes read,run,admin
```

This starts Postgres, NATS and every service as its own container. The key is
printed once; keep it. Useful variants:

```bash
docker compose up --build --scale query=2            # two query copies; callers spread over them
docker compose --profile oidc up --build             # adds Keycloak for sign-in
docker compose --profile allinone up --build allinone   # one container on http://localhost:8001
```

The compose file is for local use only: Postgres has a fixed local password
and NATS has no authentication.

### 3. Each service with cargo

Every service is its own binary: `cdq-gateway`, `cdq-query`, `cdq-ask`,
`cdq-catalog`, `cdq-ingest`, `cdq-quality`, `cdq-lakewriter` and
`cdq-agents`. Start Postgres and NATS with `docker compose up -d postgres nats`,
set the same `INTERNAL_TOKEN_SECRET` on each, and point the gateway at the
others with `QUERY_GRPC_URL`, `CATALOG_GRPC_URL` and so on. See
[Configuration](configuration.md) for every setting.

## The sample pipeline

`pipelines/sample/` turns the sample CSV into an `employees` table: typed
columns, merged on `id`, with checks that `id` and `name` are present, that
`status` is `active` or `on_leave`, and that `project_hours` is not negative.

With the compose stack running and a key that has the `admin` and `run`
scopes:

```bash
CDQ_API_KEY=your-key pipelines/sample/create.sh
curl -H "X-API-Key: your-key" localhost:8000/v1/runs/RUN_ID
docker compose exec lakewriter /app/service inspect --table employees --key id
```

If you use the shared `API_KEY` from `.env` instead of a per-user key, set
`LEGACY_KEY_SCOPES=read,run,admin` there first.

## Asking questions

Build the CLI and ask:

```bash
cargo build --release -p cdq-cli
export CDQ_API_KEY=your-key
target/release/cdq ask "How many people work in each department?"
target/release/cdq sql "SELECT department, avg(project_hours) AS hours FROM employees GROUP BY 1"
target/release/cdq                     # an interactive prompt
```

Questions need a model. In docker compose the ask service reaches an Ollama
running on your machine at `host.docker.internal:11434` by default. Without a
model, `cdq sql` and `POST /v1/query` keep working. See
[Questions and the CLI](ask.md).

## Running the tests

```bash
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

Some tests need more than cargo:

```bash
# The outbox test needs Postgres and NATS
docker compose up -d postgres nats
TEST_DATABASE_URL=postgres://cdq:cdq-local-only@localhost:5432/cdq \
TEST_NATS_URL=nats://localhost:4222 cargo test -p cdq-outbox

# The original Python test suite against the Rust services
# (needs mcp-server-python/requirements.txt and requirements-dev.txt installed)
cargo build --bins && parity/run.sh split && parity/run.sh allinone

# The lake writer test needs the DuckDB extensions
LAKE_EXTENSION_DIR=/tmp/duckext cargo run -p cdq-lakewriter -- install-extensions
CDQ_LAKE_TESTS=1 LAKE_EXTENSION_DIR=/tmp/duckext cargo test -p cdq-lakewriter

# The end-to-end check (use a fresh NATS each time; it resets the database schemas)
docker compose up -d postgres nats
DATABASE_URL=postgres://cdq:cdq-local-only@localhost:5432/cdq \
LAKE_EXTENSION_DIR=/tmp/duckext e2e/run.sh

# The attack set for /v1/ask, and the repair agents' seeded failures
cargo test -p cdq-ask --test attacks
TEST_DATABASE_URL=postgres://cdq:cdq-local-only@localhost:5432/cdq \
  cargo test -p cdq-agents --test gate

# The stage 1 load test
DATABASE_URL=postgres://cdq:cdq-local-only@localhost:5432/cdq loadtest/run-stage1.sh
```

CI runs all of these on every push. See [Deployment and CI/CD](deployment.md).

## Building the API docs

Every crate documents its public types and functions with rustdoc. Build and
open them with:

```bash
cargo doc --workspace --no-deps --open
.github/scripts/rustdoc-index.sh target/doc   # optional: a landing page listing every crate
```

The `Rustdoc` workflow builds the same docs on every push and pull request,
and can publish them to GitHub Pages (see [Deployment](deployment.md#rustdocyml)).

## Common problems

- **`set INTERNAL_TOKEN_SECRET in .env`** when starting compose: copy
  `.env.example` to `.env` and set it to `openssl rand -hex 32`.
- **`/v1/ask` answers 503:** no model is reachable. Start Ollama, or set
  `ASK_MODEL_PROVIDER=openai` with a hosted model, or use `{"sql": ...}`.
- **Pipeline routes answer 503:** the gateway has no `CATALOG_GRPC_URL`, or the
  catalog has no `DATABASE_URL`.
- **A run stays at `requested`:** the catalog has no `NATS_URL`, so its events
  wait in the outbox.
- **`file` sources are refused:** set `FILE_SOURCE_ROOT` on the ingest service
  to the folder they may read.

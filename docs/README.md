# Documentation

Start with [Getting started](getting-started.md) to run the services, then
read [Architecture](architecture.md) for how they fit together.

| Page | What it covers |
| --- | --- |
| [Getting started](getting-started.md) | Running locally, the sample pipeline, running the tests |
| [Architecture](architecture.md) | Services, contracts, events, exactly-once runs, tenancy and scaling |
| [API reference](api.md) | Authentication, scopes, API keys and every route |
| [Pipelines and operations](pipelines.md) | Sources, columns, checks, schedules, retries, alerts, rollbacks, metrics |
| [Questions and the CLI](ask.md) | `POST /v1/ask`, the SQL guard, masking, models, the `cdq` CLI |
| [Repair agents](repair-agents.md) | How failed runs are diagnosed and fixed, and the safety rules |
| [Sign-in and the web UI](sign-in-and-ui.md) | OpenID Connect, Keycloak locally, the `/ui/` page |
| [Configuration](configuration.md) | Every environment variable, with defaults |
| [Deployment and CI/CD](deployment.md) | Workflows, hosting options, the load test, setup that is yours to do |
| [Security](security.md) | Trust boundaries, secrets, attack sets and dependency checks |
| [Legacy Python server and TypeScript CLI](legacy.md) | The original app, still in the repository |

## How the rebuild was done

The Rust services were built in six phases, each in its own pull request:

| Phase | What it added |
| --- | --- |
| 0 | Gateway, query service, catalog, NATS events through an outbox, per-user API keys, the all-in-one binary, the parity check |
| 1 | The file pipeline: ingest, quality and the lake writer, with exactly-once runs |
| 2 | Postgres and REST sources, incremental loads, backfills, schedules, retries, dead letters, alerts, rollbacks, metrics and tracing |
| 3 | `POST /v1/ask` with the SQL guard, masking and the audit log; the `cdq` CLI; the attack set |
| 4 | Repair agents with the evidence ledger and the seeded-failure gate |
| 5 | Each service on its own with scaling rules, per-tenant limits, the result cache, sign-in, the web UI and the load test |

# Documentation

New here? The [Local setup walkthrough](local-setup.md) gets the sample data
answering queries in three commands, with screenshots of each step. Then see
[Getting started](getting-started.md) for every way to run the services, and
read [Architecture](architecture.md) for how they fit together.

A suggested reading order:

```mermaid
flowchart LR
    start["Getting started"] --> arch["Architecture"]
    arch --> api["API reference"]
    arch --> pipes["Pipelines"]
    arch --> ask["Questions and the CLI"]
    arch --> agents["Repair agents"]
    arch --> signin["Sign-in and the web UI"]
    api & pipes & ask & agents & signin --> config["Configuration"]
    config --> deploy["Deployment"]
    arch --> sec["Security"]
```

| Page | What it covers |
| --- | --- |
| [Local setup walkthrough](local-setup.md) | The quickest first run, step by step with screenshots: build, health check, first query |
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
| [API docs (rustdoc)](https://webobite.github.io/pipewright/) | Every crate's types and functions, generated from the code; live once GitHub Pages is turned on (see [Deployment](deployment.md#rustdocyml)) |

## How the rebuild was done

The Rust services were built in six phases, each in its own pull request:

```mermaid
flowchart LR
    p0["Phase 0<br/>gateway, query, catalog,<br/>outbox, keys"] --> p1["Phase 1<br/>file pipeline,<br/>exactly once"]
    p1 --> p2["Phase 2<br/>Postgres and REST,<br/>schedules, operations"]
    p2 --> p3["Phase 3<br/>/v1/ask, SQL guard,<br/>cdq CLI"]
    p3 --> p4["Phase 4<br/>repair agents"]
    p4 --> p5["Phase 5<br/>scaling, sign-in,<br/>web UI, load test"]
```

| Phase | What it added |
| --- | --- |
| 0 | Gateway, query service, catalog, NATS events through an outbox, per-user API keys, the all-in-one binary, the parity check |
| 1 | The file pipeline: ingest, quality and the lake writer, with exactly-once runs |
| 2 | Postgres and REST sources, incremental loads, backfills, schedules, retries, dead letters, alerts, rollbacks, metrics and tracing |
| 3 | `POST /v1/ask` with the SQL guard, masking and the audit log; the `cdq` CLI; the attack set |
| 4 | Repair agents with the evidence ledger and the seeded-failure gate |
| 5 | Each service on its own with scaling rules, per-tenant limits, the result cache, sign-in, the web UI and the load test |

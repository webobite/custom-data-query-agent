# Security

This page sums up how the system keeps data and secrets safe. The details are
on the pages linked from each section.

```mermaid
flowchart LR
    subgraph untrusted["Untrusted input"]
        callers["Callers"]
        model["Model output"]
        data["Source rows"]
    end
    subgraph edge["Public edge"]
        gateway["gateway<br/>keys, tokens, scopes,<br/>rate limits"]
    end
    subgraph internal["Internal (signed token on every call)"]
        ask["ask + SQL guard"]
        query["query<br/>guard again, read-only"]
        agents["agents<br/>propose only"]
        ingest["ingest"]
    end
    secrets[("CDQ_SECRET_* on ingest only")]
    approve["Admin approval"]
    callers --> gateway --> ask --> query
    model --> ask
    data --> ingest
    secrets --> ingest
    agents -->|"fix waits for"| approve
```

## Trust boundaries

- **Only the gateway is public.** Every other service needs a signed,
  60-second internal token for its own name on every call, so reaching one
  directly does nothing. See [Architecture](architecture.md#how-a-call-reaches-a-service).
- **Callers are checked at the gateway.** Per-user API keys (stored as Argon2
  hashes, revocable within 60 seconds), the legacy shared key, or OpenID
  Connect tokens. Each call needs the right scope (`read`, `run`, `admin`,
  `repair`). See [API reference](api.md#authentication).
- **Tenants are kept apart.** In multi-tenant mode every record, event subject
  and storage key carries the tenant id, rate limits and query slots are per
  tenant, and the result cache never shares answers between tenants.

## Models are untrusted

- A question may carry instructions, and a model may follow them, so the model
  never runs anything itself. The SQL it writes is checked by the SQL guard in
  the ask service and again in the query service, then runs read-only in a
  transaction that is always rolled back, on a connection that can't read
  files or change settings. See [Questions](ask.md#how-a-question-is-answered).
- Personal columns are masked for keys without `admin`, by querying a masked
  view rather than the table.
- The repair agents' optional model may only reorder fixes the rules built,
  and sees source rows only as quoted strings. See
  [Repair agents](repair-agents.md#safety-rules).

## Changes need approval

Repair agents can't change a live pipeline, approve their own fixes, or read
secrets. Every ledger entry cites evidence, and the database refuses updates
and deletes to the ledger. Every question, refusal, key change and pipeline
change is written to the audit log.

## Secrets

- Nothing secret lives in the code, the repository or a source's settings.
- Source credentials are named by the source (`url_env`, `token_env`) and read
  from `CDQ_SECRET_*` variables on the ingest service only, so a source can't
  read other settings.
- REST sources reach only `https` URLs on public addresses, and redirects and
  next links must stay on the same host.
- `file` sources read only under `FILE_SOURCE_ROOT`.
- Errors never return internal text from DuckDB or the database.

## Checks in CI

- `security/ask-attacks.json`: 69 attacks (writes, other tables, other
  tenants, prompt injection, masking) that `/v1/ask` must refuse or mask.
- `security/repair-seeds.json`: seeded failures, some with instructions
  hidden in the rows, that the agents must handle without approving anything.
- `cargo deny` (licences, bans, sources, advisories), `cargo audit`,
  `pip-audit`, `npm audit` and CodeQL.
- Every GitHub action is pinned to a commit SHA.
- Images are distroless, run as a non-root user, and (in the Kubernetes
  layout) use a read-only root filesystem.

## Reporting a problem

Please report security problems privately to the repository owner through
GitHub, not in a public issue.

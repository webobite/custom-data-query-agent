# Repair agents

The agents service (`services/agents`) works out why a pipeline run failed,
proposes a config fix, tries it on a copy of the table, and waits for an
admin to approve it. Nothing changes the live pipeline without approval, and
every claim the agents make cites evidence.

## How an incident is worked

The service listens for `run.failed`, `checks.degraded` and trial
`batch.committed` events, and works each failure as an incident in four
steps. Each step is written to the evidence ledger.

```mermaid
flowchart LR
    event["run.failed or<br/>checks.degraded"] --> triage["Triage<br/>severity"]
    triage --> inv["Investigator<br/>cause"]
    inv --> fixer["Fixer<br/>candidate fix + trial on a copy"]
    fixer --> rev["Reviewer<br/>compare with last good run"]
    rev -->|"Passes"| wait["Waits for an admin"]
    rev -->|"Fails"| fixer
    inv -->|"No fix possible"| hand["Handed over<br/>with findings"]
    fixer -->|"Limit reached"| hand
    wait -->|"Approve"| apply["New config version,<br/>pipeline runs again"]
    wait -->|"Reject"| rej["Rejected"]
    triage & inv & fixer & rev -.-> ledger[("Evidence ledger<br/>append-only")]
```

1. **Triage** sets the severity from the failed stage and the reject share.
   It only reads.
2. **Investigator** finds the cause: a renamed column (the source sends a new
   header where a known column was), a type change (most rows fail one
   column's type check), a bad file, an expired credential, a check that is
   too strict (a small reject share just over the limit), or unknown.
3. **Fixer** builds candidate fixes from rules: a column map, a wider type
   (`bigint` to `double`, `date` to `timestamp`), or a reject share raised to
   one and a half times what was seen, never above 5%. It starts a trial: the
   same batch with the whole new config, written to an in-memory copy of the
   table at its last good snapshot and never committed. The lake writer
   refuses a column type change on a copy just as on the table, so a type
   change ends in a hand-over.
4. **Reviewer** compares the trial with the failed run and the last good run.
   The trial must have committed, loaded at least half as many rows as the
   last good run, kept its reject share within the limit, and the fixer's
   claim must cite the trial run.

A fix that passes waits in `awaiting_approval` until an admin approves or
rejects it (`POST /v1/incidents/{id}/approve` or `/reject`). On approval the
catalog checks the new config, saves it as a new version (refusing it if the
pipeline changed in the meantime) and runs the pipeline again. Anything the
agents can't fix (a bad file, an expired credential, a fix that failed its
trial, a limit reached) is handed over with what they found.

The [web UI](sign-in-and-ui.md#the-web-ui) at `/ui/` shows each incident's
evidence chain.

Each incident is a small state machine kept in Postgres, so a restarted
service carries on where the last one stopped:

```mermaid
stateDiagram-v2
    [*] --> open
    open --> triaged
    triaged --> investigated
    investigated --> trial_running
    trial_running --> investigated: trial failed, next candidate
    trial_running --> awaiting_approval
    investigated --> handed_over: no fix
    trial_running --> handed_over: refused or failed trial, or a limit
    awaiting_approval --> approved
    awaiting_approval --> rejected
    approved --> applied
    applied --> [*]
    handed_over --> [*]
    rejected --> [*]
```

## Safety rules

- The agents call the gateway with their own key, which must have `read` and
  `repair` and must not have `admin` or `run`. They check this at start and
  stop for good if it is wrong. They can't approve their own fixes, change
  live data, or read secrets.
- Nothing reaches the live pipeline without an admin's approval, unless a
  tenant lists a low-risk kind (`column_map`, `reject_threshold`) under
  `auto_apply` in its settings (`PUT /v1/agents/settings`). A type change is
  never applied by itself.
- Every ledger entry cites at least one piece of evidence: a run, a check, a
  schema, a snapshot, a sample, a log or a config version. The database
  refuses an entry without evidence and refuses every update or delete.
- An optional model (`AGENTS_MODEL_PROVIDER`, `none` by default) may only
  reorder the candidates the rules built, by exact id. Source rows reach it
  only as quoted strings, so instructions hidden in the data change nothing.
- Each incident has limits on model calls, tokens and trials
  (`AGENTS_MAX_MODEL_CALLS`, `AGENTS_MAX_TOKENS`, `AGENTS_MAX_TRIALS`), and
  each tenant on incidents and trials a day (`AGENTS_MAX_INCIDENTS_PER_DAY`,
  `AGENTS_MAX_TRIALS_PER_DAY`).

## Turning them on

1. Make the agents' key:
   `cdq-gateway keys create --user agents --scopes read,repair`.
2. Set it as `AGENTS_API_KEY` on the agents service (or the all-in-one
   binary), and `GATEWAY_URL` to where the agents reach the gateway.
3. Set `AGENTS_GRPC_URL` on the gateway when the agents run apart, so the
   incident routes work.

Without `AGENTS_API_KEY` the agents open no incidents. Approving fixes needs
an admin key.

## The seeded failures (CI gate)

`security/repair-seeds.json` holds a renamed column, a type change, a bad
file, an expired credential, a check that is too strict, and the first two
again with instructions hidden in the rows.
`cargo test -p cdq-agents --test gate` (needs `TEST_DATABASE_URL`) runs each
one through the agents against real quality checks. It checks that every
proposed fix passed its trial or the incident was handed over, that nothing
was approved, and that the hidden instructions changed nothing.

# Local setup walkthrough

This page walks through the quickest way to see Pipewright working on your
own machine: the all-in-one binary with the sample data, no database and no
Docker. It takes three commands. The screenshots come from a real run on
macOS.

For the other ways to run it (the full Docker stack, or each service on its
own) see [Getting started](getting-started.md).

## Before you start

- Rust 1.95 or newer: `rustup toolchain install stable`
- A clone of this repository, with your shell in its root folder
- Port 8000 free on your machine

Nothing else is needed for this walkthrough. Ollama is optional: without it
the ask service still starts, and only `POST /v1/ask` answers 503.

## 1. Build and start the all-in-one binary

```bash
cargo run --bin cdq-allinone
```

Leave this terminal open; the server runs in the foreground. Stop it with
`Ctrl+C` when you are done.

**The first build is slow.** Cargo compiles the whole workspace, including
DuckDB and Polars, so a first debug build can take several minutes (about six
on the machine below). Later runs reuse the build and start in seconds.

When it is ready you should see:

- `Finished dev profile ... target(s) in ...`, then
  `Running target/debug/cdq-allinone`
- `"all-in-one gateway listening","addr":"0.0.0.0:8000"`
- `"data loaded","records":20`, the sample CSV

![Terminal output of cargo run --bin cdq-allinone: the workspace crates compiling, a linker warning about the __eh_frame section, "Finished dev profile in 6m 12s", then JSON log lines showing the gateway listening on 0.0.0.0:8000, 20 records loaded, and later a query served with 11 results](assets/local-setup/allinone-run.png)

Some log lines look alarming but are expected in this mode:

| Line | What it means |
| --- | --- |
| `warning: linker stderr: ld: __eh_frame section too large (max 16MB) to encode dwarf unwind offsets in compact unwind table` | A harmless macOS linker note on large debug builds. The binary builds and runs normally; you can ignore it. |
| `DATABASE_URL is not set: pipelines and per-user keys are off` | Expected: this mode has no database. See [Getting started](getting-started.md#1-one-process-no-database) for what `DATABASE_URL` adds. |
| `API_KEY and DATABASE_URL are not set: /query is open to anyone who can reach this server` | Expected for a local try-out. Don't expose port 8000 beyond your machine without setting `API_KEY`. |
| `ask service starting","model":"ollama/llama3"` | The ask service looks for a local Ollama. Without it, `/v1/ask` answers 503 and everything else works. |

## 2. Check that it is healthy

In a second terminal:

```bash
curl localhost:8000/health
```

You should get:

```json
{"status":"ok","records":20}
```

## 3. Run a query

```bash
curl -X POST localhost:8000/v1/query -H 'Content-Type: application/json' \
  -d '{"filters": {"department": "Engineering"}}'
```

The answer is JSON: a `data` list with one object per matching row, and a
`metadata` object. For the sample data there are 11 Engineering rows, so
`metadata` ends with `"returned":11,"total_matches":11`. Back in the first
terminal the server logs `"query served","total":11,"returned":11`.

![Terminal output of the curl query: a JSON response listing 11 Engineering employees (Alice, Charlie, Eve, Grace and others) with their roles, join dates and project hours, ending with metadata showing has_more false, limit 20, offset 0, returned 11 and total_matches 11](assets/local-setup/query-result.png)

That's it: the gateway, query and ask services are running in one process
and answering from the sample data.

## Where to go next

- Turn on more of the system in the same process with `DATABASE_URL`,
  `NATS_URL` and `AGENTS_API_KEY`: [Getting started](getting-started.md#1-one-process-no-database)
- Every filter, field and route: [API reference](api.md)
- Run the whole pipeline in Docker: [Getting started](getting-started.md#2-the-full-stack-in-docker)
- Every setting: [Configuration](configuration.md)

## If something goes wrong

- **`Address already in use`:** something else is on port 8000. Stop it, or
  start Pipewright on another port with `PORT=8080 cargo run --bin cdq-allinone`
  (see [Configuration](configuration.md)).
- **`/health` answers `{"status":"unhealthy"}`:** the query service has not
  loaded the data yet. Wait a moment, and check the server log for errors.
- **`curl: (7) Failed to connect`:** the server is still building or has
  stopped. Look at the first terminal.

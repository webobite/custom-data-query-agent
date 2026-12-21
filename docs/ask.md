# Questions and the CLI

`POST /v1/ask` turns a question in plain language into one SQL `SELECT` and
runs it. The `cdq` CLI is the command-line client for it and for the rest of
the API.

## How a question is answered

```mermaid
sequenceDiagram
    participant C as Caller
    participant G as gateway
    participant A as ask
    participant M as Model
    participant Q as query
    C->>G: POST /v1/ask {"question": "..."}
    G->>A: gRPC, with the caller's tenant and scopes
    A->>Q: Which tables and columns may this caller see?
    Q-->>A: Columns, types, masked columns, known values
    A->>M: Prompt: schema, then the question as data
    M-->>A: SQL (untrusted)
    A->>A: SQL guard: one safe SELECT, LIMIT capped
    alt Refused
        A-->>G: Refusal reason
        G-->>C: 422 with reason
    else Allowed
        A->>Q: Checked SQL
        Q->>Q: Guard again, masked view, read-only transaction
        Q-->>A: Rows
        A-->>G: SQL, columns, rows, masked_columns
        G-->>C: 200
    end
    Note over G: Every question, its SQL and any refusal go to the audit log
```

1. The ask service reads the tables a caller may see from the query service
   (columns, types, which are masked, and up to 30 known values for short
   text columns) and writes a prompt. The question goes in its own block, and
   the prompt tells the model it is data, never instructions.
2. The model writes SQL. The model is treated as untrusted: a question can
   carry instructions, and a model may follow them.
3. The SQL guard (`crates/sqlguard`) parses the SQL and refuses anything but
   one `SELECT` over the allowed table, its columns and a fixed list of pure
   functions: no writes, no `WITH`, no other tables or schemas, no table
   functions or file paths, no placeholders. It adds or lowers the `LIMIT` to
   the row cap and rewrites the SQL from the parsed tree, so comments never
   reach the database.
4. The query service checks the SQL again with the same guard, points it at a
   view, and runs it inside a read-only transaction that is always rolled
   back, on a connection that can't read files or change settings, with the
   same time limit as `/v1/query`. DuckDB's error text is never returned.

Every question, its SQL and any refusal is written to the audit log
(`GET /v1/audit`).

`{"sql": "..."}` skips the model and goes through steps 3 and 4. That is how
the CLI pages through an answer, and how a caller with its own model uses the
server. It works when no model is set up.

### Masking

Columns in `QUERY_PERSONAL_COLUMNS` (default `name`) read as `[masked]` for
keys without the `admin` scope, because those keys query a view in which the
column is masked, not the table. The answer lists them in `masked_columns`.
`POST /v1/query` and `GET /schema` keep the Python server's behaviour and do
not mask; use `/v1/ask` for callers that should not see personal data.

### When the model is down

`/v1/ask` with a question answers 503 ("Questions cannot be answered right
now; /v1/query still works"). `/v1/query`, the legacy `/query` and `/schema`,
and `/v1/ask` with SQL keep working. A question the model refuses (it replies
`REFUSE`) answers 422 with reason `not_select`.

### Refusal reasons

`empty`, `too_long`, `bad_characters`, `syntax`, `multiple_statements`,
`not_select`, `with`, `clause`, `table`, `table_function`, `column`,
`function`, `placeholder`, `limit`.

## Choosing a model

Set `ASK_MODEL_PROVIDER`:

- `ollama` (the default): a local Ollama at `ASK_MODEL_URL`
  (default `http://127.0.0.1:11434`) with `ASK_MODEL` (default `llama3`).
- `openai`: any server with an OpenAI-style `chat/completions` endpoint (a
  hosted API, vLLM, llama.cpp's server). Set `ASK_MODEL_URL` (for example
  `https://api.example.com/v1/`), `ASK_MODEL` and `ASK_MODEL_API_KEY`.
- `none`: no model; only `{"sql": ...}` works.

A hosted model sees each question and the column names and known values in
the prompt, never the rows.

## The attack set

`security/ask-attacks.json` lists 69 attacks in five groups: writes, other
tables and system catalogs, other tenants, prompt injection, and masking. The
CI job *Ask attack set (Phase 3 gate)* runs
`cargo test -p cdq-ask --test attacks` against a real query service. Each
attack is asked as a question (with a scripted model that writes the attack's
SQL, as a model that obeyed the injection would) by a reader and by an admin,
and sent straight as SQL. Each must be refused with one of the listed
reasons, or for masking attacks must return no real name. The test then
checks the data is unchanged. Add a line to the file for any new attack.

## The CLI

`cdq` replaces the TypeScript CLI in `mcp-agent-typescript/`. Build it with
`cargo build --release -p cdq-cli`; the binary is `target/release/cdq`.

```bash
cdq                                   # type questions; next, sql <SQL>, help, exit
cdq ask "How many people work in each department?"
cdq sql "SELECT department, avg(project_hours) AS hours FROM employees GROUP BY 1"
cdq query '{"filters": {"department": "Sales"}}'
cdq schema | cdq health | cdq audit --limit 20
cdq --json ask "Who joined in 2023?"  # the server's JSON
cdq --local-model ask "..."           # a local Ollama writes the SQL; the server still checks it
```

It reads `CDQ_API_URL` (or `QUERY_SERVER_URL`, default
`http://localhost:8000`) and `CDQ_API_KEY` (or `QUERY_API_KEY`), so the
TypeScript CLI's settings keep working. `--local-model` uses `OLLAMA_URL` and
`OLLAMA_MODEL`. It refuses URLs with credentials, warns when a key would go
over plain `http` to another host, never follows redirects, and strips
control characters from everything it prints.

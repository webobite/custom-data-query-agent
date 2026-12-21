# Legacy Python server and TypeScript CLI

The project started as a TypeScript CLI that turned questions into filters
with a local Ollama model, and a Python FastAPI server that ran those filters
over a CSV file. Both are still in the repository:

- `mcp-server-python/` is still the server the `Deploy` workflow ships to
  Render, until the deployment moves to the Rust image.
- `mcp-agent-typescript/` is **deprecated**. The Rust CLI `cdq` replaces it
  (see [The CLI](ask.md#the-cli)). It gets security fixes only, and its CI
  checks still run.

The Rust gateway serves the same routes as the Python server, and the parity
check (`parity/run.sh`) runs the unchanged Python test suite against it, so
clients of either work with both.

```mermaid
flowchart LR
    ts["TypeScript CLI<br/>(deprecated)"] -->|"question"| ollama["Ollama"]
    ollama -->|"filters JSON"| ts
    ts -->|"POST /query"| py["Python server<br/>(deployed today)"]
    ts -->|"POST /query"| rust["Rust gateway"]
    cdq["cdq CLI"] -->|"POST /v1/ask"| rust
    tests["Python test suite"] -->|"parity/run.sh"| rust
    tests --> py
```

## Python server

```bash
cd mcp-server-python
pip install -r requirements.txt
uvicorn main:app --reload           # http://localhost:8000
```

Or in Docker:

```bash
docker build -t query-server mcp-server-python
docker run -p 8000:8000 -e API_KEY=change-me query-server
```

| Variable | Default | Purpose |
| --- | --- | --- |
| `API_KEY` | not set | When set, `POST /query` needs the `X-API-Key` header. Always set it when the server is reachable from the internet |
| `DATA_FILE_PATH` | `data/sample_data.csv` | CSV file to serve |
| `ALLOWED_ORIGINS` | empty | Comma-separated browser origins allowed by CORS (`*` is ignored) |
| `DOCS_ENABLED` | `true` | Serve `/docs` and `/openapi.json` |
| `LOG_LEVEL` | `INFO` | Python log level |
| `PORT` | `8000` | Port inside the container |

Routes:

- `GET /health` reports `{"status": "ok", "records": N}` (no key needed).
- `GET /schema` lists the columns, known departments, statuses and roles, and
  the date and hours ranges.
- `POST /query` takes `{filters, ranges, search, sort, limit, offset}`;
  unknown fields are rejected with 422. `search` matches text in name,
  department, role and status. The response's `metadata` has `total_matches`
  and `has_more`.

Tests: `pip install -r requirements-dev.txt`, then `ruff check .`,
`ruff format --check .` and `pytest`.

## TypeScript CLI

```bash
cd mcp-agent-typescript
npm install && npm run build
npm start                            # or npm run dev
```

| Variable | Default | Purpose |
| --- | --- | --- |
| `QUERY_SERVER_URL` | `http://localhost:8000` | Base URL of the server |
| `QUERY_API_KEY` | not set | Sent as `X-API-Key` |
| `OLLAMA_URL` | `http://localhost:11434` | Ollama server |
| `OLLAMA_MODEL` | `llama3` | Ollama model |
| `DEBUG_QUERY_AGENT` | not set | `1` prints prompts, model output and request bodies |

At the prompt, type a question, `next` for the next page, `help` or `exit`.
The model's output is never run: the CLI checks it against a whitelist and the
server checks it again. Tests: `npm run typecheck` and `npm test`.

See `mcp-agent-typescript/README.md` for more.

## Sample data

`mcp-server-python/data/sample_data.csv` holds employee records with the
columns `id`, `name`, `department`, `project_hours`, `join_date`, `status`
and `role`. The Rust query service and the sample pipeline use the same file.

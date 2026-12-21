# Natural Language Query Agent

A powerful TypeScript-based CLI application that allows querying data using natural language, powered by Ollama's local LLM. This application provides an intuitive interface for interacting with CSV data through natural language queries, with a Python FastAPI backend for data processing.

> **The TypeScript CLI is deprecated.** The Rust CLI `cdq` (in `crates/cli`)
> replaces it and reads the same `QUERY_SERVER_URL` and `QUERY_API_KEY`
> settings. Build it with `cargo build --release -p cdq-cli`. The TypeScript
> CLI stays in `mcp-agent-typescript/` for now and still works against both
> servers. See [The CLI](docs/rust-services.md#the-cli).

## ✨ Features

- **Natural Language Processing**: Convert plain English queries into structured database filters using Ollama's LLM
- **Advanced Querying**: Supports complex queries with multiple conditions, ranges, and sorting
- **RESTful API**: FastAPI backend with proper error handling and response formatting
- **Type Safety**: Full TypeScript support with proper type definitions
- **Rich Output**: Beautifully formatted tables with syntax highlighting
- **Robust Error Handling**: Comprehensive error handling and user feedback
- **Case-Insensitive Matching**: Smart filtering that handles case variations in text fields
- **Extensible Architecture**: Modular design for easy extension

## 🚀 Prerequisites

1. **Node.js 18 or higher**
2. **Ollama** installed and running locally
3. **Python 3.12+** with pip (the server's dependencies are pinned in `mcp-server-python/requirements.txt`)
4. **Docker** (optional) to run the server as a container

## 🛠️ Setup

1. **Clone the repository** (if you haven't already):
   ```bash
   git clone <repository-url>
   cd custom-data-query-agent
   ```

2. **Set up the Python backend**:
   ```bash
   cd mcp-server-python
   pip install -r requirements.txt
   ```

3. **Set up the TypeScript frontend**:
   ```bash
   cd ../mcp-agent-typescript
   npm install
   npm run build
   ```

4. **Set up Ollama**:
   - Install Ollama by following the instructions at: [https://ollama.ai/](https://ollama.ai/)
   - Start the Ollama server in a separate terminal:
     ```bash
     ollama serve
     ```
   - Pull the required model (llama3 is recommended):
     ```bash
     ollama pull llama3
     ```

## 🏃‍♂️ Running the Application

1. **Start the Python backend server**:
   ```bash
   cd mcp-server-python
   uvicorn main:app --reload
   ```
   The server will start on `http://localhost:8000`

2. **Start the TypeScript application** in a new terminal:
   ```bash
   cd mcp-agent-typescript
   npm run dev
   ```
   Or for production:
   ```bash
   npm start
   ```

3. **Enter your natural language queries** at the prompt. For example:
   ```
   > Show me all employees in Engineering
   > Find people with more than 100 project hours
   > List all employees in Marketing
   > Show employees with project hours between 50 and 150
   ```

4. **Useful commands**:
   - `help` - Show help information
   - `next` (or `more`) - Show the next page of the last results
   - `exit` - Quit the application

## 📚 Query Examples

Here are some example queries you can try:

- Basic filtering:
  ```
  > Show me all employees in the Engineering department
  > Find people with the role "Senior Developer"
  > List all active employees
  ```

- Numeric ranges:
  ```
  > Show employees with 20-40 project hours
  > Find people with more than 30 project hours
  > List employees with less than 10 project hours
  ```

- Date ranges:
  ```
  > Show employees who joined after January 2023
  > Find people who joined between 2022 and 2023
  ```

- Sorting and limiting:
  ```
  > Show the top 5 employees by project hours
  > List employees sorted by name in descending order
  > Show the 10 most recent hires
  ```

- Combined queries:
  ```
  > Find active employees in Engineering with more than 20 project hours
  > Show me managers in the Sales department who joined in the last year
  ```

- Text search:
  ```
  > Anyone mentioning analytics
  ```

## 🧩 Project Structure

```
custom-data-query-agent/
├── mcp-agent-typescript/    # TypeScript CLI (deprecated; replaced by crates/cli)
│   ├── src/
│   │   ├── config/         # Configuration files
│   │   │   └── llmConfig.ts  # LLM model configuration
│   │   ├── services/         # Service layer
│   │   │   ├── nlpService.ts        # Natural language processing
│   │   │   └── queryServiceClient.ts # API client for the backend
│   │   └── index.ts          # Main application entry point
│   └── package.json
│
├── mcp-server-python/      # Python FastAPI backend (the deployed server today)
│   ├── data/               # Sample data files
│   ├── main.py             # FastAPI application
│   └── requirements.txt    # Python dependencies
│
├── proto/, crates/, services/  # Rust rebuild: gateway, query, ask, catalog and pipeline services, the cdq CLI
├── security/ask-attacks.json   # Attack questions /v1/ask must refuse (checked in CI)
├── security/repair-seeds.json  # Seeded failures the repair agents must handle (checked in CI)
├── parity/                 # Runs the Python tests against the Rust services
└── docker/, docker-compose.yml # Rust images and the local stack
```

### Rust rebuild (in progress)

The Rust services are being built beside the Python server, phase by phase.
Phase 0 adds a gateway that serves the same API, a DuckDB query service, a
Postgres catalog, NATS events through an outbox, per-user API keys and an
all-in-one binary. Phases 1 and 2 add the data pipeline. Phase 3 adds
`POST /v1/ask` (questions in plain language, checked by a SQL guard, with
personal columns masked and every question audited) and the Rust CLI. Phase 4
adds repair agents that find why a run failed, try a config fix on a copy of
the table and wait for an admin to approve it. Phase 5 runs each service on
its own with autoscaling rules (Kubernetes and Render files), per-tenant
limits, a result cache, sign-in through an OpenID Connect provider, a web
page at `/ui/` that shows each fix's evidence chain, and a stage 1 load test
in CI. See [docs/rust-services.md](docs/rust-services.md) for how
to run them, every setting, and the setup that is yours to do.

## 🔧 Configuration

Everything is set with environment variables. Nothing secret lives in the code.

### CLI agent (`mcp-agent-typescript`)
| Variable | Default | Purpose |
| --- | --- | --- |
| `QUERY_SERVER_URL` | `http://localhost:8000` | Base URL of the query server (use `https://` for a deployed server) |
| `QUERY_API_KEY` | not set | Sent as `X-API-Key`; must match the server's `API_KEY` |
| `OLLAMA_URL` | `http://localhost:11434` | Ollama server |
| `OLLAMA_MODEL` | `llama3` | Ollama model |
| `DEBUG_QUERY_AGENT` | not set | Set to `1` to print prompts, model output and request bodies |

### Query server (`mcp-server-python`)
| Variable | Default | Purpose |
| --- | --- | --- |
| `API_KEY` | not set | When set, `POST /query` requires the `X-API-Key` header. Always set it when the server is reachable from the internet |
| `DATA_FILE_PATH` | `data/sample_data.csv` | CSV file to serve |
| `ALLOWED_ORIGINS` | empty | Comma-separated browser origins allowed by CORS (`*` is ignored) |
| `DOCS_ENABLED` | `true` | Serve `/docs` and `/openapi.json` |
| `LOG_LEVEL` | `INFO` | Python log level |
| `PORT` | `8000` | Port inside the container |

### Endpoints
- `GET /health` reports `{"status":"ok","records":N}` (no key needed)
- `GET /schema` lists columns, known departments, statuses and roles, and the date and hours ranges. The CLI loads it at start-up and gives these values and today's date to the model, so "eng" maps to "Engineering" and "last year" resolves to a real date
- `POST /query` takes `{filters, ranges, search, sort, limit, offset}`; unknown fields are rejected with 422. `search` matches text in name, department, role and status. The response's `metadata` has `total_matches` and `has_more`

## 🚢 CI/CD and deployment

GitHub Actions in `.github/workflows`:
- **CI** (every push and pull request): ruff lint and format check, pytest, `pip-audit`, TypeScript type-check, build and tests, `npm audit`, and a Docker build with a smoke test.
- **Rust** (every push and pull request): rustfmt, clippy, tests per crate with Postgres and NATS, the Python suite run against the Rust gateway (separate services and all-in-one), `cargo deny`, `cargo audit`, protobuf lint and breaking-change check, the `/v1/ask` attack set, and an image build with a smoke test.
- **CodeQL**: static security analysis for Python, TypeScript and Rust.

Every action is pinned to a full commit SHA; Dependabot keeps the pins, Cargo, pip, npm and Docker dependencies current.
- **Deploy** (after CI passes on `main`, or by hand): publishes the server image to `ghcr.io/<owner>/custom-data-query-agent/query-server` and triggers a Render deploy through the `RENDER_DEPLOY_HOOK_URL` secret, then waits for `/health` at the `RENDER_SERVICE_URL` variable.

`render.yaml` describes a free Render web service built from `mcp-server-python/Dockerfile`, with a generated `API_KEY`.

Run the server in Docker locally:
```bash
docker build -t query-server mcp-server-python
docker run -p 8000:8000 -e API_KEY=change-me query-server
```

## 🔒 Security

- The model's output is never executed. The CLI validates it against a whitelist (`queryValidator.ts`) and the server validates it again with strict Pydantic models.
- Text filters are compared as plain text (no regular expressions, no SQL, no eval).
- Optional API-key auth, request size limits, bounded `limit`/`offset`, generic error messages and security headers.
- The container runs as a non-root user.

## 🐛 Debugging

### Frontend Debugging
```bash
# Enable debug logging
DEBUG=* npm start

# Or run in development mode with auto-reload
npm run dev
```

### Backend Debugging
```bash
# Run server with debug logging
cd mcp-server-python
uvicorn main:app --reload --log-level debug

# Or run with Python directly for more control
python -m uvicorn main:app --reload --log-level debug
```

### Common Issues
1. **Ollama not running**: Ensure Ollama server is running with `ollama serve`
2. **Python dependencies**: Run `pip install -r requirements.txt` if you get import errors
3. **Port conflicts**: Check if port 8000 is available for the Python server
4. **CORS issues**: Ensure the frontend is making requests to the correct backend URL

## 🤝 Contributing

We welcome contributions! Here's how to get started:

1. Fork the repository
2. Create a feature branch (`git checkout -b feature/amazing-feature`)
3. Make your changes
4. Run tests and ensure code quality:
   ```bash
   # TypeScript (in mcp-agent-typescript)
   npm run typecheck
   npm test

   # Python (in mcp-server-python)
   pip install -r requirements-dev.txt
   ruff check . && ruff format --check .
   pytest
   ```
5. Commit your changes with a clear message (`git commit -m 'feat: add amazing feature'`)
6. Push to the branch (`git push origin feature/amazing-feature`)
7. Open a Pull Request

### Commit Message Guidelines
We follow [Conventional Commits](https://www.conventionalcommits.org/):
- `feat:` for new features
- `fix:` for bug fixes
- `docs:` for documentation changes
- `style:` for formatting changes
- `refactor:` for code changes that neither fix bugs nor add features
- `test:` for adding tests
- `chore:` for maintenance tasks

## 📄 License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

## 🙏 Acknowledgments

- [Ollama](https://ollama.ai/) for the powerful local LLM
- [Node.js](https://nodejs.org/) and [TypeScript](https://www.typescriptlang.org/) for the runtime and type safety
- [Chalk](https://github.com/chalk/chalk) for beautiful terminal output
- [Table](https://github.com/gajus/table) for formatted table output

## 🚀 Example Queries

### Basic Queries
- "Show me all employees in Engineering"
- "Find people with more than 100 project hours"
- "List all employees in Marketing"

### Advanced Queries
- "Show engineers with project hours between 50 and 150"
- "List employees sorted by project hours (highest first)"
- "Find people in Engineering with more than 100 project hours"

## 📊 Data Model

The application works with employee data containing the following fields:
- `id`: Unique identifier (number)
- `name`: Employee name (string)
- `department`: Department name (string)
- `project_hours`: Number of hours worked on projects (number)

## 📄 License

This project is licensed under the MIT License - see the [LICENSE](LICENSE) file for details.

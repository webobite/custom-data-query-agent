# Contributing

Thanks for helping. This page covers how to build, test and send a change.

```mermaid
flowchart LR
    branch["Branch from main"] --> change["Make the change"]
    change --> checks["fmt, clippy, tests<br/>+ the checks for that area"]
    checks --> docs["Update docs/<br/>if behaviour changed"]
    docs --> pr["Open a PR against main"]
    pr --> ci["CI green"]
    ci --> review["Review and merge<br/>by the owner"]
```

## Set up

- Rust 1.95 or newer (`rustup toolchain install stable`)
- Docker with Compose, for Postgres and NATS
- Optional: Python 3.12 (parity check and the legacy server), Node.js 18 (the
  legacy CLI), and [buf](https://buf.build/) for the contracts

See [Getting started](docs/getting-started.md) to run the services.

## Before you open a pull request

Run what CI runs for the parts you changed:

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
RUSTDOCFLAGS="-D warnings" cargo doc --workspace --no-deps   # API docs build without warnings
```

Document every public type and function with `///` comments, and start each
crate with a `//!` paragraph that says what it is for; the
[API docs](https://webobite.github.io/pipewright/) are generated from them.

- **Contracts** (`proto/`): run `buf lint`. Don't change a field's number or
  type, or remove a field; add a new one instead. CI checks for breaking
  changes against the base branch.
- **The SQL guard or the ask path:** run `cargo test -p cdq-ask --test attacks`,
  and add a line to `security/ask-attacks.json` for any new kind of attack.
- **The repair agents:** run `cargo test -p cdq-agents --test gate` with
  `TEST_DATABASE_URL` set, and add a seed to `security/repair-seeds.json` for
  any new kind of failure.
- **Pipeline services:** run `e2e/run.sh` (see
  [Getting started](docs/getting-started.md#running-the-tests)).
- **Gateway routes:** keep the legacy `/query` and `/schema` routes working;
  `parity/run.sh split` and `parity/run.sh allinone` run the Python tests
  against them.
- **New dependencies:** `cargo deny check` and `cargo audit` must pass. Prefer
  crates with permissive licences and few dependencies.
- **New settings:** read them with the helpers in `crates/common/src/config.rs`,
  give them a safe default, and add them to [Configuration](docs/configuration.md)
  and, where docker compose needs them, to `.env.example`.
- **Legacy apps:** for `mcp-server-python`, run `ruff check .`,
  `ruff format --check .` and `pytest`; for `mcp-agent-typescript`,
  `npm run typecheck` and `npm test`.

Keep docs in step with the code: if a change alters a route, a setting, a
default or how to run something, update the page in `docs/` in the same pull
request.

## Rules that keep it safe

- Never put a secret in the code, a test fixture, a source's settings or a log
  line.
- Treat model output and source data as untrusted input.
- Only the gateway is public; a new service takes calls only with an internal
  token.
- Errors returned to callers must not include internal error text.

## Branches, commits and pull requests

1. Branch from `main` (`feature/...`, `fix/...`, `docs/...`).
2. Write commit messages in the [Conventional Commits](https://www.conventionalcommits.org/)
   style: `feat:`, `fix:`, `docs:`, `refactor:`, `test:`, `chore:`.
3. Open a pull request against `main` that explains what changed and why,
   and how you tested it. All checks must pass before it is merged.

## Licence

By contributing, you agree that your work is licensed under the MIT licence in
[LICENSE](LICENSE).

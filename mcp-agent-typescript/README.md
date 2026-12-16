# TypeScript CLI (deprecated)

This CLI is replaced by the Rust CLI `cdq` in [`crates/cli`](../crates/cli).
`cdq` reads the same `QUERY_SERVER_URL` and `QUERY_API_KEY` settings, sends
questions to the server's `POST /v1/ask` (where a SQL guard checks every
query), and can still use a local Ollama with `--local-model`.

```
cargo build --release -p cdq-cli
target/release/cdq
```

This folder stays for now so existing setups keep working, and its CI checks
still run. It gets security fixes only. See
[The CLI](../docs/rust-services.md#the-cli) for the new one.

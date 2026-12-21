#!/usr/bin/env bash
# Phase 5 gate: the stage 1 load test on one machine.
#
# Starts the request path in the stage 1 layout, each service as its own
# process with its own copy count: gateway x2, query x2, ask x1, plus a
# stand-in model. Then sends the stage 1 load and checks the goals:
#   p95 /v1/query under 300 ms, p95 /v1/ask under 3 s, errors at most 1%.
#
# Stage 1 is "up to about 1,000 users". The default rate, 50 requests a
# second, assumes each of 1,000 people sends about 3 requests a minute at a
# busy moment; set RATE to try another figure.
#
# Needs: Postgres (DATABASE_URL, for per-user keys) and a release build.
#   DATABASE_URL=postgres://cdq:ci@127.0.0.1:5432/cdq loadtest/run-stage1.sh
#
# Settings: RATE (50), DURATION (120 s), KEYS (50), MODEL_DELAY_MS (1500),
# REPORT (loadtest/report.json), SKIP_BUILD=1 to use existing binaries.
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
cd "$repo"
: "${DATABASE_URL:?set DATABASE_URL to a Postgres the gateway may use}"
RATE="${RATE:-50}"
DURATION="${DURATION:-120}"
KEYS="${KEYS:-50}"
MODEL_DELAY_MS="${MODEL_DELAY_MS:-1500}"
REPORT="${REPORT:-$repo/loadtest/report.json}"
bin="$repo/target/release"

if [[ "${SKIP_BUILD:-}" != 1 ]]; then
  cargo build --release --locked -p cdq-gateway -p cdq-query -p cdq-ask -p cdq-loadtest
fi

work="$(mktemp -d)"
logs="$work/logs"
mkdir -p "$logs"
pids=()
cleanup() {
  for p in "${pids[@]}"; do kill "$p" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [[ "${failed:-0}" == 1 ]]; then echo "logs kept in $logs"; else rm -rf "$work"; fi
}
trap cleanup EXIT

export NO_PROXY="127.0.0.1,localhost${NO_PROXY:+,$NO_PROXY}" no_proxy="127.0.0.1,localhost${no_proxy:+,$no_proxy}"
export INTERNAL_TOKEN_SECRET="load-$(head -c 16 /dev/urandom | od -An -tx1 | tr -d ' \n')"
export LOG_LEVEL=warn LOG_FORMAT=json DEFAULT_TENANT=default TENANCY_MODE=single
export DATA_FILE_PATH="$repo/mcp-server-python/data/sample_data.csv"
query_urls="http://127.0.0.1:50251,http://127.0.0.1:50252"

start() {
  local name="$1"; shift
  env "$@" >>"$logs/$name.log" 2>&1 &
  pids+=($!)
}

wait_port() {
  for _ in $(seq 1 100); do
    if (exec 3<>"/dev/tcp/127.0.0.1/$1") 2>/dev/null; then return 0; fi
    sleep 0.1
  done
  failed=1; echo "nothing listening on port $1" >&2; exit 1
}

echo "starting the stage 1 layout: query x2, ask x1, gateway x2, stand-in model"
start model "$bin/cdq-load" stub-model --addr 127.0.0.1:11500 --delay-ms "$MODEL_DELAY_MS" --jitter-ms 500
start query-1 QUERY_GRPC_ADDR=127.0.0.1:50251 QUERY_THREADS=2 "$bin/cdq-query"
start query-2 QUERY_GRPC_ADDR=127.0.0.1:50252 QUERY_THREADS=2 "$bin/cdq-query"
start ask ASK_GRPC_ADDR=127.0.0.1:50254 QUERY_GRPC_URL="$query_urls" \
  ASK_MODEL_PROVIDER=openai ASK_MODEL_URL=http://127.0.0.1:11500/v1 ASK_MODEL=stand-in \
  "$bin/cdq-ask"
for p in 11500 50251 50252 50254; do wait_port "$p"; done

"$bin/cdq-gateway" migrate >/dev/null
keys_file="$work/keys.txt"
echo "making $KEYS per-user read keys"
for i in $(seq 1 "$KEYS"); do
  "$bin/cdq-gateway" keys create --user "load-$i" --scopes read --label loadtest 2>/dev/null >>"$keys_file"
done

for n in 1 2; do
  start "gateway-$n" BIND_ADDR=127.0.0.1 PORT="1810$n" QUERY_GRPC_URL="$query_urls" \
    ASK_GRPC_URL=http://127.0.0.1:50254 "$bin/cdq-gateway"
done
wait_port 18101; wait_port 18102

status=0
"$bin/cdq-load" run --target http://127.0.0.1:18101,http://127.0.0.1:18102 \
  --keys-file "$keys_file" --rate "$RATE" --duration-secs "$DURATION" \
  --report "$REPORT" || status=$?

echo
echo "machine: $(nproc) cores, $(awk '/MemTotal/ {printf "%.1f GB", $2/1048576}' /proc/meminfo)"
echo "copies: gateway 2, query 2, ask 1 (each its own process)"

# The keys made here are for this test only; revoke them.
for id in $("$bin/cdq-gateway" keys list 2>/dev/null | awk '/loadtest$/ && / active / {print $1}'); do
  "$bin/cdq-gateway" keys revoke "$id" >/dev/null 2>&1 || true
done
[[ "$status" == 0 ]] || failed=1
exit "$status"

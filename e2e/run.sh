#!/usr/bin/env bash
# End-to-end check for the Phase 1 pipeline. It starts every service as its
# own process against a real Postgres and NATS, then proves the three rules
# Phase 1 has to meet:
#
#   1. Loading the same file twice leaves no duplicate rows.
#   2. A broken file is rejected and the lake table is left as it was.
#   3. Killing any service mid-run and starting it again finishes the run
#      exactly once.
#
# Needs: built binaries (cargo build --bins), curl, jq, psql, a Postgres at
# DATABASE_URL and a NATS server with JetStream at NATS_URL. Use a fresh NATS:
# messages left from an earlier run would be processed into this run's lake.
#
#   DATABASE_URL        default postgres://cdq:cdq@localhost:5432/cdq
#   NATS_URL            default nats://localhost:4222
#   CDQ_BIN_DIR         default target/debug
#   LAKE_EXTENSION_DIR  where the DuckDB extensions are, if not the default
#   E2E_KEEP=1          keep the work folder and logs afterwards
set -euo pipefail

repo="$(cd "$(dirname "$0")/.." && pwd)"
bin="${CDQ_BIN_DIR:-$repo/target/debug}"
export DATABASE_URL="${DATABASE_URL:-postgres://cdq:cdq@localhost:5432/cdq}"
export NATS_URL="${NATS_URL:-nats://localhost:4222}"

work="$(mktemp -d)"
logs="$work/logs"
mkdir -p "$logs" "$work/files" "$work/storage"

# Shared settings for every service.
export INTERNAL_TOKEN_SECRET="$(head -c 32 /dev/urandom | od -An -tx1 | tr -d ' \n')"
export LOG_LEVEL="${LOG_LEVEL:-info}"
export STORAGE_URL="$work/storage"
export FILE_SOURCE_ROOT="$work/files"
export LAKE_CATALOG=postgres
export LAKE_METADATA_SCHEMA=lake_catalog_e2e
export EVENT_ACK_WAIT_SECS=4
export EVENT_MAX_DELIVER=8
export CDQ_ENABLE_TEST_FAULTS=true
export DEFAULT_TENANT=default
export QUERY_GRPC_ADDR=127.0.0.1:50161 QUERY_GRPC_URL=http://127.0.0.1:50161
export CATALOG_GRPC_ADDR=127.0.0.1:50162 CATALOG_GRPC_URL=http://127.0.0.1:50162
export QUALITY_GRPC_ADDR=127.0.0.1:50163 QUALITY_GRPC_URL=http://127.0.0.1:50163
export DATA_FILE_PATH="$repo/mcp-server-python/data/sample_data.csv"
export PORT=18080
export API_KEY="e2e-$(head -c 8 /dev/urandom | od -An -tx1 | tr -d ' \n')"
export LEGACY_KEY_SCOPES=read,run,admin
gateway="http://127.0.0.1:$PORT"

declare -A pids=()

cleanup() {
  for name in "${!pids[@]}"; do kill "${pids[$name]}" 2>/dev/null || true; done
  wait 2>/dev/null || true
  if [[ "${E2E_KEEP:-}" == 1 || "${failed:-0}" == 1 ]]; then
    echo "work folder and logs kept in $work"
  else
    rm -rf "$work"
  fi
}
trap cleanup EXIT

fail() {
  failed=1
  echo "FAIL: $*" >&2
  for f in "$logs"/*.log; do
    echo "---- last lines of $(basename "$f")" >&2
    tail -n 25 "$f" >&2
  done
  exit 1
}

pass() { echo "PASS: $*"; }

# start NAME [ENV=VALUE ...]: starts cdq-NAME with extra settings.
start() {
  local name="$1"; shift
  env "$@" "$bin/cdq-$name" >>"$logs/$name.log" 2>&1 &
  pids[$name]=$!
}

stop() {
  local name="$1"
  if [[ -n "${pids[$name]:-}" ]]; then
    kill "${pids[$name]}" 2>/dev/null || true
    wait "${pids[$name]}" 2>/dev/null || true
    unset "pids[$name]"
  fi
}

# Waits for a service started with a crash point to stop with the crash code.
wait_for_crash() {
  local name="$1" pid="${pids[$1]}" code=0
  for _ in $(seq 1 120); do
    if ! kill -0 "$pid" 2>/dev/null; then
      wait "$pid" || code=$?
      unset "pids[$name]"
      [[ "$code" == 86 ]] || fail "$name stopped with code $code, expected the test crash code 86"
      return 0
    fi
    sleep 0.5
  done
  fail "$name did not reach its crash point"
}

api() {
  local method="$1" path="$2" body="${3:-}"
  if [[ -n "$body" ]]; then
    curl -sS -X "$method" "$gateway$path" -H "X-API-Key: $API_KEY" \
      -H 'Content-Type: application/json' --data-binary "$body"
  else
    curl -sS -X "$method" "$gateway$path" -H "X-API-Key: $API_KEY"
  fi
}

# Starts a run and waits until it is committed or failed. Prints the run.
run_pipeline() {
  local pipeline_id="$1" run_id status run
  run_id="$(api POST "/v1/pipelines/$pipeline_id/runs" | jq -r .id)"
  [[ "$run_id" != null && -n "$run_id" ]] || fail "could not start a run of $pipeline_id"
  for _ in $(seq 1 240); do
    run="$(api GET "/v1/runs/$run_id")"
    status="$(echo "$run" | jq -r .status)"
    if [[ "$status" == committed || "$status" == failed ]]; then
      echo "$run"
      return 0
    fi
    sleep 0.5
  done
  fail "run $run_id did not finish; last seen: $run"
}

make_source() { # name path
  api POST /v1/sources "{\"name\":\"$1\",\"kind\":\"file\",\"settings\":{\"path\":\"$2\",\"format\":\"csv\"}}" | jq -r .id
}

make_pipeline() { # name source_id table write_mode
  local key='[]'
  [[ "$4" == merge ]] && key='["id"]'
  api POST /v1/pipelines "$(jq -n --arg n "$1" --arg s "$2" --arg t "$3" --arg m "$4" --argjson k "$key" \
    --slurpfile p "$repo/pipelines/sample/pipeline.json" \
    '$p[0] | .name=$n | .source_id=$s | .target_table=$t | .write_mode=$m | .primary_key=$k | del(.schedule)')" \
    | jq -r .id
}

inspect() { # table [key]
  local args=(inspect --table "$1")
  [[ -n "${2:-}" ]] && args+=(--key "$2")
  "$bin/cdq-lakewriter" "${args[@]}" 2>>"$logs/inspect.log"
}

# ---------------------------------------------------------------- setup
psql "$DATABASE_URL" -q -v ON_ERROR_STOP=1 \
  -c "DROP SCHEMA IF EXISTS catalog, ingest, quality, lakewriter, $LAKE_METADATA_SCHEMA CASCADE" \
  || fail "could not reset the database schemas"

cp "$repo/mcp-server-python/data/sample_data.csv" "$work/files/sample_data.csv"
# Most rows break a check: unknown status, negative hours, an id that is not a number.
cat >"$work/files/broken_rows.csv" <<'CSV'
id,name,department,project_hours,join_date,status,role
1,Alice,Engineering,-5,2023-01-15,fired,Senior Developer
two,Bob,Marketing,80,2023-03-22,active,Marketing Manager
3,,Engineering,200,2022-11-05,unknown,Lead Developer
4,Diana,HR,60,2023-05-10,active,HR Specialist
CSV
# Columns the pipeline expects are missing altogether.
printf 'id,full_name\n1,Alice\n' >"$work/files/broken_shape.csv"

start query
start catalog
start quality
start ingest
start lakewriter
start gateway
for _ in $(seq 1 120); do
  curl -fsS "$gateway/health" >/dev/null 2>&1 && break
  sleep 0.5
done
curl -fsS "$gateway/health" >/dev/null 2>&1 || fail "gateway did not start"
sleep 2

# ---------------------------------------------------------------- rule 1
source_id="$(make_source sample sample_data.csv)"
merge_id="$(make_pipeline sample-employees "$source_id" employees merge)"
[[ "$merge_id" != null ]] || fail "could not create the sample pipeline"

first="$(run_pipeline "$merge_id")"
[[ "$(echo "$first" | jq -r .status)" == committed ]] || fail "first load did not commit: $first"
[[ "$(echo "$first" | jq -r .rows_loaded)" == 20 ]] || fail "first load wrote $(echo "$first" | jq .rows_loaded) rows, expected 20"
second="$(run_pipeline "$merge_id")"
[[ "$(echo "$second" | jq -r .status)" == committed ]] || fail "second load did not commit: $second"

report="$(inspect employees id)"
[[ "$(echo "$report" | jq -r .rows)" == 20 ]] || fail "employees has $(echo "$report" | jq .rows) rows after two loads, expected 20"
[[ "$(echo "$report" | jq -r .duplicate_keys)" == 0 ]] || fail "employees has duplicate ids: $report"
pass "the same file loaded twice gives 20 rows and no duplicate ids"

# ---------------------------------------------------------------- rule 2
before="$(inspect employees id)"
bad_rows_source="$(make_source broken-rows broken_rows.csv)"
bad_rows_pipeline="$(make_pipeline broken-rows "$bad_rows_source" employees merge)"
bad="$(run_pipeline "$bad_rows_pipeline")"
[[ "$(echo "$bad" | jq -r .status)" == failed ]] || fail "a file with mostly bad rows was not rejected: $bad"
bad_run="$(echo "$bad" | jq -r .id)"
rejects="$(api GET "/v1/tables/employees/rejects?run_id=$bad_run")"
[[ "$(echo "$rejects" | jq -r .total_for_run)" == 3 ]] || fail "expected 3 rejected rows, got: $rejects"

bad_shape_source="$(make_source broken-shape broken_shape.csv)"
bad_shape_pipeline="$(make_pipeline broken-shape "$bad_shape_source" employees merge)"
shape="$(run_pipeline "$bad_shape_pipeline")"
[[ "$(echo "$shape" | jq -r .status)" == failed ]] || fail "a file with missing columns was not rejected: $shape"

missing_source="$(make_source missing no_such_file.csv)"
missing_pipeline="$(make_pipeline missing "$missing_source" employees merge)"
missing="$(run_pipeline "$missing_pipeline")"
[[ "$(echo "$missing" | jq -r .status)" == failed ]] || fail "a missing file did not fail the run: $missing"

after="$(inspect employees id)"
[[ "$(echo "$before" | jq -c "{rows, lake_snapshots}")" == "$(echo "$after" | jq -c "{rows, lake_snapshots}")" ]] \
  || fail "the lake table changed after broken files: before $before, after $after"
pass "broken files fail their runs, rejected rows are listed, and the lake table is unchanged"

# ---------------------------------------------------------------- rule 3
# Each crash point stops one service at a different step. An append pipeline
# is used so that any repeated write would show up as extra rows.
crash_points=(
  "ingest ingest.after_stage"
  "ingest ingest.before_ack"
  "quality quality.after_write"
  "quality quality.before_ack"
  "lakewriter lakewriter.after_lake_commit"
  "lakewriter lakewriter.before_ack"
  "catalog catalog-progress.before_ack"
)
n=0
for entry in "${crash_points[@]}"; do
  read -r service point <<<"$entry"
  n=$((n + 1))
  table="crash_$n"
  pipeline="$(make_pipeline "crash-$n" "$source_id" "$table" append)"

  stop "$service"
  start "$service" CDQ_TEST_CRASH_AT="$point"
  sleep 1
  run_id="$(api POST "/v1/pipelines/$pipeline/runs" | jq -r .id)"
  [[ "$run_id" != null && -n "$run_id" ]] || fail "could not start the run for $point"
  wait_for_crash "$service"
  start "$service"

  run=""
  for _ in $(seq 1 240); do
    run="$(api GET "/v1/runs/$run_id" 2>/dev/null || true)"
    [[ "$(echo "$run" | jq -r .status 2>/dev/null)" == committed ]] && break
    sleep 0.5
  done
  [[ "$(echo "$run" | jq -r .status)" == committed ]] || fail "run after a crash at $point did not commit: $run"
  [[ "$(echo "$run" | jq -r .rows_loaded)" == 20 ]] || fail "run after a crash at $point reports the wrong row count: $run"
  report="$(inspect "$table")"
  [[ "$(echo "$report" | jq -r .rows)" == 20 ]] || fail "after a crash at $point the table has $(echo "$report" | jq .rows) rows, expected 20: $report"
  [[ "$(echo "$report" | jq -r '.rows_by_run | length')" == 1 ]] || fail "after a crash at $point more than one run wrote rows: $report"
  [[ "$(echo "$report" | jq -r .commits)" == 1 ]] || fail "after a crash at $point the table has more than one commit: $report"
  pass "a crash at $point is recovered and the run lands exactly once"
done

echo "All Phase 1 end-to-end checks passed."

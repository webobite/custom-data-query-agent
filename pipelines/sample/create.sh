#!/usr/bin/env bash
# Creates the sample source and pipeline through the gateway, then starts a run.
#
#   CDQ_GATEWAY_URL   gateway address, default http://localhost:8000
#   CDQ_API_KEY       a key with the admin and run scopes
#
# The file source reads sample_data.csv from FILE_SOURCE_ROOT on the ingest
# service (mcp-server-python/data locally, /app/data in the Docker image).
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
url="${CDQ_GATEWAY_URL:-http://localhost:8000}"
key="${CDQ_API_KEY:?set CDQ_API_KEY to a key with the admin and run scopes}"

post() {
  curl -fsS -X POST "$url$1" -H "X-API-Key: $key" -H 'Content-Type: application/json' --data-binary "$2"
}

source_id="$(post /v1/sources "$(cat "$here/source.json")" | jq -r .id)"
pipeline_json="$(sed "s/__SOURCE_ID__/$source_id/" "$here/pipeline.json")"
pipeline_id="$(post /v1/pipelines "$pipeline_json" | jq -r .id)"
run="$(post "/v1/pipelines/$pipeline_id/runs" '{}')"
echo "source:   $source_id"
echo "pipeline: $pipeline_id"
echo "run:      $(echo "$run" | jq -r .id)"
echo "Follow it with: curl -H \"X-API-Key: \$CDQ_API_KEY\" $url/v1/runs/<run id>"

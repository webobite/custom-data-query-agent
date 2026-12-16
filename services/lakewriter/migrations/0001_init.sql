-- The lake writer's own schema ("lakewriter"). No other service reads it.
-- The DuckLake catalog itself lives elsewhere: a DuckDB file, or the
-- Postgres schema named by LAKE_METADATA_SCHEMA.

CREATE TABLE outbox (
    id           uuid PRIMARY KEY,
    subject      text NOT NULL,
    payload      bytea NOT NULL,
    trace_id     text,
    created_at   timestamptz NOT NULL DEFAULT now(),
    published_at timestamptz,
    attempts     integer NOT NULL DEFAULT 0,
    last_error   text
);
CREATE INDEX outbox_unpublished ON outbox (created_at) WHERE published_at IS NULL;

CREATE TABLE processed_events (
    consumer     text NOT NULL,
    event_id     uuid NOT NULL,
    processed_at timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (consumer, event_id)
);

-- One row per committed batch: which snapshot holds it.
CREATE TABLE commits (
    run_id       uuid PRIMARY KEY,
    tenant_id    text NOT NULL,
    pipeline_id  uuid NOT NULL,
    table_name   text NOT NULL,
    write_mode   text NOT NULL,
    snapshot_id  bigint NOT NULL,
    rows_loaded  bigint NOT NULL,
    committed_at timestamptz NOT NULL DEFAULT now()
);

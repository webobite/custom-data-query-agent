-- Catalog schema: sources, pipelines and run records.
-- Every row carries tenant_id from day one, in single-team mode too.

CREATE TABLE sources (
    id          uuid PRIMARY KEY,
    tenant_id   text NOT NULL,
    name        text NOT NULL,
    kind        text NOT NULL CHECK (kind IN ('file', 's3', 'postgres', 'rest')),
    settings    jsonb NOT NULL DEFAULT '{}'::jsonb,
    -- A reference to an encrypted secret; the secret itself never lives here.
    secret_ref  text,
    created_at  timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, name)
);

CREATE TABLE pipelines (
    id            uuid PRIMARY KEY,
    tenant_id     text NOT NULL,
    name          text NOT NULL,
    source_id     uuid NOT NULL REFERENCES sources (id),
    target_table  text NOT NULL,
    write_mode    text NOT NULL CHECK (write_mode IN ('append', 'merge', 'replace')),
    primary_key   text[] NOT NULL DEFAULT '{}',
    cursor_column text,
    checks        jsonb NOT NULL DEFAULT '[]'::jsonb,
    schedule      text,
    version       integer NOT NULL DEFAULT 1,
    created_at    timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, name)
);

CREATE TABLE runs (
    id            uuid PRIMARY KEY,
    tenant_id     text NOT NULL,
    pipeline_id   uuid NOT NULL REFERENCES pipelines (id),
    pipeline_version integer NOT NULL,
    status        text NOT NULL CHECK (status IN ('requested', 'staged', 'checked', 'committed', 'failed')),
    requested_by  text NOT NULL,
    requested_at  timestamptz NOT NULL DEFAULT now(),
    started_at    timestamptz,
    finished_at   timestamptz,
    rows_read     bigint NOT NULL DEFAULT 0,
    rows_loaded   bigint NOT NULL DEFAULT 0,
    rows_rejected bigint NOT NULL DEFAULT 0,
    snapshot_id   bigint,
    error         text
);
CREATE INDEX runs_by_pipeline ON runs (tenant_id, pipeline_id, requested_at DESC);

-- Outbox and processed events (see crates/outbox).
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

-- The ingest service's own schema ("ingest"). No other service reads it.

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

-- One row per source read: what was read and where it was staged.
CREATE TABLE reads (
    run_id       uuid PRIMARY KEY,
    tenant_id    text NOT NULL,
    pipeline_id  uuid NOT NULL,
    source_kind  text NOT NULL,
    batch_path   text,
    rows_read    bigint NOT NULL DEFAULT 0,
    bytes_read   bigint NOT NULL DEFAULT 0,
    fingerprint  text,
    error        text,
    read_at      timestamptz NOT NULL DEFAULT now()
);

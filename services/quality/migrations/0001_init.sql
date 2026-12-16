-- The quality service's own schema ("quality"). No other service reads it.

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

-- One row per checked batch.
CREATE TABLE batch_results (
    run_id        uuid PRIMARY KEY,
    tenant_id     text NOT NULL,
    pipeline_id   uuid NOT NULL,
    table_name    text NOT NULL,
    rows_read     bigint NOT NULL,
    rows_passed   bigint NOT NULL,
    rows_rejected bigint NOT NULL,
    passed        boolean NOT NULL,
    reason        text,
    checked_at    timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX batch_results_table ON batch_results (tenant_id, table_name, checked_at DESC);

-- How many rows failed each check in each batch.
CREATE TABLE check_results (
    run_id      uuid NOT NULL REFERENCES batch_results (run_id),
    check_name  text NOT NULL,
    failed_rows bigint NOT NULL,
    PRIMARY KEY (run_id, check_name)
);

-- The rejects table: rows that failed a check, with the reason. Each batch
-- keeps its first 1000 rejected rows; batch_results counts them all.
CREATE TABLE rejects (
    id            bigserial PRIMARY KEY,
    run_id        uuid NOT NULL REFERENCES batch_results (run_id),
    tenant_id     text NOT NULL,
    table_name    text NOT NULL,
    source_row    bigint NOT NULL,
    failed_checks text[] NOT NULL,
    row_data      jsonb NOT NULL,
    rejected_at   timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX rejects_table ON rejects (tenant_id, table_name, rejected_at DESC);
CREATE INDEX rejects_run ON rejects (run_id, source_row);

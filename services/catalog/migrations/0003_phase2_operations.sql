-- Phase 2: incremental cursors, retries, backfills, dead letters, rollbacks
-- and alerts.

-- Where the next incremental run starts: the cursor the last committed run
-- stopped at. NULL until a run with a cursor commits.
ALTER TABLE pipelines ADD COLUMN cursor_value text;
-- Automatic retries after a run fails because its source stayed unreachable.
ALTER TABLE pipelines ADD COLUMN max_retries integer NOT NULL DEFAULT 0
    CHECK (max_retries >= 0 AND max_retries <= 10);
ALTER TABLE pipelines ADD COLUMN retry_delay_secs integer NOT NULL DEFAULT 300
    CHECK (retry_delay_secs >= 10 AND retry_delay_secs <= 86400);

-- manual, scheduled, retry or backfill.
ALTER TABLE runs ADD COLUMN kind text NOT NULL DEFAULT 'manual'
    CHECK (kind IN ('manual', 'scheduled', 'retry', 'backfill'));
-- The run this one retries, and which try it is (1 for a first run).
ALTER TABLE runs ADD COLUMN retry_of uuid REFERENCES runs (id);
ALTER TABLE runs ADD COLUMN attempt integer NOT NULL DEFAULT 1;
-- The cursor the run read from (the pipeline's cursor when it started) and
-- the one it stopped at (from batch.staged).
ALTER TABLE runs ADD COLUMN cursor_start text;
ALTER TABLE runs ADD COLUMN cursor_end text;
ALTER TABLE runs ADD COLUMN backfill_from text;
ALTER TABLE runs ADD COLUMN backfill_to text;
-- Whether the failure may pass on its own, and when the catalog starts the
-- next try by itself. Cleared when that try starts.
ALTER TABLE runs ADD COLUMN retryable boolean NOT NULL DEFAULT false;
ALTER TABLE runs ADD COLUMN retry_at timestamptz;
CREATE INDEX runs_retry_due ON runs (retry_at) WHERE retry_at IS NOT NULL;
CREATE INDEX runs_by_tenant ON runs (tenant_id, requested_at DESC, id DESC);

-- Events that failed every delivery, copied here from the dead-letter stream.
CREATE TABLE dead_letters (
    id              uuid PRIMARY KEY,
    tenant_id       text NOT NULL,
    subject         text NOT NULL,
    consumer        text NOT NULL,
    stream_sequence bigint NOT NULL,
    run_id          uuid,
    deliveries      integer NOT NULL DEFAULT 0,
    error           text NOT NULL DEFAULT '',
    dead_at         timestamptz NOT NULL DEFAULT now(),
    UNIQUE (consumer, subject, stream_sequence)
);
CREATE INDEX dead_letters_by_tenant ON dead_letters (tenant_id, dead_at DESC);

-- Table rollbacks: requested here, done by the lake writer.
CREATE TABLE rollbacks (
    id              uuid PRIMARY KEY,
    tenant_id       text NOT NULL,
    table_name      text NOT NULL,
    snapshot_id     bigint NOT NULL,
    status          text NOT NULL DEFAULT 'requested'
        CHECK (status IN ('requested', 'done', 'failed')),
    requested_by    text NOT NULL,
    requested_at    timestamptz NOT NULL DEFAULT now(),
    finished_at     timestamptz,
    new_snapshot_id bigint,
    rows            bigint NOT NULL DEFAULT 0,
    error           text
);
-- One rollback at a time per table.
CREATE UNIQUE INDEX rollbacks_one_running ON rollbacks (tenant_id, table_name)
    WHERE status = 'requested';

-- Alerts, sent to ALERT_WEBHOOK_URL when it is set.
CREATE TABLE alerts (
    id          uuid PRIMARY KEY,
    tenant_id   text NOT NULL,
    kind        text NOT NULL,
    message     text NOT NULL,
    run_id      uuid,
    pipeline_id uuid,
    created_at  timestamptz NOT NULL DEFAULT now(),
    sent_at     timestamptz,
    attempts    integer NOT NULL DEFAULT 0,
    last_error  text,
    -- One alert of a kind per run, so a repeated event raises it once.
    UNIQUE (kind, run_id)
);
CREATE INDEX alerts_by_tenant ON alerts (tenant_id, created_at DESC);
CREATE INDEX alerts_unsent ON alerts (created_at) WHERE sent_at IS NULL;

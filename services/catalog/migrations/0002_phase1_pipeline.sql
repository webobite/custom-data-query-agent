-- Phase 1: pipeline contracts, scheduled runs and run progress.

-- Column name to type, e.g. {"id":"bigint"}; empty means every column as text.
ALTER TABLE pipelines ADD COLUMN columns jsonb NOT NULL DEFAULT '{}'::jsonb;
-- Share of rows (0 to 1) that may be rejected before the batch fails.
ALTER TABLE pipelines ADD COLUMN max_reject_fraction double precision NOT NULL DEFAULT 0
    CHECK (max_reject_fraction >= 0 AND max_reject_fraction <= 1);
-- The last schedule time a run was started for, so each time starts one run.
ALTER TABLE pipelines ADD COLUMN last_scheduled_for timestamptz;
CREATE INDEX pipelines_scheduled ON pipelines (tenant_id) WHERE schedule IS NOT NULL;

-- Which stage failed a run.
ALTER TABLE runs ADD COLUMN failed_stage text;

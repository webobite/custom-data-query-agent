-- Phase 4: repair agents.
--
-- Trial runs try a proposed fix on a private copy of the table; repair runs
-- are the first live run after an approved fix. A trial carries its config
-- change and the snapshot it was tried against.
ALTER TABLE runs DROP CONSTRAINT runs_kind_check;
ALTER TABLE runs ADD CONSTRAINT runs_kind_check
    CHECK (kind IN ('manual', 'scheduled', 'retry', 'backfill', 'trial', 'repair'));
ALTER TABLE runs ADD COLUMN config_override jsonb;
ALTER TABLE runs ADD COLUMN trial_base_snapshot bigint;
ALTER TABLE runs ADD COLUMN table_rows bigint;

-- Source column to table column, applied before the checks.
ALTER TABLE pipelines ADD COLUMN column_map jsonb NOT NULL DEFAULT '{}'::jsonb;

-- Every config version a pipeline has had. A fix is a new version, never a
-- write to data.
CREATE TABLE pipeline_versions (
    pipeline_id uuid NOT NULL REFERENCES pipelines (id),
    tenant_id   text NOT NULL,
    version     integer NOT NULL,
    config      jsonb NOT NULL,
    changed_by  text NOT NULL,
    reason      text NOT NULL DEFAULT '',
    incident_id uuid,
    created_at  timestamptz NOT NULL DEFAULT now(),
    PRIMARY KEY (pipeline_id, version)
);
INSERT INTO pipeline_versions (pipeline_id, tenant_id, version, config, changed_by, reason, created_at)
SELECT id, tenant_id, version,
       jsonb_build_object('columns', columns, 'checks', checks,
                          'max_reject_fraction', max_reject_fraction, 'column_map', column_map),
       'catalog', 'recorded when version history started', created_at
FROM pipelines;

-- One row per approved fix the catalog has handled, applied or refused.
CREATE TABLE applied_fixes (
    incident_id uuid PRIMARY KEY,
    tenant_id   text NOT NULL,
    pipeline_id uuid NOT NULL,
    ok          boolean NOT NULL,
    new_version integer,
    run_id      uuid,
    reason      text NOT NULL DEFAULT '',
    handled_at  timestamptz NOT NULL DEFAULT now()
);

-- Phase 4: the column names a batch arrived with (names only, never
-- values), for the repair agents to spot a renamed column, and the kind of
-- run, so trial batches can be told apart.
ALTER TABLE batch_results ADD COLUMN columns_seen text[] NOT NULL DEFAULT '{}';
ALTER TABLE batch_results ADD COLUMN run_kind text NOT NULL DEFAULT '';

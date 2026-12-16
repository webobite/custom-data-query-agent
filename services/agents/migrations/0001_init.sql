-- Repair agents (Phase 4): incidents, the evidence ledger, per-tenant
-- settings and daily usage. Every row carries tenant_id.

CREATE TABLE incidents (
    id               uuid PRIMARY KEY,
    tenant_id        text NOT NULL,
    pipeline_id      uuid NOT NULL,
    run_id           uuid NOT NULL,
    trigger          text NOT NULL CHECK (trigger IN ('run.failed', 'checks.degraded')),
    state            text NOT NULL CHECK (state IN ('open', 'triaged', 'investigated',
                         'trial_running', 'awaiting_approval', 'approved', 'applied',
                         'handed_over', 'rejected')),
    severity         text NOT NULL DEFAULT 'medium' CHECK (severity IN ('low', 'medium', 'high')),
    cause            text NOT NULL DEFAULT 'unknown',
    summary          text NOT NULL DEFAULT '',
    handover_reason  text,
    -- What the agents gathered, so a restarted service carries on from the
    -- stored state instead of starting over.
    facts            jsonb,
    finding          jsonb,
    candidates       jsonb NOT NULL DEFAULT '[]'::jsonb,
    candidate_index  integer NOT NULL DEFAULT 0,
    base_version     integer,
    trial_run_id     uuid,
    trial_state      text CHECK (trial_state IN ('pending', 'passed', 'failed')),
    trial_reason     text,
    model_calls      integer NOT NULL DEFAULT 0,
    tokens           integer NOT NULL DEFAULT 0,
    trial_runs       integer NOT NULL DEFAULT 0,
    decided_by       text,
    applied_version  integer,
    repair_run_id    uuid,
    trace_id         text NOT NULL DEFAULT '',
    created_at       timestamptz NOT NULL DEFAULT now(),
    updated_at       timestamptz NOT NULL DEFAULT now(),
    UNIQUE (tenant_id, run_id)
);
CREATE INDEX incidents_by_tenant ON incidents (tenant_id, created_at DESC);
CREATE INDEX incidents_by_trial ON incidents (trial_run_id) WHERE trial_run_id IS NOT NULL;

-- The evidence ledger: append-only. Every claim names what backs it.
CREATE TABLE evidence (
    seq             bigserial PRIMARY KEY,
    incident_id     uuid NOT NULL REFERENCES incidents (id),
    tenant_id       text NOT NULL,
    agent           text NOT NULL CHECK (agent IN ('triage', 'investigator', 'fixer', 'reviewer', 'system')),
    claim           text NOT NULL CHECK (length(claim) BETWEEN 1 AND 2000),
    evidence_ids    text[] NOT NULL CHECK (cardinality(evidence_ids) > 0),
    tool_calls      text[] NOT NULL DEFAULT '{}',
    model           text NOT NULL,
    prompt_version  text NOT NULL,
    confidence      double precision NOT NULL CHECK (confidence >= 0 AND confidence <= 1),
    created_at      timestamptz NOT NULL DEFAULT now()
);
CREATE INDEX evidence_by_incident ON evidence (incident_id, seq);

CREATE FUNCTION evidence_is_append_only() RETURNS trigger AS $$
BEGIN
    RAISE EXCEPTION 'the evidence ledger is append-only';
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER evidence_no_change BEFORE UPDATE OR DELETE ON evidence
    FOR EACH ROW EXECUTE FUNCTION evidence_is_append_only();
CREATE TRIGGER evidence_no_truncate BEFORE TRUNCATE ON evidence
    FOR EACH STATEMENT EXECUTE FUNCTION evidence_is_append_only();

CREATE TABLE tenant_settings (
    tenant_id                    text PRIMARY KEY,
    auto_apply                   text[] NOT NULL DEFAULT '{}',
    max_model_calls_per_incident integer NOT NULL,
    max_tokens_per_incident      integer NOT NULL,
    max_trials_per_incident      integer NOT NULL,
    max_incidents_per_day        integer NOT NULL,
    max_trials_per_day           integer NOT NULL,
    updated_by                   text NOT NULL,
    updated_at                   timestamptz NOT NULL DEFAULT now()
);

CREATE TABLE usage (
    tenant_id  text NOT NULL,
    day        date NOT NULL,
    incidents  integer NOT NULL DEFAULT 0,
    trials     integer NOT NULL DEFAULT 0,
    PRIMARY KEY (tenant_id, day)
);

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

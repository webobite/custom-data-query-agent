-- Phase 4: keys may hold the repair scope, the repair agents' own scope.
ALTER TABLE api_keys DROP CONSTRAINT api_keys_scopes_check;
ALTER TABLE api_keys ADD CONSTRAINT api_keys_scopes_check
    CHECK (scopes <@ ARRAY['read', 'run', 'admin', 'repair']::text[] AND cardinality(scopes) > 0);

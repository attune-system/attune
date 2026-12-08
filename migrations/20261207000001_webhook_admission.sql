-- An embedded upgrade can put public first to reach its migration ledger.
-- Install quota state alongside the existing webhook tables.
DO $install$
DECLARE
    previous_path TEXT := current_setting('search_path');
    install_schema NAME;
BEGIN
    SELECT n.nspname INTO STRICT install_schema
    FROM pg_catalog.pg_namespace AS n
    JOIN pg_catalog.pg_class AS identity ON identity.relnamespace = n.oid
    JOIN pg_catalog.pg_proc AS capability ON capability.pronamespace = n.oid
    WHERE n.nspname = ANY(pg_catalog.current_schemas(false))
        AND identity.relname = 'recorded_rollout_installation_identity'
        AND identity.relkind = 'r' AND identity.relowner = current_user::regrole
        AND capability.proname = 'recorded_rollout_operator_role'
        AND capability.pronargs = 0 AND capability.proowner = identity.relowner;
    PERFORM pg_catalog.set_config('search_path',
        pg_catalog.format('%I, pg_catalog, pg_temp', install_schema), true);

    CREATE TABLE webhook_admission (
        id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
        trigger_id BIGINT NOT NULL REFERENCES trigger(id) ON DELETE CASCADE,
        key_fingerprint VARCHAR(64) NOT NULL,
        source_ip TEXT NOT NULL,
        admitted_at TIMESTAMPTZ NOT NULL,
        expires_at TIMESTAMPTZ NOT NULL
    );

    CREATE INDEX webhook_admission_scope_idx
        ON webhook_admission (trigger_id, key_fingerprint, source_ip, admitted_at);
    CREATE INDEX webhook_admission_expiry_idx ON webhook_admission (expires_at, id);

    PERFORM pg_catalog.set_config('search_path', previous_path, true);
END $install$;

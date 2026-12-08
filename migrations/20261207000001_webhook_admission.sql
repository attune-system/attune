-- An embedded upgrade can put public first to reach its migration ledger.
-- Install quota state alongside the existing webhook tables.
DO $install$
DECLARE
    previous_path TEXT := current_setting('search_path');
    install_schema NAME;
BEGIN
    SELECT n.nspname INTO STRICT install_schema
    FROM pg_class AS c
    JOIN pg_namespace AS n ON n.oid = c.relnamespace
    WHERE c.oid = to_regclass('webhook_event_log');
    PERFORM set_config('search_path', format('%I, pg_catalog, pg_temp', install_schema), true);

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

    DROP INDEX idx_webhook_event_log_rate_limit;
    PERFORM set_config('search_path', previous_path, true);
END $install$;

-- Project the existing runner's verified checksums for the offline operator.
-- The runner tables remain the authoritative history. Do not adopt or write rows.
DO $install$
DECLARE
    install_schema NAME;
    ledger_search_path TEXT := current_setting('search_path');
BEGIN
    -- The embedded SQLx runner can put its public history before the actual
    -- installation schema. Pin this function to the installation, then restore
    -- the caller's search path so the runner records the same history.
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

CREATE OR REPLACE FUNCTION recorded_rollout_admin_ledger()
RETURNS TABLE(version BIGINT, checksum BYTEA, success BOOLEAN)
LANGUAGE plpgsql SECURITY DEFINER AS $ledger$
DECLARE
    install_schema NAME;
    sqlx_history REGCLASS;
    docker_history REGCLASS;
    runner_history REGCLASS := to_regclass('public._attune_migration_runner');
    runner TEXT;
    adoption BOOLEAN;
BEGIN
    IF NOT recorded_rollout_operator() THEN
        RAISE EXCEPTION 'Deployment operator role required' USING ERRCODE = '42501';
    END IF;
    install_schema := (recorded_rollout_installation()->>'schema')::NAME;
    IF install_schema IS NULL THEN
        RAISE EXCEPTION 'Installation identity missing';
    END IF;

    sqlx_history := to_regclass(format('%I._sqlx_migrations', install_schema));
    docker_history := to_regclass(format('%I._migrations', install_schema));
    IF (sqlx_history IS NULL) = (docker_history IS NULL)
        OR (install_schema <> 'public' AND (
            to_regclass('public._migrations') IS NOT NULL
            OR to_regclass('public._sqlx_migrations') IS NOT NULL
        ))
        OR NOT EXISTS (
            SELECT 1 FROM pg_class
            WHERE oid = COALESCE(sqlx_history, docker_history) AND relkind = 'r'
                AND relowner = current_user::REGROLE AND NOT relrowsecurity AND NOT relforcerowsecurity
        )
    THEN
        RAISE EXCEPTION 'Untrusted migration ledger';
    END IF;

    IF runner_history IS NOT NULL THEN
        IF NOT EXISTS (
            SELECT 1 FROM pg_class WHERE oid = runner_history AND relkind = 'r'
                AND relowner = current_user::REGROLE AND NOT relrowsecurity AND NOT relforcerowsecurity
        ) THEN
            RAISE EXCEPTION 'Untrusted migration runner claim';
        END IF;
        EXECUTE format('SELECT runner FROM %s WHERE id = 1', runner_history) INTO STRICT runner;
    END IF;
    IF sqlx_history IS NOT NULL THEN
        IF runner IS DISTINCT FROM 'sqlx' AND runner_history IS NOT NULL THEN
            RAISE EXCEPTION 'SQLx migration runner claim mismatch';
        END IF;
        RETURN QUERY EXECUTE format('SELECT version, checksum, success FROM %s ORDER BY version', sqlx_history);
        RETURN;
    END IF;

    IF runner IS DISTINCT FROM 'docker' THEN
        RAISE EXCEPTION 'Docker migration runner claim required';
    END IF;
    EXECUTE format('SELECT legacy_checksum_adoption FROM %s WHERE id = 1', runner_history) INTO STRICT adoption;
    IF adoption IS DISTINCT FROM FALSE THEN
        RAISE EXCEPTION 'Docker migration ledger checksum adoption must be closed';
    END IF;
    IF EXISTS (SELECT 1 FROM _migrations WHERE filename !~ '^[0-9]{14}_[a-z0-9_]+[.]sql$'
        OR checksum_sha384 IS NULL OR checksum_sha384 !~ '^[0-9a-f]{96}$')
    THEN
        RAISE EXCEPTION 'Invalid Docker migration ledger row';
    END IF;
    RETURN QUERY SELECT left(m.filename, 14)::BIGINT, decode(m.checksum_sha384, 'hex'), TRUE
        FROM _migrations AS m ORDER BY m.filename;
END $ledger$;

    EXECUTE pg_catalog.format('ALTER FUNCTION %I.recorded_rollout_admin_ledger() SET search_path TO pg_catalog, %I, pg_temp',
        install_schema, install_schema);
    PERFORM pg_catalog.set_config('search_path', ledger_search_path, true);
END $install$;

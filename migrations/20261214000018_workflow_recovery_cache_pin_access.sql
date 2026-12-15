-- Cache readers need the pin decision without read access to recovery records.
CREATE OR REPLACE FUNCTION workflow_recovery_cache_generation_pinned(generation_id BIGINT)
RETURNS BOOLEAN LANGUAGE plpgsql STABLE SECURITY DEFINER AS $$
DECLARE
    caller NAME := COALESCE(NULLIF(pg_catalog.current_setting('role'), 'none')::NAME, session_user);
BEGIN
    IF NOT pg_catalog.has_column_privilege(caller, 'cache_generation'::REGCLASS, 'id', 'SELECT') THEN
        RAISE insufficient_privilege USING MESSAGE = 'Cache generation read permission required';
    END IF;
    RETURN EXISTS (
        SELECT FROM workflow_recovery recovery JOIN execution e ON e.id=recovery.execution
        WHERE recovery.recovery_retained AND recovery.cache_start IS NOT NULL
          AND (recovery.cache_start->>'generation')::BIGINT=generation_id
          AND recovery.cache_start->>'completion_only' IS DISTINCT FROM 'true'
          AND e.status IN ('requested','scheduling')
    );
END
$$;

DO $trust$
BEGIN
    EXECUTE pg_catalog.format(
        'ALTER FUNCTION workflow_recovery_cache_generation_pinned(BIGINT) SET search_path TO pg_catalog, %I, pg_temp',
        pg_catalog.current_schema()
    );
END
$trust$;

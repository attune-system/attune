-- Verified completions retain the source scan proof without opening a scan.
CREATE OR REPLACE FUNCTION workflow_recovery_cache_generation_pinned(generation_id BIGINT)
RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
    SELECT EXISTS (
        SELECT FROM workflow_recovery recovery JOIN execution e ON e.id=recovery.execution
        WHERE recovery.recovery_retained AND recovery.cache_start IS NOT NULL
          AND (recovery.cache_start->>'generation')::BIGINT=generation_id
          AND recovery.cache_start->>'completion_only' IS DISTINCT FROM 'true'
          AND e.status IN ('requested','scheduling')
    )
$$;

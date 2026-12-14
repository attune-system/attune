-- A Requested or Scheduling recovery owns the handoff pin. Startup installs
-- the ordinary scanning pin in the same commit that moves the root to Running.
ALTER TABLE workflow_recovery ADD COLUMN cache_start JSONB
    CHECK (cache_start IS NULL OR (jsonb_typeof(cache_start) = 'object'
        AND (cache_start->>'generation')::BIGINT > 0));

CREATE INDEX workflow_recovery_pending_cache_generation
    ON workflow_recovery (((cache_start->>'generation')::BIGINT))
    WHERE recovery_retained AND cache_start IS NOT NULL;

CREATE FUNCTION workflow_recovery_cache_generation_pinned(generation_id BIGINT)
RETURNS BOOLEAN LANGUAGE SQL STABLE AS $$
    SELECT EXISTS (
        SELECT FROM workflow_recovery recovery JOIN execution e ON e.id=recovery.execution
        WHERE recovery.recovery_retained AND recovery.cache_start IS NOT NULL
          AND (recovery.cache_start->>'generation')::BIGINT=generation_id
          AND e.status IN ('requested','scheduling')
    )
$$;

CREATE OR REPLACE FUNCTION preserve_workflow_recovery_cache_witnesses() RETURNS TRIGGER AS $$
BEGIN
    IF OLD.recovery_retained AND NOT NEW.recovery_retained THEN
        NEW.cache_start := NULL;
    END IF;
    IF NEW.cache_witnesses IS DISTINCT FROM OLD.cache_witnesses
       OR (NEW.cache_start IS DISTINCT FROM OLD.cache_start
           AND (NEW.recovery_retained OR NEW.cache_start IS NOT NULL)) THEN
        RAISE EXCEPTION 'Workflow recovery cache evidence is immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

DROP TRIGGER workflow_recovery_cache_witnesses_immutable ON workflow_recovery;
CREATE TRIGGER workflow_recovery_cache_witnesses_immutable
    BEFORE UPDATE OF cache_witnesses, cache_start, recovery_retained ON workflow_recovery
    FOR EACH ROW EXECUTE FUNCTION preserve_workflow_recovery_cache_witnesses();

-- Preserve the graph and cache reclamation fences. Recheck the handoff pin
-- after taking exclusive parent protection so a confirmed recovery cannot race DROP.
CREATE OR REPLACE FUNCTION drop_cleanup_cache_generation(generation_id BIGINT, traversal_seconds BIGINT)
RETURNS TABLE(outcome TEXT, records_reclaimed BIGINT, bytes_reclaimed BIGINT)
LANGUAGE plpgsql AS $$
DECLARE
    namespace_id BIGINT;
    namespace_row cache_namespace%ROWTYPE;
    generation_row cache_generation%ROWTYPE;
    usage_row cache_generation_entry_usage%ROWTYPE;
    child_relation TEXT;
BEGIN
    IF traversal_seconds < 0 OR traversal_seconds IS NULL THEN RAISE EXCEPTION 'cache traversal window must be nonnegative'; END IF;
    PERFORM file_evidence_gc_entry();
    IF file_evidence_cache_generation_pinned(generation_id) THEN
        RETURN QUERY SELECT 'ineligible'::TEXT,0::BIGINT,0::BIGINT; RETURN;
    END IF;
    PERFORM pg_advisory_xact_lock(7821101,0);
    LOCK TABLE ONLY cache_entry IN ACCESS EXCLUSIVE MODE;
    SELECT namespace INTO namespace_id FROM cache_generation WHERE id=generation_id;
    IF NOT FOUND THEN RETURN QUERY SELECT 'absent'::TEXT,0::BIGINT,0::BIGINT; RETURN; END IF;
    SELECT * INTO STRICT namespace_row FROM cache_namespace WHERE id=namespace_id FOR UPDATE;
    SELECT * INTO STRICT generation_row FROM cache_generation WHERE id=generation_id FOR UPDATE;
    IF namespace_row.active_generation IS NOT DISTINCT FROM generation_id
       OR NOT COALESCE(generation_row.state='failed' OR (generation_row.state='retired'
          AND generation_row.readable_until<=clock_timestamp()
          AND generation_row.retired<=clock_timestamp()-make_interval(secs=>traversal_seconds::DOUBLE PRECISION)),FALSE)
       OR file_evidence_cache_generation_pinned(generation_id)
       OR workflow_recovery_cache_generation_pinned(generation_id)
       OR EXISTS(SELECT 1 FROM workflow_cache_iteration i JOIN workflow_execution w ON w.id=i.workflow_execution
          WHERE i.generation=generation_id AND i.state='scanning'
          AND w.status NOT IN ('completed','failed','cancelled','timeout','abandoned')) THEN
        RETURN QUERY SELECT 'ineligible'::TEXT,0::BIGINT,0::BIGINT; RETURN;
    END IF;
    child_relation:=validate_cache_generation_partition(generation_id);
    PERFORM 1 FROM cache_deployment_physical_byte_usage WHERE id=1 FOR UPDATE;
    IF NOT FOUND THEN RAISE EXCEPTION 'cache deployment usage is missing'; END IF;
    PERFORM 1 FROM cache_owner_physical_byte_usage WHERE owner_type=namespace_row.owner_type AND owner=namespace_row.owner FOR UPDATE;
    IF NOT FOUND THEN RAISE EXCEPTION 'cache owner usage is missing'; END IF;
    SELECT * INTO STRICT usage_row FROM cache_generation_entry_usage WHERE generation=generation_id FOR UPDATE;
    EXECUTE format('DROP TABLE %s',child_relation);
    UPDATE cache_deployment_physical_byte_usage SET physical_bytes=physical_bytes-usage_row.physical_bytes
      WHERE id=1 AND physical_bytes>=usage_row.physical_bytes;
    IF NOT FOUND THEN RAISE EXCEPTION 'cache deployment usage underflow'; END IF;
    UPDATE cache_owner_physical_byte_usage SET physical_bytes=physical_bytes-usage_row.physical_bytes
      WHERE owner_type=namespace_row.owner_type AND owner=namespace_row.owner AND physical_bytes>=usage_row.physical_bytes;
    IF NOT FOUND THEN RAISE EXCEPTION 'cache owner usage underflow'; END IF;
    DELETE FROM cache_generation_entry_usage WHERE generation=generation_id;
    DELETE FROM cache_ingest_chunk WHERE generation=generation_id;
    DELETE FROM cache_generation WHERE id=generation_id;
    IF NOT FOUND THEN RAISE EXCEPTION 'cache generation disappeared during reclamation'; END IF;
    UPDATE cache_entry_statistics_state SET partitions_dropped=partitions_dropped+1 WHERE id=TRUE;
    IF NOT FOUND THEN RAISE EXCEPTION 'cache statistics state is missing'; END IF;
    RETURN QUERY SELECT 'dropped'::TEXT,usage_row.record_count,usage_row.physical_bytes;
END; $$;

CREATE TABLE workflow_cache_batch_witness (
    iteration BIGINT NOT NULL,
    ordinal BIGINT NOT NULL CHECK (ordinal >= 0),
    execution BIGINT NOT NULL,
    dispatch BIGINT NOT NULL UNIQUE REFERENCES workflow_task_dispatch(id) ON DELETE CASCADE,
    start_after TEXT COLLATE "C",
    end_at TEXT COLLATE "C" NOT NULL,
    record_count INTEGER NOT NULL CHECK (record_count BETWEEN 1 AND 1000),
    membership_digest TEXT NOT NULL CHECK (length(membership_digest) = 64),
    PRIMARY KEY (iteration, ordinal),
    CHECK (start_after IS NULL OR start_after < end_at)
);

COMMENT ON COLUMN workflow_cache_batch_witness.iteration IS
    'Cache iteration identity. Dispatch retention owns this evidence independently of generation reclamation.';

CREATE FUNCTION preserve_workflow_recovery_cache_witnesses() RETURNS TRIGGER AS $$
BEGIN
    IF NEW.cache_witnesses IS DISTINCT FROM OLD.cache_witnesses THEN
        RAISE EXCEPTION 'Workflow recovery cache evidence is immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER workflow_recovery_cache_witnesses_immutable
    BEFORE UPDATE OF cache_witnesses ON workflow_recovery
    FOR EACH ROW EXECUTE FUNCTION preserve_workflow_recovery_cache_witnesses();

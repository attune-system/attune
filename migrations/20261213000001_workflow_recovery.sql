CREATE TABLE workflow_recovery (
    source_execution BIGINT PRIMARY KEY,
    source_workflow BIGINT NOT NULL,
    execution BIGINT NOT NULL UNIQUE,
    actor BIGINT NOT NULL,
    idempotency_key UUID NOT NULL,
    request_digest TEXT NOT NULL,
    selected_task TEXT NOT NULL,
    selected_attempt BIGINT NOT NULL,
    reused_tasks TEXT[] NOT NULL,
    reused_attempts BIGINT[] NOT NULL,
    acknowledged_attempts BIGINT[] NOT NULL,
    prefix_results JSONB,
    source_retained BOOLEAN NOT NULL DEFAULT TRUE,
    recovery_retained BOOLEAN NOT NULL DEFAULT TRUE,
    created TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    CHECK (source_execution <> execution),
    CHECK (cardinality(reused_tasks) = cardinality(reused_attempts)),
    CHECK (recovery_retained = (prefix_results IS NOT NULL)),
    CHECK (prefix_results IS NULL OR jsonb_typeof(prefix_results) = 'object')
);

-- The execution IDs are lineage, with the same independent retention as other
-- runtime references. Serialize cleanup of both endpoints on the recovery row.
CREATE FUNCTION retain_workflow_recovery_lineage() RETURNS TRIGGER AS $$
BEGIN
    UPDATE workflow_recovery
    SET source_retained = source_retained AND source_execution <> OLD.id,
        recovery_retained = recovery_retained AND execution <> OLD.id,
        prefix_results = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_results END
    WHERE source_execution = OLD.id OR execution = OLD.id;

    IF FOUND THEN
        DELETE FROM workflow_recovery
        WHERE (source_execution = OLD.id OR execution = OLD.id)
          AND NOT source_retained AND NOT recovery_retained;
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER retain_workflow_recovery_lineage
AFTER DELETE ON execution FOR EACH ROW EXECUTE FUNCTION retain_workflow_recovery_lineage();

-- The successor dispatch and checkpoint are committed together. When retention
-- removes that dispatch, a newly requested recovery can no longer use the checkpoint.
CREATE TABLE workflow_publish_checkpoint (
    successor_dispatch BIGINT PRIMARY KEY REFERENCES workflow_task_dispatch(id) ON DELETE CASCADE,
    producer_attempt BIGINT NOT NULL,
    transition_digest TEXT NOT NULL,
    variables JSONB NOT NULL CHECK (jsonb_typeof(variables) = 'object')
);

-- A linked run uses its own copy after admission, even if the source expires.
ALTER TABLE workflow_recovery ADD COLUMN prefix_variables JSONB
    CHECK (prefix_variables IS NULL OR (recovery_retained AND jsonb_typeof(prefix_variables) = 'object'));

CREATE OR REPLACE FUNCTION retain_workflow_recovery_lineage() RETURNS TRIGGER AS $$
BEGIN
    UPDATE workflow_recovery
    SET source_retained = source_retained AND source_execution <> OLD.id,
        recovery_retained = recovery_retained AND execution <> OLD.id,
        prefix_results = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_results END,
        prefix_variables = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_variables END
    WHERE source_execution = OLD.id OR execution = OLD.id;

    IF FOUND THEN
        DELETE FROM workflow_recovery
        WHERE (source_execution = OLD.id OR execution = OLD.id)
          AND NOT source_retained AND NOT recovery_retained;
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

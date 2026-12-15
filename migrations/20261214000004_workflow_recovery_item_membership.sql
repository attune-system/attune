-- The original with_items render and its dispatches commit together.
CREATE TABLE workflow_recovery_item_membership (
    workflow BIGINT NOT NULL REFERENCES workflow_execution(id) ON DELETE CASCADE,
    task TEXT NOT NULL,
    items JSONB NOT NULL CHECK (jsonb_typeof(items) = 'array' AND jsonb_array_length(items) BETWEEN 1 AND 256),
    PRIMARY KEY (workflow, task)
);

ALTER TABLE workflow_recovery ADD COLUMN startup_items JSONB
    CHECK (startup_items IS NULL OR (recovery_retained AND jsonb_typeof(startup_items) = 'array' AND jsonb_array_length(startup_items) BETWEEN 1 AND 256));

CREATE OR REPLACE FUNCTION retain_workflow_recovery_lineage() RETURNS TRIGGER AS $$
BEGIN
    UPDATE workflow_recovery
    SET source_retained = source_retained AND source_execution <> OLD.id,
        recovery_retained = recovery_retained AND execution <> OLD.id,
        prefix_results = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_results END,
        prefix_variables = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_variables END,
        reconciliation = CASE WHEN execution = OLD.id THEN '{}' ELSE reconciliation END,
        reconciliation_verified_at = CASE WHEN execution = OLD.id THEN NULL ELSE reconciliation_verified_at END,
        startup_items = CASE WHEN execution = OLD.id THEN NULL ELSE startup_items END
    WHERE source_execution = OLD.id OR execution = OLD.id;

    IF FOUND THEN
        DELETE FROM workflow_recovery
        WHERE (source_execution = OLD.id OR execution = OLD.id)
          AND NOT source_retained AND NOT recovery_retained;
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

ALTER TABLE workflow_recovery ADD COLUMN prefix_inquiry JSONB
    CHECK (prefix_inquiry IS NULL OR (recovery_retained AND jsonb_typeof(prefix_inquiry) = 'object'));

CREATE OR REPLACE FUNCTION retain_workflow_recovery_lineage() RETURNS TRIGGER AS $$
BEGIN
    UPDATE workflow_recovery
    SET source_retained = source_retained AND source_execution <> OLD.id,
        recovery_retained = recovery_retained AND execution <> OLD.id,
        prefix_results = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_results END,
        prefix_variables = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_variables END,
        reconciliation = CASE WHEN execution = OLD.id THEN '{}' ELSE reconciliation END,
        reconciliation_verified_at = CASE WHEN execution = OLD.id THEN NULL ELSE reconciliation_verified_at END,
        startup_items = CASE WHEN execution = OLD.id THEN NULL ELSE startup_items END,
        prefix_inquiry = CASE WHEN execution = OLD.id THEN NULL ELSE prefix_inquiry END
    WHERE source_execution = OLD.id OR execution = OLD.id;

    IF FOUND THEN
        DELETE FROM workflow_recovery
        WHERE (source_execution = OLD.id OR execution = OLD.id)
          AND NOT source_retained AND NOT recovery_retained;
    END IF;
    RETURN OLD;
END;
$$ LANGUAGE plpgsql;

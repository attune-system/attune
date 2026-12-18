ALTER TABLE workflow_recovery ADD COLUMN nested_starts JSONB NOT NULL DEFAULT '{}'
    CHECK (jsonb_typeof(nested_starts) = 'object'
        AND (recovery_retained OR nested_starts = '{}'));

CREATE FUNCTION clear_retired_workflow_recovery_nested_starts() RETURNS TRIGGER AS $$
BEGIN
    NEW.nested_starts := '{}';
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER clear_retired_workflow_recovery_nested_starts
BEFORE UPDATE OF recovery_retained ON workflow_recovery
FOR EACH ROW WHEN (OLD.recovery_retained AND NOT NEW.recovery_retained)
EXECUTE FUNCTION clear_retired_workflow_recovery_nested_starts();

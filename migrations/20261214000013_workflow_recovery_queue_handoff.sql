-- Keep dispatch and item identities as historical runtime references. The
-- recovery can only start while the successor still owns the replacement lease.
ALTER TABLE workflow_recovery ADD COLUMN queue_source JSONB,
    ADD COLUMN queue_lease UUID,
    ADD CONSTRAINT workflow_recovery_queue_handoff_shape CHECK (
        (queue_source IS NULL) = (queue_lease IS NULL)
        AND (queue_source IS NULL OR jsonb_typeof(queue_source) = 'object')
    );

CREATE FUNCTION preserve_workflow_recovery_queue_handoff() RETURNS TRIGGER AS $$
BEGIN
    IF OLD.recovery_retained AND NOT NEW.recovery_retained THEN
        NEW.queue_source := NULL;
        NEW.queue_lease := NULL;
    END IF;
    IF (NEW.queue_source, NEW.queue_lease) IS DISTINCT FROM (OLD.queue_source, OLD.queue_lease)
       AND (NEW.recovery_retained OR NEW.queue_source IS NOT NULL OR NEW.queue_lease IS NOT NULL) THEN
        RAISE EXCEPTION 'Workflow recovery queue handoff is immutable';
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER workflow_recovery_queue_handoff_immutable
    BEFORE UPDATE OF queue_source, queue_lease, recovery_retained ON workflow_recovery
    FOR EACH ROW EXECUTE FUNCTION preserve_workflow_recovery_queue_handoff();

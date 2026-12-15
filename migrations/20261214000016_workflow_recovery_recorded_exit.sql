-- Admission retention also owns this claim. Opening launch links its exact delivery.
CREATE TABLE workflow_recovery_recorded_claim (
    execution BIGINT PRIMARY KEY,
    admission BIGINT NOT NULL UNIQUE REFERENCES runtime_authority_admission(id) ON DELETE CASCADE,
    worker BIGINT NOT NULL CHECK (worker > 0),
    worker_instance UUID NOT NULL,
    delivery BIGINT UNIQUE REFERENCES worker_delivery_context(id) ON DELETE CASCADE,
    could_have_acted BOOLEAN,
    observed_at TIMESTAMPTZ,
    CHECK ((could_have_acted IS NULL) = (observed_at IS NULL)),
    CHECK (observed_at IS NULL OR delivery IS NOT NULL)
);

CREATE FUNCTION guard_workflow_recovery_recorded_claim() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.execution IS DISTINCT FROM OLD.execution
       OR NEW.admission IS DISTINCT FROM OLD.admission
       OR NEW.worker IS DISTINCT FROM OLD.worker
       OR NEW.worker_instance IS DISTINCT FROM OLD.worker_instance
       OR OLD.delivery IS NOT NULL AND NEW.delivery IS DISTINCT FROM OLD.delivery
       OR OLD.observed_at IS NOT NULL AND (NEW.observed_at IS DISTINCT FROM OLD.observed_at
           OR NEW.could_have_acted IS DISTINCT FROM OLD.could_have_acted)
    THEN RAISE EXCEPTION 'Recorded recovery claim, launch and stop observations are immutable';
    END IF;
    RETURN NEW;
END;
$$;
CREATE TRIGGER workflow_recovery_recorded_claim_immutable
BEFORE UPDATE ON workflow_recovery_recorded_claim
FOR EACH ROW EXECUTE FUNCTION guard_workflow_recovery_recorded_claim();

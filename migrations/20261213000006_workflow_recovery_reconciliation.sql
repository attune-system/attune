ALTER TABLE delegated_execution_attempt ADD COLUMN recovery_settled_at TIMESTAMPTZ;
UPDATE delegated_execution_attempt SET recovery_settled_at = clock_timestamp()
WHERE recovery_settled;
ALTER TABLE delegated_execution_attempt
    ADD CHECK (recovery_settled = (recovery_settled_at IS NOT NULL));

CREATE OR REPLACE FUNCTION guard_delegated_execution_attempt() RETURNS TRIGGER AS $$
BEGIN
    IF NEW.execution IS DISTINCT FROM OLD.execution OR NEW.attempt IS DISTINCT FROM OLD.attempt
       OR NEW.producer_kind IS DISTINCT FROM OLD.producer_kind
       OR NEW.worker IS DISTINCT FROM OLD.worker OR OLD.closed AND NOT NEW.closed
       OR OLD.recovery_settled_at IS NOT NULL
          AND NEW.recovery_settled_at IS DISTINCT FROM OLD.recovery_settled_at
    THEN RAISE EXCEPTION 'Delegated attempt identity, closure and settlement are immutable'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

ALTER TABLE workflow_recovery
    ADD COLUMN reconciliation TEXT[] NOT NULL DEFAULT '{}',
    ADD COLUMN reconciliation_verified_at BIGINT,
    ADD CHECK (cardinality(reconciliation) <= 64),
    ADD CHECK ((cardinality(reconciliation) = 0) = (reconciliation_verified_at IS NULL));

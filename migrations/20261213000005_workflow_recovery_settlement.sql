ALTER TABLE delegated_execution_attempt
    ADD COLUMN recovery_settled BOOLEAN NOT NULL DEFAULT FALSE,
    ADD CHECK (NOT recovery_settled OR producer_kind = 'worker');

-- Revoking a producer closes its Attune authority. Only a worker reporting
-- confirmed local shutdown can also settle the attempt for workflow recovery.
CREATE OR REPLACE FUNCTION guard_delegated_execution_attempt() RETURNS TRIGGER AS $$
BEGIN
    IF NEW.execution IS DISTINCT FROM OLD.execution OR NEW.attempt IS DISTINCT FROM OLD.attempt
       OR NEW.producer_kind IS DISTINCT FROM OLD.producer_kind
       OR NEW.worker IS DISTINCT FROM OLD.worker OR OLD.closed AND NOT NEW.closed
       OR OLD.recovery_settled AND NOT NEW.recovery_settled
    THEN RAISE EXCEPTION 'Delegated attempt identity, closure and settlement are immutable'; END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

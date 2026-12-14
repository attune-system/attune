-- Previous recoveries could only be confirmed by the execution owner.
ALTER TABLE workflow_recovery ADD COLUMN owner BIGINT;
UPDATE workflow_recovery SET owner = actor;
ALTER TABLE workflow_recovery ALTER COLUMN owner SET NOT NULL;

-- Preserve the match-time delegated rule decision after event/enforcement
-- retention. Only workflow roots admitted through that decision have this row.
CREATE TABLE workflow_recovery_rule_source (
    execution BIGINT PRIMARY KEY REFERENCES execution(id) ON DELETE CASCADE,
    enforcement BIGINT NOT NULL,
    rule BIGINT NOT NULL,
    rule_ref TEXT NOT NULL,
    trigger_ref TEXT NOT NULL,
    sponsor BIGINT NOT NULL,
    grant_digest TEXT NOT NULL,
    schema_digest TEXT NOT NULL,
    input_digest TEXT NOT NULL
);

CREATE TRIGGER workflow_recovery_rule_source_immutable
BEFORE UPDATE ON workflow_recovery_rule_source
FOR EACH ROW EXECUTE FUNCTION guard_execution_runtime_read_origin();

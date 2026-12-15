-- A cancelled linked run can carry completed results before it has a workflow row.
ALTER TABLE workflow_recovery DROP CONSTRAINT workflow_recovery_check4;

-- Record the applied transition separately from the child's terminal status.
CREATE TABLE workflow_recovery_fork_outcome (
    workflow BIGINT NOT NULL REFERENCES workflow_execution(id) ON DELETE CASCADE,
    task TEXT NOT NULL,
    producer_attempt BIGINT NOT NULL,
    PRIMARY KEY (workflow, task)
);

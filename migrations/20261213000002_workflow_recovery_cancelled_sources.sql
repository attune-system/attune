-- A cancelled source can stop before workflow initialization or before the
-- selected task has an execution. Retain IDs when there is a row to reference.
ALTER TABLE workflow_recovery
    ALTER COLUMN source_workflow DROP NOT NULL,
    ALTER COLUMN selected_attempt DROP NOT NULL,
    ADD CHECK (selected_attempt IS NULL OR source_workflow IS NOT NULL),
    ADD CHECK (source_workflow IS NOT NULL OR cardinality(reused_tasks) = 0);

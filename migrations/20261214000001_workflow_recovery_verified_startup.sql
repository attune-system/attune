-- An imported result can finish the workflow or publish before the first child.
-- The marker belongs to the linked admission, including when it stops before startup.
ALTER TABLE workflow_recovery ADD COLUMN verified_startup_task TEXT
    CHECK (verified_startup_task IS NULL OR verified_startup_task = ANY(reused_tasks));

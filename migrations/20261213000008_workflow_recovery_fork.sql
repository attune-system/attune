ALTER TABLE workflow_recovery ADD COLUMN startup_predecessor TEXT;

-- A publishing sibling can settle before its all-required join is ready.
CREATE TABLE workflow_recovery_fork_checkpoint (
    id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,
    workflow BIGINT NOT NULL REFERENCES workflow_execution(id) ON DELETE CASCADE,
    task TEXT NOT NULL,
    producer_attempt BIGINT NOT NULL,
    transition_digest TEXT NOT NULL,
    variables JSONB NOT NULL CHECK (jsonb_typeof(variables) = 'object'),
    UNIQUE (workflow, task)
);

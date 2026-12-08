-- Keep active leases and their UUIDs across the coordinated API upgrade.
ALTER TABLE execution_log_stream_lease
    ADD COLUMN global_slot BIGINT,
    ADD COLUMN identity_slot BIGINT;

WITH ranked AS (
    SELECT id,
           row_number() OVER (ORDER BY created, id) - 1 AS global_slot,
           row_number() OVER (PARTITION BY identity_id ORDER BY created, id) - 1 AS identity_slot
    FROM execution_log_stream_lease
)
UPDATE execution_log_stream_lease AS lease
SET global_slot = ranked.global_slot, identity_slot = ranked.identity_slot
FROM ranked WHERE lease.id = ranked.id;

ALTER TABLE execution_log_stream_lease
    ALTER COLUMN global_slot SET NOT NULL,
    ALTER COLUMN identity_slot SET NOT NULL,
    ADD CHECK (global_slot >= 0 AND identity_slot >= 0),
    ADD UNIQUE (global_slot),
    ADD UNIQUE (identity_id, identity_slot);

-- Keep the dense delivery protocol without rescanning the outbox on each append.
CREATE TABLE workflow_log_outbox_cursor (
    workflow_execution BIGINT PRIMARY KEY REFERENCES workflow_execution(id) ON DELETE CASCADE,
    next_sequence BIGINT NOT NULL CHECK (next_sequence > 0)
);

INSERT INTO workflow_log_outbox_cursor (workflow_execution, next_sequence)
SELECT workflow_execution, MAX(sequence) + 1
FROM workflow_log_outbox
GROUP BY workflow_execution;

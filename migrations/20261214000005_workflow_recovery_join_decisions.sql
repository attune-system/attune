-- Capture the targets whose guards were satisfied when the transition ran.
-- Earlier outcomes cannot establish the order in which join prerequisites settled.
ALTER TABLE workflow_recovery_fork_outcome ADD COLUMN dispatch_targets TEXT[]
    CHECK (dispatch_targets IS NULL OR (fired_targets IS NOT NULL AND dispatch_targets <@ fired_targets));

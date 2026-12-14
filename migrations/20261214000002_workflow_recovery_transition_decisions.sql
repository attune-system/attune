-- NULL distinguishes missing or protected decisions from an applied transition
-- that selected no successors.
ALTER TABLE workflow_recovery_fork_outcome ADD COLUMN fired_targets TEXT[];

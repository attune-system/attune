ALTER TABLE workflow_cache_iteration ADD COLUMN transition_attempt BIGINT
    CHECK (transition_attempt IS NULL OR (transition_attempt > 0 AND state = 'completed'));

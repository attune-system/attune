-- Keep completion and stale-lease recovery on the same accepted retry budget.
-- Existing markers have no recorded budget and continue to use their fallback.
ALTER TABLE work_queue_bulk_api_dispatch
    ADD COLUMN retry_limit BIGINT CHECK (retry_limit BETWEEN 0 AND 4294967295);

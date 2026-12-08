-- Preserve all historical numbers and paths. Scoped log numbers occupy a
-- disjoint BIGINT range, ordered by sequence allocation (with gaps).
ALTER TABLE artifact_version
    ALTER COLUMN version TYPE BIGINT,
    ADD COLUMN log_attempt UUID,
    ADD COLUMN log_channel TEXT,
    ADD COLUMN log_assignment BIGINT,
    ADD CONSTRAINT artifact_version_log_allocation_check CHECK (
        (log_attempt IS NULL AND log_channel IS NULL AND log_assignment IS NULL
            AND version <= 2147483647)
        OR (log_attempt IS NOT NULL AND execution IS NOT NULL AND log_channel IS NOT NULL
            AND log_channel IN ('stdout', 'stderr')
            AND version > 2147483647 AND version - 2147483647 = id)
    );

-- Manager assignments are separate producer contexts. No execution or
-- assignment FK: log retention is independent of both lifecycles.
CREATE UNIQUE INDEX uq_artifact_version_log_allocation
    ON artifact_version (execution, log_channel, log_attempt, log_assignment)
    NULLS NOT DISTINCT WHERE log_attempt IS NOT NULL;

CREATE OR REPLACE FUNCTION next_artifact_version(p_artifact_id BIGINT)
RETURNS INTEGER AS $$
    SELECT (COALESCE(MAX(version), 0) + 1)::INTEGER
    FROM artifact_version
    WHERE artifact = p_artifact_id AND version <= 2147483647;
$$ LANGUAGE sql;

COMMENT ON COLUMN artifact_version.version IS
    'Per-artifact ordinal for ordinary and historical versions; sequence allocation order for execution-scoped logs. Scoped numbers are above the historical INTEGER range.';

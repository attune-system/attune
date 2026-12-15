ALTER TABLE workflow_cache_batch_witness
    ALTER COLUMN dispatch DROP NOT NULL,
    ADD COLUMN recovery BIGINT REFERENCES workflow_recovery(execution) ON DELETE CASCADE,
    ADD CHECK ((dispatch IS NULL) <> (recovery IS NULL));

CREATE INDEX workflow_cache_batch_witness_recovery
    ON workflow_cache_batch_witness (recovery) WHERE recovery IS NOT NULL;

COMMENT ON COLUMN workflow_cache_batch_witness.recovery IS
    'The linked recovery admission owns a reused ordinal with no child dispatch in this scan.';

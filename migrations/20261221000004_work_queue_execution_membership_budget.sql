-- One accepted execution can retain 64 KiB of BIGINT member IDs. This is
-- independent of the number of ready rows a queue may contain.
ALTER TABLE runtime_accepted_batch_manifest
    DROP CONSTRAINT runtime_accepted_batch_manifest_item_ids_check,
    ADD CONSTRAINT runtime_accepted_batch_manifest_item_ids_check
        CHECK (cardinality(item_ids) > 0 AND cardinality(item_ids) * 8::BIGINT <= 65536);

-- An inherited contributor occupies one slot in the same membership ledger.
ALTER TABLE recorded_queue_execution_input
    DROP CONSTRAINT recorded_queue_execution_input_expected_items_check1,
    ADD CONSTRAINT recorded_queue_execution_input_expected_items_check1
        CHECK (expected_items * 8::BIGINT <= 65536);

ALTER TABLE recorded_queue_item_input
    DROP CONSTRAINT recorded_queue_item_input_expected_contributors_check,
    ADD CONSTRAINT recorded_queue_item_input_expected_contributors_check
        CHECK (expected_contributors > 0 AND expected_contributors * 8::BIGINT <= 65536);

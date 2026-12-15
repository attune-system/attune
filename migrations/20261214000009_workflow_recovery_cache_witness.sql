-- Admission records proof of a completed cache scan. These historical IDs
-- intentionally carry no foreign keys or cache-generation pins.
ALTER TABLE workflow_recovery ADD COLUMN cache_witnesses JSONB NOT NULL DEFAULT '{}'
    CHECK (jsonb_typeof(cache_witnesses) = 'object');

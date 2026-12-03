ALTER TABLE artifact_upload_grant
    ADD COLUMN staged_provider_version TEXT,
    ADD CONSTRAINT artifact_upload_grant_staged_file_only
        CHECK (staged_provider_version IS NULL OR segment_sequence IS NULL) NOT VALID;

COMMENT ON COLUMN artifact_upload_grant.staged_provider_version IS
    'Exact provider version verified for the byte count and digest in this file grant before staged publication.';

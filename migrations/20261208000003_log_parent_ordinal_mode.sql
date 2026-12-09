-- SQLx can place the migration ledger schema first. Install runtime log
-- objects alongside the existing artifact table, then restore the ledger path.
DO $install$
DECLARE
    previous_path TEXT := pg_catalog.current_setting('search_path');
    install_schema NAME;
BEGIN
    SELECT n.nspname INTO STRICT install_schema
    FROM pg_catalog.pg_namespace n
    JOIN pg_catalog.pg_class c ON c.relnamespace = n.oid
    WHERE c.oid = 'artifact'::regclass;
    PERFORM pg_catalog.set_config('search_path',
        pg_catalog.format('%I, pg_temp', install_schema), true);

    -- Adopt sequence ordering once per parent. Preserve existing version numbers
    -- and allow ordinary uploads to participate in the same allocation order.
    ALTER TABLE artifact ADD COLUMN sequence_log_ordinals BOOLEAN NOT NULL DEFAULT FALSE;

    UPDATE artifact a SET sequence_log_ordinals = TRUE
    WHERE EXISTS (SELECT 1 FROM artifact_version v WHERE v.artifact = a.id AND v.log_attempt IS NOT NULL);

    ALTER TABLE artifact_version DROP CONSTRAINT artifact_version_log_allocation_check;
    ALTER TABLE artifact_version ADD CONSTRAINT artifact_version_log_allocation_check CHECK (
        (log_attempt IS NULL AND log_channel IS NULL AND log_assignment IS NULL
            AND (version <= 2147483647 OR version - 2147483647 = id))
        OR (execution IS NOT NULL AND log_channel IS NOT NULL AND log_attempt IS NOT NULL
            AND version > 2147483647 AND version - 2147483647 = id
            AND ((log_channel IN ('stdout', 'stderr') AND log_attempt <> '00000000-0000-0000-0000-000000000000')
                 OR (log_channel = 'workflow' AND log_attempt = '00000000-0000-0000-0000-000000000000'
                     AND log_assignment IS NULL)))
    );

    EXECUTE $ddl$
CREATE FUNCTION assign_log_parent_ordinal() RETURNS TRIGGER AS $$
DECLARE
    sequence_order BOOLEAN;
BEGIN
    IF NEW.log_attempt IS NOT NULL THEN
        RETURN NEW;
    END IF;
    SELECT sequence_log_ordinals INTO sequence_order FROM artifact
    WHERE id = NEW.artifact FOR KEY SHARE;
    IF sequence_order THEN
        IF NEW.object_key = format('artifacts/%s/v%s', NEW.artifact, NEW.version) THEN
            NEW.object_key := format('artifacts/%s/uploads/%s', NEW.artifact, gen_random_uuid());
        END IF;
        NEW.version := 2147483647 + NEW.id;
    END IF;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql
$ddl$;

    CREATE TRIGGER assign_log_parent_ordinal
    BEFORE INSERT ON artifact_version FOR EACH ROW EXECUTE FUNCTION assign_log_parent_ordinal();

    PERFORM pg_catalog.set_config('search_path', previous_path, true);
END $install$;

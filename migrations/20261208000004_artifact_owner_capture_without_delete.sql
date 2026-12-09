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

    EXECUTE $ddl$
CREATE OR REPLACE FUNCTION capture_artifact_runtime_owner_binding() RETURNS TRIGGER AS $$
DECLARE
    structural_owner BIGINT;
    structural_pack BIGINT;
BEGIN
    -- Harmless metadata changes must not rebind an old artifact to a component
    -- that was deleted and recreated under the same ref.
    IF TG_OP = 'UPDATE' AND NEW.scope IS NOT DISTINCT FROM OLD.scope
       AND NEW.owner IS NOT DISTINCT FROM OLD.owner THEN
        RETURN NEW;
    END IF;
    CASE NEW.scope
        WHEN 'pack' THEN
            SELECT id, id INTO structural_owner, structural_pack FROM pack WHERE ref = NEW.owner;
        WHEN 'action' THEN
            SELECT id, CASE WHEN management_origin = 'pack' THEN pack ELSE NULL END
            INTO structural_owner, structural_pack FROM action WHERE ref = NEW.owner;
        WHEN 'sensor' THEN
            SELECT id, CASE WHEN management_origin = 'pack' THEN pack ELSE NULL END
            INTO structural_owner, structural_pack FROM sensor WHERE ref = NEW.owner;
        WHEN 'identity' THEN
            IF NEW.owner ~ '^[0-9]{1,19}$' THEN
                IF NEW.owner::NUMERIC BETWEEN 1 AND 9223372036854775807 THEN
                    SELECT id INTO structural_owner FROM identity WHERE id = NEW.owner::BIGINT;
                END IF;
            END IF;
        WHEN 'system' THEN
            structural_owner := NULL;
    END CASE;
    IF NEW.scope <> 'system' AND structural_owner IS NULL THEN
        -- An INSERT has no pre-existing binding to remove. Issuing even an
        -- empty DELETE would enter graph reclamation from a capture transaction.
        IF TG_OP = 'UPDATE' THEN
            DELETE FROM artifact_runtime_owner_binding WHERE artifact = NEW.id;
        END IF;
        RETURN NEW;
    END IF;
    INSERT INTO artifact_runtime_owner_binding
        (artifact, owner_type, owner_ref, owner_id, managing_pack)
    VALUES (NEW.id, NEW.scope, NEW.owner, structural_owner, structural_pack)
    ON CONFLICT (artifact) DO UPDATE SET
        owner_type = EXCLUDED.owner_type, owner_ref = EXCLUDED.owner_ref,
        owner_id = EXCLUDED.owner_id, managing_pack = EXCLUDED.managing_pack;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql
$ddl$;

    PERFORM pg_catalog.set_config('search_path', previous_path, true);
END $install$;

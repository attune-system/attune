-- Apply in one transaction as the dedicated NOLOGIN installation owner.
-- The caller sets the installation schema first on the local search_path.
-- The managed provisioner grants these entrypoints directly to the separate
-- supervisor login in the same transaction.
DO $profile$
DECLARE
    installation_schema NAME := current_schema();
    installation_owner OID := current_user::REGROLE;
    target RECORD;
    checked INTEGER := 0;
    parent_oid REGCLASS;
BEGIN
    IF NOT EXISTS (
        SELECT 1
        FROM pg_catalog.pg_namespace AS ns
        JOIN pg_catalog.pg_roles AS owner ON owner.oid = ns.nspowner
        WHERE ns.nspname = installation_schema AND owner.oid = installation_owner
            AND NOT owner.rolcanlogin AND NOT owner.rolsuper AND NOT owner.rolcreaterole
            AND NOT owner.rolcreatedb AND NOT owner.rolreplication AND NOT owner.rolbypassrls
    ) OR EXISTS (
        SELECT 1
        FROM pg_catalog.pg_namespace AS ns
        CROSS JOIN LATERAL pg_catalog.aclexplode(
            COALESCE(ns.nspacl, pg_catalog.acldefault('n', ns.nspowner))
        ) AS acl
        WHERE ns.nspname IN (installation_schema, 'pg_catalog')
            AND acl.privilege_type = 'CREATE' AND acl.grantee <> ns.nspowner
    ) THEN
        RAISE EXCEPTION 'Native maintenance requires a trusted installation schema' USING ERRCODE = '42501';
    END IF;

    FOREACH parent_oid IN ARRAY ARRAY['event'::REGCLASS, 'execution_history'::REGCLASS, 'audit_event'::REGCLASS]
    LOOP
        IF NOT EXISTS (
            SELECT 1 FROM pg_class
            WHERE oid = parent_oid AND relkind = 'p'
                AND relnamespace = installation_schema::REGNAMESPACE AND relowner = installation_owner
        ) OR EXISTS (
            SELECT 1 FROM pg_inherits AS inheritance
            JOIN pg_class AS leaf ON leaf.oid = inheritance.inhrelid
            WHERE inheritance.inhparent = parent_oid
                AND (leaf.relkind <> 'r' OR leaf.relnamespace <> installation_schema::REGNAMESPACE
                     OR leaf.relowner <> installation_owner)
        ) THEN
            RAISE EXCEPTION 'Native parents and leaves must belong to the installation owner' USING ERRCODE = '42501';
        END IF;
    END LOOP;

    FOR target IN
        SELECT p.oid, p.proname, p.oid::REGPROCEDURE AS signature
        FROM pg_catalog.pg_proc AS p
        WHERE p.oid IN (
            'native_partition_ensure_day(native_partition_parent,timestamptz,bigint)'::REGPROCEDURE,
            'native_partition_expire(native_partition_parent,bigint,timestamptz)'::REGPROCEDURE
        ) AND p.pronamespace = installation_schema::REGNAMESPACE AND p.proowner = installation_owner
            AND NOT p.prosecdef AND p.proconfig IS NULL
    LOOP
        -- Omit pg_catalog so PostgreSQL searches it implicitly first while
        -- unqualified CREATE TABLE still targets the installation schema.
        EXECUTE format('REVOKE ALL ON FUNCTION %s FROM PUBLIC', target.signature);
        IF EXISTS (
            SELECT 1 FROM pg_catalog.pg_proc AS p
            CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) AS acl
            WHERE p.oid = target.oid AND acl.grantee <> installation_owner
        ) THEN
            RAISE EXCEPTION 'Unexpected native-maintenance grants' USING ERRCODE = '42501';
        END IF;
        IF target.proname = 'native_partition_ensure_day' THEN
            EXECUTE format('ALTER FUNCTION %s RENAME TO native_partition_ensure_day_private', target.signature);
        ELSE
            EXECUTE format('ALTER FUNCTION %s RENAME TO native_partition_expire_private', target.signature);
        END IF;
        checked := checked + 1;
    END LOOP;
    IF checked <> 2 THEN
        RAISE EXCEPTION 'Missing installation-owned native maintenance functions' USING ERRCODE = '42501';
    END IF;

    -- Enter the evidence gate even for a direct SQL caller. The supervisor
    -- repository already takes this lock in its bounded operation transaction.
    EXECUTE format($wrapper$
        CREATE FUNCTION native_partition_ensure_day(managed native_partition_parent, day timestamptz, row_cap bigint)
        RETURNS TABLE(outcome text, rows_moved bigint)
        LANGUAGE plpgsql SECURITY DEFINER SET search_path TO %I, pg_temp AS $body$
        BEGIN
            IF current_setting('transaction_isolation') <> 'read committed' THEN
                RAISE EXCEPTION 'Native maintenance requires READ COMMITTED' USING ERRCODE = '25000';
            END IF;
            IF managed IS NULL OR day IS NULL OR row_cap IS NULL THEN
                RAISE EXCEPTION 'Native partition repair arguments must be non-null' USING ERRCODE = '22023';
            END IF;
            PERFORM file_evidence_gc_entry();
            -- The event DELETE guard suppresses pinned rows during a physical
            -- move. Defer before DDL rather than fail DEFAULT bound validation
            -- and abort the entire supervisor partition cycle.
            IF managed = 'event' AND row_cap > 0 AND row_cap < 9223372036854775807
                AND isfinite(day) AND day = date_trunc('day', day, 'UTC')
                AND EXISTS (
                    SELECT 1 FROM file_evidence_pin AS pin
                    JOIN ONLY event_default AS event
                      ON event.id = pin.source AND event.created = pin.source_created
                    WHERE pin.kind = 'event'
                        AND pin.source_created >= day AND pin.source_created < day + interval '24 hours'
                )
            THEN
                RETURN QUERY SELECT 'deferred_pinned'::text, 0::bigint;
                RETURN;
            END IF;
            RETURN QUERY SELECT repair.outcome, repair.rows_moved
                FROM native_partition_ensure_day_private(managed, day, row_cap) AS repair;
        END
        $body$
    $wrapper$, installation_schema);
    -- The private expiry routine takes the evidence lock before checking pins.
    -- READ COMMITTED lets its subsequent statements see pins committed by a
    -- writer that held the lock first.
    EXECUTE format($wrapper$
        CREATE FUNCTION native_partition_expire(managed native_partition_parent, registry_id bigint, cutoff timestamptz)
        RETURNS boolean
        LANGUAGE plpgsql SECURITY DEFINER SET search_path TO %I, pg_temp AS $body$
        BEGIN
            IF current_setting('transaction_isolation') <> 'read committed' THEN
                RAISE EXCEPTION 'Native maintenance requires READ COMMITTED' USING ERRCODE = '25000';
            END IF;
            IF managed IS NULL OR registry_id IS NULL OR cutoff IS NULL OR NOT isfinite(cutoff) THEN
                RAISE EXCEPTION 'Native partition expiry requires a parent, registry ID and finite cutoff' USING ERRCODE = '22023';
            END IF;
            RETURN native_partition_expire_private(managed, registry_id, cutoff);
        END
        $body$
    $wrapper$, installation_schema);
    REVOKE ALL ON FUNCTION native_partition_ensure_day(native_partition_parent,timestamptz,bigint) FROM PUBLIC;
    REVOKE ALL ON FUNCTION native_partition_expire(native_partition_parent,bigint,timestamptz) FROM PUBLIC;
    IF EXISTS (
        SELECT 1 FROM pg_catalog.pg_proc AS p
        CROSS JOIN LATERAL pg_catalog.aclexplode(p.proacl) AS acl
        WHERE p.oid IN (
            'native_partition_ensure_day(native_partition_parent,timestamptz,bigint)'::REGPROCEDURE,
            'native_partition_expire(native_partition_parent,bigint,timestamptz)'::REGPROCEDURE
        )
            AND acl.grantee <> installation_owner
    ) THEN
        RAISE EXCEPTION 'Unexpected native-maintenance wrapper grants' USING ERRCODE = '42501';
    END IF;
END $profile$;

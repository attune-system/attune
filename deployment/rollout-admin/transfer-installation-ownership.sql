-- One-shot DBA cutover. The driver verifies the existing ledger, retains all
-- rows/OIDs, and executes this and the observation install in one transaction.
-- No cluster-wide REASSIGN OWNED or DROP OWNED.
DO $cutover$
DECLARE
    manifest JSONB;
    db RECORD;
    ns RECORD;
    legacy RECORD;
    owner_role RECORD;
    installation UUID;
    relation RECORD;
    routine RECORD;
    data_type RECORD;
    marker REGCLASS := to_regclass('public._attune_migration_runner');
BEGIN
    SELECT document INTO STRICT manifest FROM pg_temp.rollout_provision_input;
    IF (SELECT array_agg(key ORDER BY key) FROM jsonb_object_keys(manifest) AS key)
        IS DISTINCT FROM ARRAY['database', 'database_oid', 'installation', 'legacy',
            'owner', 'schema', 'schema_oid', 'version']
        OR manifest->>'version' IS DISTINCT FROM '1'
    THEN
        RAISE EXCEPTION 'Invalid ownership inventory';
    END IF;
    SELECT * INTO STRICT db FROM pg_database
        WHERE datname = current_database() AND datname = manifest->>'database'
            AND oid = (manifest->>'database_oid')::OID;
    SELECT * INTO STRICT ns FROM pg_namespace
        WHERE nspname = manifest->>'schema' AND oid = (manifest->>'schema_oid')::OID
            AND nspname NOT IN ('pg_catalog', 'public', 'information_schema')
            AND nspname !~ '^pg_';
    SELECT * INTO STRICT legacy FROM pg_roles
        WHERE rolname = manifest->'legacy'->>'name' AND oid = (manifest->'legacy'->>'oid')::OID;
    SELECT * INTO STRICT owner_role FROM pg_roles
        WHERE rolname = manifest->'owner'->>'name' AND oid = (manifest->'owner'->>'oid')::OID;
    IF ns.nspowner <> legacy.oid OR db.datdba <> legacy.oid OR legacy.oid = owner_role.oid
        OR legacy.rolsuper OR session_user = legacy.rolname OR NOT legacy.rolcanlogin
        OR owner_role.rolcanlogin OR owner_role.rolsuper OR owner_role.rolcreatedb OR owner_role.rolcreaterole
        OR owner_role.rolbypassrls OR owner_role.rolreplication
        OR EXISTS (SELECT 1 FROM pg_auth_members WHERE member = owner_role.oid OR roleid = owner_role.oid)
        OR EXISTS (SELECT 1 FROM pg_stat_activity WHERE datid = db.oid AND pid <> pg_backend_pid())
        OR EXISTS (SELECT 1 FROM pg_prepared_xacts WHERE database = db.datname)
        OR EXISTS (
            SELECT 1 FROM aclexplode(COALESCE(ns.nspacl, acldefault('n', ns.nspowner)))
            WHERE privilege_type = 'CREATE' AND grantee <> ns.nspowner
        )
    THEN
        RAISE EXCEPTION 'Ownership or quiescence precondition failed';
    END IF;
    IF NOT EXISTS (
        SELECT 1 FROM pg_proc
        WHERE pronamespace = ns.oid AND proname = 'recorded_rollout_installation'
            AND pronargs = 0 AND proowner = legacy.oid
            AND proconfig = ARRAY[format('search_path=pg_catalog, %I, pg_temp', ns.nspname)]
    ) THEN
        RAISE EXCEPTION 'Untrusted installation identity helper';
    END IF;
    EXECUTE format('SELECT (%I.recorded_rollout_installation()->>''uuid'')::UUID', ns.nspname)
        INTO installation;
    IF installation IS NULL OR installation IS DISTINCT FROM (manifest->>'installation')::UUID
        OR to_regclass(format('%I.recorded_consumer_binding', ns.nspname)) IS NOT NULL
    THEN
        RAISE EXCEPTION 'Wrong installation or transport already installed';
    END IF;

    EXECUTE format('ALTER DATABASE %I OWNER TO %I', db.datname, owner_role.rolname);
    EXECUTE format('REVOKE CONNECT ON DATABASE %I FROM PUBLIC, %I', db.datname, legacy.rolname);
    EXECUTE format('ALTER SCHEMA %I OWNER TO %I', ns.nspname, owner_role.rolname);
    EXECUTE format('REVOKE CREATE, USAGE ON SCHEMA %I FROM %I', ns.nspname, legacy.rolname);

    -- Transfer table-owned sequences with their tables first. Plain sequences,
    -- partition leaves, and the migration history retain their original OIDs.
    FOR relation IN
        SELECT c.oid, c.relname, c.relkind FROM pg_class AS c
        WHERE c.relnamespace = ns.oid AND c.relowner = legacy.oid
            AND c.relkind IN ('r','p','S','v','m','f')
        ORDER BY (c.relkind = 'S'), c.oid
    LOOP
        IF EXISTS (SELECT 1 FROM pg_class WHERE oid = relation.oid AND relowner = legacy.oid) THEN
            EXECUTE format('ALTER %s %I.%I OWNER TO %I',
                CASE relation.relkind
                    WHEN 'S' THEN 'SEQUENCE' WHEN 'v' THEN 'VIEW'
                    WHEN 'm' THEN 'MATERIALIZED VIEW' WHEN 'f' THEN 'FOREIGN TABLE' ELSE 'TABLE'
                END, ns.nspname, relation.relname, owner_role.rolname);
        END IF;
    END LOOP;
    FOR routine IN SELECT p.oid::REGPROCEDURE AS signature, p.prokind FROM pg_proc AS p
        WHERE p.pronamespace = ns.oid AND p.proowner = legacy.oid
    LOOP
        EXECUTE format('ALTER %s %s OWNER TO %I',
            CASE routine.prokind WHEN 'a' THEN 'AGGREGATE' ELSE 'ROUTINE' END,
            routine.signature, owner_role.rolname);
    END LOOP;
    FOR data_type IN
        SELECT t.typname, t.typtype FROM pg_type AS t
        LEFT JOIN pg_class AS c ON c.oid = t.typrelid
        WHERE t.typnamespace = ns.oid AND t.typowner = legacy.oid
            AND (t.typtype IN ('d','e','r') OR c.relkind = 'c')
    LOOP
        EXECUTE format('ALTER %s %I.%I OWNER TO %I',
            CASE data_type.typtype WHEN 'd' THEN 'DOMAIN' ELSE 'TYPE' END,
            ns.nspname, data_type.typname, owner_role.rolname);
    END LOOP;
    IF marker IS NOT NULL THEN
        IF NOT EXISTS (SELECT 1 FROM pg_class WHERE oid = marker AND relkind = 'r' AND relowner = legacy.oid) THEN
            RAISE EXCEPTION 'Unexpected migration runner marker owner';
        END IF;
        EXECUTE format('ALTER TABLE %s OWNER TO %I', marker, owner_role.rolname);
    END IF;

    -- Abort on ownership kinds outside the reviewed transfer (e.g. an extension
    -- object not owned by its DBA), or an effective CONNECT grant to the old login.
    IF has_database_privilege(legacy.oid, db.oid, 'CONNECT')
        OR has_schema_privilege(legacy.oid, ns.oid, 'CREATE')
        OR EXISTS (
            SELECT 1 FROM pg_shdepend AS d
            CROSS JOIN LATERAL pg_identify_object(d.classid, d.objid, d.objsubid) AS object
            WHERE d.dbid = db.oid AND d.deptype = 'o' AND d.refobjid = legacy.oid
                AND object.schema = ns.nspname
        )
        OR EXISTS (
            SELECT 1 FROM pg_stat_activity WHERE datid = db.oid AND pid <> pg_backend_pid()
        )
    THEN
        RAISE EXCEPTION 'Legacy ownership, database access or active session remains';
    END IF;
END $cutover$;

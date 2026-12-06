-- Explicit offline DBA supplement for cache-capable development runtime roles.
-- Existing externally owned names+OIDs only; no role/schema/ownership creation.
DO $profile$
DECLARE d JSONB; s NAME; e JSONB; r RECORD; owner_id OID; cache_id OID; api_id OID; member_id OID;
 apis JSONB; inventory_roles JSONB; api_ids OID[]; roster OID;
 owner_name NAME; cache_name NAME; api_name NAME; maintenance_name NAME;
 tables TEXT[]:=ARRAY['cache_namespace','cache_generation','cache_entry','cache_ingest_chunk','cache_generation_clone','cache_generation_entry_usage','cache_owner_physical_byte_usage','cache_deployment_physical_byte_usage','cache_entry_statistics_state','cache_live_request'];
 t TEXT; creator OID;
BEGIN
 SELECT document INTO STRICT d FROM pg_temp.cache_runtime_provision_input;
 IF (SELECT array_agg(k ORDER BY k) FROM jsonb_object_keys(d - 'api_peers') k) IS DISTINCT FROM ARRAY['api','cache_owner','database_oid','installation','maintenance','migrator','owner','schema','schema_oid','version']::TEXT[] OR (d->>'version') IS DISTINCT FROM '1' THEN RAISE EXCEPTION 'Invalid cache role inventory'; END IF;
 s:=(d->>'schema')::NAME;
 IF s::TEXT<>d->>'schema' OR s::TEXT !~ '^[a-z][a-z0-9_]{0,62}$' THEN RAISE EXCEPTION 'Invalid schema'; END IF;
 IF d ? 'api_peers' AND jsonb_typeof(d->'api_peers') IS DISTINCT FROM 'array' THEN RAISE EXCEPTION 'Invalid API peer inventory'; END IF;
 apis:=jsonb_build_array(d->'api') || COALESCE(d->'api_peers','[]'::jsonb);
 IF jsonb_array_length(apis) NOT BETWEEN 1 AND 64 THEN RAISE EXCEPTION 'Invalid API roster size'; END IF;
 inventory_roles:=jsonb_build_array(d->'owner',d->'cache_owner',d->'migrator') || apis
     || CASE WHEN d->'maintenance'='null'::JSONB THEN '[]'::JSONB ELSE jsonb_build_array(d->'maintenance') END;
 FOR e IN SELECT value FROM jsonb_array_elements(inventory_roles) LOOP
  IF (SELECT count(*) FROM jsonb_object_keys(e))<>2 OR e->>'name' !~ '^[a-z][a-z0-9_]{0,62}$' THEN RAISE EXCEPTION 'Invalid owned role'; END IF;
  SELECT * INTO STRICT r FROM pg_roles WHERE oid=(e->>'oid')::OID AND rolname=e->>'name';
  IF r.rolsuper OR r.rolcreaterole OR r.rolcreatedb OR r.rolreplication OR r.rolbypassrls OR r.rolcanlogin IS DISTINCT FROM (e NOT IN (d->'owner',d->'cache_owner')) THEN RAISE EXCEPTION 'Conflicting role attributes'; END IF;
 END LOOP;
 IF (SELECT count(DISTINCT (x->>'oid')::OID) FROM jsonb_array_elements(inventory_roles) x)
      <> jsonb_array_length(inventory_roles) THEN RAISE EXCEPTION 'Roles must be distinct'; END IF;
 SELECT array_agg((x->>'oid')::OID) INTO api_ids FROM jsonb_array_elements(apis) x;
 owner_id:=(d->'owner'->>'oid')::OID;cache_id:=(d->'cache_owner'->>'oid')::OID;
 owner_name:=(d->'owner'->>'name')::NAME;cache_name:=(d->'cache_owner'->>'name')::NAME;
 IF NOT EXISTS(SELECT 1 FROM pg_database WHERE datname=current_database() AND oid=(d->>'database_oid')::OID) OR NOT EXISTS(SELECT 1 FROM pg_namespace WHERE nspname=s AND oid=(d->>'schema_oid')::OID AND nspowner=owner_id) OR EXISTS(SELECT 1 FROM pg_namespace n CROSS JOIN LATERAL aclexplode(COALESCE(n.nspacl,acldefault('n',n.nspowner))) a WHERE n.nspname IN(s,'pg_catalog') AND a.privilege_type='CREATE' AND a.grantee<>n.nspowner) THEN RAISE EXCEPTION 'Trusted schema ownership/ACL required'; END IF;
 IF EXISTS(SELECT 1 FROM pg_auth_members WHERE member=cache_id) OR EXISTS(SELECT 1 FROM pg_auth_members WHERE member=owner_id AND (roleid<>cache_id OR NOT inherit_option OR NOT set_option OR admin_option)) OR EXISTS(SELECT 1 FROM pg_auth_members WHERE member=ANY(api_ids) OR roleid=ANY(api_ids)) THEN RAISE EXCEPTION 'Unexpected owner/runtime membership'; END IF;
 member_id:=(d->'migrator'->>'oid')::OID;
 IF NOT EXISTS(SELECT 1 FROM pg_auth_members WHERE member=member_id AND roleid=owner_id AND NOT inherit_option AND set_option AND NOT admin_option) OR EXISTS(SELECT 1 FROM pg_auth_members WHERE member=member_id AND (roleid<>owner_id OR inherit_option OR NOT set_option OR admin_option)) THEN RAISE EXCEPTION 'Exact migrator assumption required'; END IF;
 roster:=to_regclass(format('%I.cache_partition_creator_principal',s));
 IF NOT EXISTS(SELECT 1 FROM pg_class WHERE oid=roster AND relowner=owner_id
       AND relkind='r' AND NOT relrowsecurity AND NOT relforcerowsecurity)
 OR EXISTS(SELECT 1 FROM pg_class c CROSS JOIN LATERAL aclexplode(COALESCE(c.relacl,acldefault('r',c.relowner))) a
           WHERE c.oid=roster AND a.grantee<>owner_id)
 THEN RAISE EXCEPTION 'Private cache creator roster required'; END IF;
 FOREACH api_id IN ARRAY api_ids LOOP
 IF has_schema_privilege(api_id,s,'CREATE') OR has_schema_privilege(api_id,'pg_catalog','CREATE') OR has_schema_privilege(api_id,'public','CREATE') OR has_database_privilege(api_id,current_database(),'CREATE') THEN RAISE EXCEPTION 'API may not create schema objects'; END IF;
 IF EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace CROSS JOIN LATERAL aclexplode(COALESCE(c.relacl,acldefault('r',c.relowner))) a WHERE n.nspname=s AND c.relname=ANY(tables) AND a.grantee=api_id AND (a.is_grantable OR a.privilege_type NOT IN ('SELECT','INSERT','UPDATE','DELETE')))
 OR has_table_privilege(api_id,to_regclass(format('%I.cache_partition_creation_intent',s)),'SELECT,INSERT,UPDATE,DELETE,TRUNCATE,REFERENCES,TRIGGER') OR has_any_column_privilege(api_id,roster,'SELECT,INSERT,UPDATE,REFERENCES')
 THEN RAISE EXCEPTION 'Unexpected cache runtime privilege'; END IF;
 END LOOP;
 creator:=to_regprocedure(format('%I.create_cache_generation_partition(bigint)',s));
 IF NOT EXISTS(SELECT 1 FROM pg_proc p WHERE p.oid=creator AND p.proowner=owner_id AND p.prosecdef AND p.proconfig=ARRAY[format('search_path=pg_catalog, %I, pg_temp',s)])
 OR EXISTS(SELECT 1 FROM pg_proc p CROSS JOIN LATERAL aclexplode(COALESCE(p.proacl,acldefault('f',p.proowner))) a WHERE p.oid=creator AND (a.grantee<>owner_id AND (NOT (a.grantee=ANY(api_ids)) OR a.is_grantable))) THEN RAISE EXCEPTION 'Guarded candidate and exact creator ACL required'; END IF;
 IF NOT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace JOIN pg_partitioned_table p ON p.partrelid=c.oid WHERE n.nspname=s AND c.relname='cache_entry' AND c.relowner=cache_id AND p.partstrat='l') OR EXISTS(SELECT 1 FROM pg_inherits h JOIN pg_class c ON c.oid=h.inhrelid WHERE h.inhparent=to_regclass(format('%I.cache_entry',s)) AND c.relowner<>cache_id) THEN RAISE EXCEPTION 'Existing cache ownership conflicts; no ownership adoption'; END IF;
 -- The driver verifies the full authoritative runner history before this supplement.
 IF (SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
     WHERE n.nspname=s AND c.relname IN ('_sqlx_migrations','_migrations'))<>1
 OR NOT EXISTS(SELECT 1 FROM pg_class c JOIN pg_namespace n ON n.oid=c.relnamespace
     WHERE n.nspname=s AND c.relname IN ('_sqlx_migrations','_migrations')
        AND c.relowner=owner_id AND c.relkind='r' AND NOT c.relrowsecurity AND NOT c.relforcerowsecurity)
 THEN RAISE EXCEPTION 'Trusted migration history required'; END IF;
 EXECUTE format('SELECT 1 FROM %I.recorded_rollout_active WHERE singleton FOR UPDATE',s) INTO STRICT r;
 EXECUTE format('SELECT installation FROM %I.recorded_rollout_installation_identity WHERE id=1',s) INTO STRICT r;
 IF r.installation IS DISTINCT FROM (d->>'installation')::UUID THEN RAISE EXCEPTION 'Installation mismatch'; END IF;
 EXECUTE format('GRANT %I TO %I WITH INHERIT TRUE, SET TRUE',cache_name,owner_name);
 EXECUTE format('SELECT EXISTS (SELECT 1 FROM %I.cache_partition_creator_principal c
      LEFT JOIN pg_roles r ON r.oid=c.principal AND r.rolname=c.login
      WHERE NOT c.principal=ANY($1) OR r.oid IS NULL)',s) INTO r USING api_ids;
 IF r.exists THEN RAISE EXCEPTION 'Conflicting existing creator roster'; END IF;
 FOR e IN SELECT value FROM jsonb_array_elements(apis) LOOP
  api_id:=(e->>'oid')::OID;api_name:=(e->>'name')::NAME;
  EXECUTE format('INSERT INTO %I.cache_partition_creator_principal(principal,login)
     VALUES ($1,$2) ON CONFLICT (principal) DO NOTHING',s) USING api_id,api_name;
 EXECUTE format('GRANT USAGE ON SCHEMA %I TO %I,%I',s,api_name,cache_name);
 FOREACH t IN ARRAY tables LOOP EXECUTE format('GRANT SELECT,INSERT,UPDATE,DELETE ON %I.%I TO %I',s,t,api_name); END LOOP;
 FOREACH t IN ARRAY ARRAY['runtime_retention_config','platform_catalog_state','file_evidence_pin','runtime_native_cache_frontier','workflow_cache_iteration','workflow_execution'] LOOP EXECUTE format('GRANT SELECT ON %I.%I TO %I',s,t,api_name); END LOOP;
 EXECUTE format('GRANT USAGE,SELECT ON SEQUENCE %I.cache_namespace_id_seq,%I.cache_generation_id_seq,%I.cache_entry_id_seq,%I.cache_ingest_chunk_id_seq TO %I',s,s,s,s,api_name);
 EXECUTE format('GRANT EXECUTE ON FUNCTION %I.create_cache_generation_partition(BIGINT) TO %I',s,api_name);
 END LOOP;
 IF d->'maintenance'<>'null'::JSONB THEN
  member_id:=(d->'maintenance'->>'oid')::OID;maintenance_name:=(d->'maintenance'->>'name')::NAME;
  IF EXISTS(SELECT 1 FROM pg_auth_members WHERE member=member_id AND (roleid<>cache_id OR NOT inherit_option OR set_option OR admin_option)) OR has_schema_privilege(member_id,s,'CREATE') OR has_schema_privilege(member_id,'public','CREATE') OR has_schema_privilege(member_id,'pg_catalog','CREATE') OR has_database_privilege(member_id,current_database(),'CREATE') THEN RAISE EXCEPTION 'Maintenance scope conflict'; END IF;
  EXECUTE format('GRANT %I TO %I WITH INHERIT TRUE, SET FALSE',cache_name,maintenance_name);
  EXECUTE format('GRANT USAGE ON SCHEMA %I TO %I',s,maintenance_name);
  FOREACH t IN ARRAY tables LOOP EXECUTE format('GRANT SELECT,UPDATE,DELETE ON %I.%I TO %I',s,t,maintenance_name); END LOOP;
  FOREACH t IN ARRAY ARRAY['file_evidence_pin','runtime_native_cache_frontier','workflow_cache_iteration','workflow_execution','runtime_retention_config'] LOOP EXECUTE format('GRANT SELECT ON %I.%I TO %I',s,t,maintenance_name); END LOOP;
 END IF;
END $profile$;

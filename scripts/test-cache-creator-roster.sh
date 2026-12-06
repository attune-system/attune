#!/usr/bin/env bash
# Owned PostgreSQL smoke test for the cache creator roster and rollout inventory.
set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mktemp -d "${ATTUNE_NATIVE_PROFILE_EVIDENCE_DIR:-${TMPDIR:-/tmp}}/attune-cache-profile-XXXXXX")
echo "Evidence: $out"
container=attune-cache-profile-${out##*-}
container_id=$(docker run -d --network none --name "$container" --label attune.validation=cache-profile -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18)
cleanup() {
    local status=$?
    trap - EXIT
    if ! docker rm -fv "$container_id" >/dev/null; then
        status=1
    fi
    exit "$status"
}
trap cleanup EXIT
docker cp migrations "$container:/candidate-migrations"
docker cp docker/run-migrations.sh "$container:/run-attune-migrations"
pg() { docker exec -i "$container" psql -X -v ON_ERROR_STOP=1 "$@"; }
for i in $(seq 1 45); do docker exec "$container" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1 && break; sleep 1; done
pg -U postgres <<'SQL'
CREATE ROLE installation_owner NOLOGIN;
CREATE ROLE offline_migrator LOGIN;
GRANT installation_owner TO offline_migrator WITH INHERIT FALSE, SET TRUE;
CREATE ROLE trial_supervisor LOGIN;
CREATE ROLE trial_api LOGIN;
CREATE DATABASE native_trial OWNER installation_owner;
SQL
pg -U postgres -d native_trial <<'SQL'
CREATE EXTENSION pgcrypto;
CREATE EXTENSION "uuid-ossp";
ALTER ROLE offline_migrator IN DATABASE native_trial SET role = 'installation_owner';
SQL
docker exec "$container" env DB_HOST=127.0.0.1 DB_USER=offline_migrator DB_NAME=native_trial MIGRATIONS_DIR=/candidate-migrations STANDARD_INDEX_SEEDER=/usr/bin/true bash /run-attune-migrations >"$out/migrations.log" 2>&1
docker cp deployment/rollout-admin/cache-partition-creation.candidate.sql "$container:/cache-creation.sql"
docker cp deployment/rollout-admin/cache-runtime-profile.sql "$container:/cache-profile.sql"
pg -U postgres -d native_trial <<'SQL' | tee "$out/validation.log"
CREATE ROLE cohort_api_b LOGIN;
CREATE ROLE cache_fixture_owner NOLOGIN;
CREATE ROLE cache_fixture_maintenance LOGIN;
BEGIN;
SET LOCAL search_path = attune, pg_temp;
ALTER TABLE cache_entry OWNER TO cache_fixture_owner;
SET LOCAL ROLE installation_owner;
\i /cache-creation.sql
RESET ROLE;
CREATE TEMP TABLE cache_runtime_provision_input(document jsonb) ON COMMIT DROP;
INSERT INTO cache_runtime_provision_input
SELECT jsonb_build_object(
 'version',1,'database_oid',(SELECT oid FROM pg_database WHERE datname=current_database()),
 'installation',(SELECT installation FROM recorded_rollout_installation_identity WHERE id=1),
 'schema','attune','schema_oid','attune'::regnamespace::oid,
 'owner',(SELECT jsonb_build_object('name',rolname,'oid',oid) FROM pg_roles WHERE rolname='installation_owner'),
 'cache_owner',(SELECT jsonb_build_object('name',rolname,'oid',oid) FROM pg_roles WHERE rolname='cache_fixture_owner'),
 'api_peers',jsonb_build_array((SELECT jsonb_build_object('name',rolname,'oid',oid) FROM pg_roles WHERE rolname='cohort_api_b')),
 'api',(SELECT jsonb_build_object('name',rolname,'oid',oid) FROM pg_roles WHERE rolname='trial_api'),
 'maintenance',(SELECT jsonb_build_object('name',rolname,'oid',oid) FROM pg_roles WHERE rolname='cache_fixture_maintenance'),
 'migrator',(SELECT jsonb_build_object('name',rolname,'oid',oid) FROM pg_roles WHERE rolname='offline_migrator'));
\i /cache-profile.sql
COMMIT;
SELECT runner,legacy_checksum_adoption FROM public._attune_migration_runner;
SELECT count(*) FROM _migrations;
SQL
pg -h localhost -U trial_api -d native_trial <<'SQL' | tee -a "$out/validation.log"
BEGIN;
SET LOCAL search_path=attune,pg_temp;
SELECT pg_advisory_xact_lock(7821101,0);
LOCK TABLE ONLY cache_entry IN SHARE UPDATE EXCLUSIVE MODE;
INSERT INTO cache_namespace(owner_type,namespace,mode) VALUES ('system','docker-ledger-fixture','live') RETURNING id AS namespace_id \gset
INSERT INTO cache_generation(namespace,client_refresh_id,expected_chunk_count,state,activated)
 VALUES (:namespace_id,'live',0,'active',clock_timestamp()) RETURNING id AS generation_id \gset
SELECT create_cache_generation_partition(:generation_id);
UPDATE cache_namespace SET active_generation=:generation_id WHERE id=:namespace_id;
COMMIT;
SQL
pg -h localhost -U cohort_api_b -d native_trial <<'SQL' | tee -a "$out/validation.log"
BEGIN;
SET LOCAL search_path=attune,pg_temp;
SELECT pg_advisory_xact_lock(7821101,0);
LOCK TABLE ONLY cache_entry IN SHARE UPDATE EXCLUSIVE MODE;
INSERT INTO cache_namespace(owner_type,namespace,mode) VALUES ('system','docker-ledger-peer-fixture','live') RETURNING id AS namespace_id \gset
INSERT INTO cache_generation(namespace,client_refresh_id,expected_chunk_count,state,activated)
 VALUES (:namespace_id,'live',0,'active',clock_timestamp()) RETURNING id AS generation_id \gset
SELECT create_cache_generation_partition(:generation_id);
UPDATE cache_namespace SET active_generation=:generation_id WHERE id=:namespace_id;
COMMIT;
SQL
pg -At -U postgres -d native_trial -c "SELECT count(*)=2 AND bool_and(child.relowner='cache_fixture_owner'::regrole) FROM pg_inherits i JOIN pg_class child ON child.oid=i.inhrelid WHERE inhparent='attune.cache_entry'::regclass" | tee -a "$out/validation.log" | grep -Fx t
echo 'Both independently inventoried API logins created cache backing on the Docker ledger' | tee -a "$out/validation.log"
pg -h localhost -U cache_fixture_maintenance -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path=attune,pg_temp;
DO $probe$ BEGIN
 IF has_schema_privilege(current_user,'attune','CREATE') THEN
   RAISE EXCEPTION 'cache maintenance received schema CREATE';
 END IF;
END $probe$;
ANALYZE cache_entry(generation,external_id,id,size_bytes);
SQL
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path=attune,pg_temp;
CREATE ROLE trial_api_peer LOGIN;
GRANT USAGE ON SCHEMA attune TO trial_api_peer;
GRANT EXECUTE ON FUNCTION create_cache_generation_partition(bigint) TO trial_api_peer;
SQL
if pg -h localhost -U trial_api -d native_trial <<'SQL' >>"$out/validation.log" 2>&1
BEGIN;
SET LOCAL search_path=attune,pg_temp;
SELECT pg_advisory_xact_lock(7821101,0);
LOCK TABLE ONLY cache_entry IN SHARE UPDATE EXCLUSIVE MODE;
INSERT INTO cache_namespace(owner_type,namespace,mode) VALUES ('system','cache-peer-grant-probe','live') RETURNING id AS namespace_id \gset
INSERT INTO cache_generation(namespace,client_refresh_id,expected_chunk_count,state,activated)
 VALUES (:namespace_id,'live',0,'active',clock_timestamp());
ROLLBACK;
SQL
then
 exit 1
fi
rg -F 'Cache partition context denied' "$out/validation.log"
pg -At -U postgres -d native_trial -c "SELECT NOT EXISTS (SELECT 1 FROM attune.cache_namespace WHERE namespace='cache-peer-grant-probe')" | tee -a "$out/validation.log" | grep -Fx t
echo 'Uninventoried direct creator grant denied the inventoried API and its attempted transaction rolled back' | tee -a "$out/validation.log"
docker cp deployment/rollout-admin/consumer-observations.candidate.sql "$container:/observations.sql"
docker cp deployment/rollout-admin/provision.sql "$container:/rollout-provision.sql"
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path = attune, pg_temp;
REVOKE EXECUTE ON FUNCTION create_cache_generation_partition(bigint) FROM trial_api_peer;
CREATE ROLE trial_rollout_operator LOGIN;
SELECT format('CREATE ROLE %I NOLOGIN', recorded_rollout_operator_role()) \gexec
BEGIN;
SET LOCAL ROLE installation_owner;
\i /observations.sql
COMMIT;
CREATE TEMP TABLE rollout_provision_input(document jsonb);
WITH roles AS (
    SELECT jsonb_object_agg(rolname,jsonb_build_object('name',rolname,'oid',oid)) AS roster
    FROM pg_roles
), profile AS (
    SELECT jsonb_build_object(
        'version',1, 'operation','configure', 'cache_runtime_profile',true,
        'schema','attune', 'installation',recorded_rollout_installation()->>'uuid',
        'owner',roster->'installation_owner', 'migrator',roster->'offline_migrator',
        'cache_owner',roster->'cache_fixture_owner', 'operator',roster->'trial_rollout_operator',
        'capability',roster->recorded_rollout_operator_role()::text, 'previous_operator',NULL,
        'cache_maintenance',roster->'cache_fixture_maintenance',
        'runtimes',jsonb_build_array(roster->'trial_api',roster->'cohort_api_b',roster->'cache_fixture_maintenance')
    ) AS document
    FROM roles
)
INSERT INTO rollout_provision_input SELECT document FROM profile;
BEGIN;
\i /rollout-provision.sql
COMMIT;
SQL
if pg -h localhost -U cache_fixture_maintenance -d native_trial -c "SELECT attune.bind_recorded_consumer(gen_random_uuid(),gen_random_uuid(),gen_random_uuid(),'cache_fixture_maintenance')" >>"$out/validation.log" 2>&1; then exit 1; fi
rg -F 'permission denied for function bind_recorded_consumer' "$out/validation.log"
echo 'Rollout provisioning accepted the inventoried cache maintenance role' | tee -a "$out/validation.log"

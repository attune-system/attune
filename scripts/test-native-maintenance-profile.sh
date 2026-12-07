#!/usr/bin/env bash
# Owned PostgreSQL and supervisor smoke test for the offline native DDL candidate.
set -euo pipefail
cd "$(dirname "$0")/.."
out=$(mktemp -d "${ATTUNE_NATIVE_PROFILE_EVIDENCE_DIR:-${TMPDIR:-/tmp}}/attune-native-profile-XXXXXX")
echo "Evidence: $out"
container=attune-native-profile-${out##*-}
owned_containers=()
cleanup() {
    local status=$?
    trap - EXIT
    if (("${#owned_containers[@]}")) && ! docker rm -fv "${owned_containers[@]}" >/dev/null; then
        status=1
    fi
    exit "$status"
}
trap cleanup EXIT
database_container_id=$(docker run -d --network none --name "$container" --label attune.validation=native-profile -e POSTGRES_HOST_AUTH_METHOD=trust postgres:18)
owned_containers+=("$database_container_id")
docker cp migrations "$container:/candidate-migrations"
docker cp docker/run-migrations.sh "$container:/run-attune-migrations"
docker cp deployment/rollout-admin/native-maintenance.candidate.sql "$container:/native-maintenance.sql"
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
pg -U postgres -d native_trial <<'SQL' | tee "$out/validation.log"
BEGIN;
SET LOCAL ROLE installation_owner;
SET LOCAL search_path = attune, pg_temp;
\i /native-maintenance.sql
GRANT USAGE ON SCHEMA attune TO trial_supervisor, trial_api;
GRANT SELECT ON native_partition_registry,event,event_default TO trial_supervisor;
GRANT EXECUTE ON FUNCTION native_partition_ensure_day(native_partition_parent,timestamptz,bigint),
  native_partition_expire(native_partition_parent,bigint,timestamptz) TO trial_supervisor;
INSERT INTO event(trigger_ref, created) VALUES ('native.profile.fixture','2000-02-01 12:00:00+00');
INSERT INTO file_evidence_owner(version,artifact,root_read) VALUES (900001,900001,900001);
INSERT INTO file_evidence_pin(owner,kind,source,source_created)
SELECT 900001,'event',id,created FROM event WHERE trigger_ref='native.profile.fixture';
COMMIT;
SQL
pg -h localhost -U trial_supervisor -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path = attune, pg_temp;
DO $test$
DECLARE
 repair RECORD;
 partition_id BIGINT;
BEGIN
 IF session_user <> 'trial_supervisor' OR has_schema_privilege(current_user,'attune','CREATE')
     OR pg_has_role(current_user,'installation_owner','MEMBER') THEN
   RAISE EXCEPTION 'supervisor has excess privileges';
 END IF;
 BEGIN
    PERFORM native_partition_ensure_day_private('event','2000-02-01',100);
    RAISE EXCEPTION 'private function permitted';
 EXCEPTION WHEN insufficient_privilege THEN NULL;
 END;
 IF (SELECT count(*) FROM ONLY event_default WHERE trigger_ref='native.profile.fixture') <> 1 THEN
   RAISE EXCEPTION 'fixture did not enter DEFAULT';
 END IF;
 SELECT * INTO repair FROM native_partition_ensure_day('event','2000-02-01',100);
 IF repair.outcome <> 'deferred_pinned' OR repair.rows_moved <> 0 THEN
    RAISE EXCEPTION 'pinned DEFAULT repair did not return a typed deferral';
 END IF;
 IF (SELECT count(*) FROM ONLY event_default WHERE trigger_ref='native.profile.fixture') <> 1 OR
    EXISTS (SELECT 1 FROM native_partition_registry WHERE parent='event' AND lower_bound='2000-02-01') THEN
    RAISE EXCEPTION 'failed repair did not roll back';
 END IF;
 RAISE NOTICE 'pinned DEFAULT row preserved and private creator denied';
END $test$;
SQL
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path=attune,pg_temp;
UPDATE file_evidence_owner SET metadata_gone=true,object_done=true,staging_done=true WHERE version=900001;
DELETE FROM file_evidence_owner WHERE version=900001;
SQL
pg -h localhost -U trial_supervisor -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path = attune, pg_temp;
DO $test$
DECLARE repair RECORD;
BEGIN
 SELECT * INTO repair FROM native_partition_ensure_day('event','2000-02-01',100);
 IF repair.outcome <> 'applied' OR repair.rows_moved <> 1 OR
      (SELECT count(*) FROM ONLY event_default WHERE trigger_ref='native.profile.fixture') <> 0 OR
      (SELECT count(*) FROM event WHERE trigger_ref='native.profile.fixture') <> 1 THEN
   RAISE EXCEPTION 'repair did not preserve parent-visible data';
 END IF;
 RAISE NOTICE 'DEFAULT row repaired after completed pin cleanup';
END $test$;
SQL
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path=attune,pg_temp;
INSERT INTO file_evidence_owner(version,artifact,root_read) VALUES (900002,900002,900002);
INSERT INTO file_evidence_pin(owner,kind,source,source_created)
SELECT 900002,'event',id,created FROM event WHERE trigger_ref='native.profile.fixture';
SQL
pg -h localhost -U trial_supervisor -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path = attune, pg_temp;
DO $test$
DECLARE partition_id BIGINT;
BEGIN
 SELECT id INTO STRICT partition_id FROM native_partition_registry WHERE parent='event' AND lower_bound='2000-02-01';
 BEGIN
    PERFORM native_partition_expire_private('event',partition_id,'2000-02-02');
    RAISE EXCEPTION 'private expiry function permitted';
 EXCEPTION WHEN insufficient_privilege THEN NULL;
 END;
 IF native_partition_expire('event',partition_id,'2000-02-02') OR
    (SELECT count(*) FROM event WHERE trigger_ref='native.profile.fixture') <> 1 THEN
   RAISE EXCEPTION 'expiry dropped pinned data';
 END IF;
 RAISE NOTICE 'pin prevented leaf expiry';
END $test$;
SQL
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path=attune,pg_temp;
UPDATE file_evidence_owner SET metadata_gone=true,object_done=true,staging_done=true WHERE version=900002;
DELETE FROM file_evidence_owner WHERE version=900002;
SQL
for isolation in 'REPEATABLE READ' 'SERIALIZABLE'; do
pg -h localhost -U trial_supervisor -d native_trial -v isolation="$isolation" <<'SQL' | tee -a "$out/validation.log"
BEGIN ISOLATION LEVEL :isolation;
SET LOCAL search_path = attune, pg_temp;
DO $test$
DECLARE partition_id BIGINT;
BEGIN
 SELECT id INTO STRICT partition_id FROM native_partition_registry WHERE parent='event' AND lower_bound='2000-02-01';
 BEGIN
    PERFORM native_partition_expire('event',partition_id,'2000-02-02');
    RAISE EXCEPTION 'expiry accepted a fixed snapshot';
 EXCEPTION WHEN SQLSTATE '25000' THEN NULL;
 END;
 BEGIN
    PERFORM native_partition_ensure_day('event','2000-02-03',100);
    RAISE EXCEPTION 'repair accepted a fixed snapshot';
 EXCEPTION WHEN SQLSTATE '25000' THEN NULL;
 END;
 IF NOT EXISTS (SELECT 1 FROM event WHERE trigger_ref='native.profile.fixture') OR
    EXISTS (SELECT 1 FROM native_partition_registry WHERE parent='event' AND lower_bound='2000-02-03') THEN
    RAISE EXCEPTION 'fixed-snapshot call changed partition data or registry';
 END IF;
 RAISE NOTICE 'repair and expiry denied under %', current_setting('transaction_isolation');
END $test$;
ROLLBACK;
SQL
done
pg -h localhost -U trial_supervisor -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path = attune, pg_temp;
DO $test$
DECLARE partition_id BIGINT;
BEGIN
 SELECT id INTO STRICT partition_id FROM native_partition_registry WHERE parent='event' AND lower_bound='2000-02-01';
 IF NOT native_partition_expire('event',partition_id,'2000-02-02') THEN
   RAISE EXCEPTION 'expiry after completed pin cleanup failed';
 END IF;
 IF EXISTS (SELECT 1 FROM event WHERE trigger_ref='native.profile.fixture') THEN
   RAISE EXCEPTION 'expired fixture row is still visible';
 END IF;
 RAISE NOTICE 'expiry after completed pin cleanup passed';
END $test$;
SQL
if pg -h localhost -U trial_api -d native_trial -c "SELECT attune.native_partition_ensure_day('event','2000-02-01',100)" >>"$out/validation.log" 2>&1; then exit 1; fi
grep -F 'permission denied for function native_partition_ensure_day' "$out/validation.log"

pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
SET search_path=attune,pg_temp;
GRANT SELECT ON platform_catalog_state,file_evidence_pin,
   audit_event,audit_event_default,execution_history,execution_history_default,worker_history TO trial_supervisor;
GRANT SELECT, INSERT ON runtime_retention_target_config TO trial_supervisor;
GRANT SELECT, INSERT, UPDATE ON runtime_retention_config,native_maintenance_schedule,supervisor_run TO trial_supervisor;
GRANT SELECT, UPDATE ON native_partition_reconcile_state,native_partition_reconcile_cursor,native_summary_state TO trial_supervisor;
GRANT SELECT, DELETE ON native_summary_invalidation TO trial_supervisor;
GRANT SELECT, INSERT, UPDATE, DELETE ON native_summary_hour TO trial_supervisor;
GRANT SELECT, INSERT, DELETE ON event_volume_hourly_summary,execution_creation_hourly_summary,execution_status_hourly_summary,worker_status_hourly_summary TO trial_supervisor;
GRANT INSERT ON audit_event TO trial_supervisor;
GRANT USAGE ON SEQUENCE audit_event_id_seq TO trial_supervisor;
UPDATE runtime_retention_config SET enabled=false, cache_retention='{"enabled":false}',
    native_maintenance='{"enabled":true,"partition_lookahead_days":9}' WHERE id;
SQL
service="$container-supervisor"
service_image=${ATTUNE_NATIVE_PROFILE_SUPERVISOR_IMAGE:-ghcr.io/attune-system/attune/supervisor@sha256:8784c9ea9b3578b305163877b1823428538150671ee9476d6b4f9ef0d510496c}
service_container_id=$(docker create --name "$service" --network "container:$container" -e ATTUNE_CONFIG=/tmp/native-test.yaml "$service_image")
owned_containers=("$service_container_id" "${owned_containers[@]}")
cat >"$out/supervisor-config.yaml" <<'YAML'
environment: native-profile-fixture
database:
  url: postgresql://trial_supervisor@127.0.0.1:5432/native_trial
  schema: attune
  min_connections: 1
  max_connections: 5
message_queue: null
security:
  enable_auth: false
maintenance:
  enabled: false
artifacts_dir: /tmp
storage:
  provider: filesystem
  root: /tmp/attune-native-fixture-blobs
YAML
docker cp "$out/supervisor-config.yaml" "$service:/tmp/native-test.yaml"
docker start "$service" >/dev/null
observed=false
for i in $(seq 1 45); do
 if [ "$(pg -At -U postgres -d native_trial -c "SELECT EXISTS (SELECT 1 FROM attune.native_partition_registry WHERE parent='event' AND lower_bound = date_trunc('day',clock_timestamp(),'UTC') + interval '9 days') AND (SELECT count(*)=2 FROM attune.native_maintenance_schedule WHERE job IN ('partition','summary') AND last_success IS NOT NULL)")" = t ]; then
  observed=true
  break
 fi
 if [ "$(docker inspect --format '{{.State.Running}}' "$service")" != true ]; then break; fi
 sleep 1
done
docker logs "$service" >"$out/supervisor.log" 2>&1
test "$observed" = true
docker stop --timeout 20 "$service" >/dev/null
docker logs "$service" >"$out/supervisor.log" 2>&1
pg -At -U postgres -d native_trial -c 'SELECT bool_and(clean_shutdown) FROM attune.supervisor_run' | tee -a "$out/validation.log" | grep -Fx t
echo 'Published supervisor created future partitions through its normal loop and shut down cleanly' | tee -a "$out/validation.log"

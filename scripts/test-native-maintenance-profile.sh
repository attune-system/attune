#!/usr/bin/env bash
# Managed bootstrap and scoped supervisor smoke test on owned PostgreSQL.
set -euo pipefail
cd "$(dirname "$0")/.."
python3 -c 'import psycopg'
out=$(mktemp -d "${ATTUNE_NATIVE_PROFILE_EVIDENCE_DIR:-${TMPDIR:-/tmp}}/attune-native-profile-XXXXXX")
private=$(mktemp -d "${TMPDIR:-/tmp}/attune-native-profile-inputs-XXXXXX")
echo "Evidence: $out"
container=attune-native-profile-${out##*-}
owned_containers=()
cleanup() {
    local status=$?
    trap - EXIT
    if (("${#owned_containers[@]}")) && ! docker rm -fv "${owned_containers[@]}" >/dev/null; then
        status=1
    fi
    rm -rf "$private"
    exit "$status"
}
trap cleanup EXIT
openssl req -x509 -newkey rsa:2048 -nodes -days 1 -subj '/CN=attune-native-fixture' \
    -addext 'subjectAltName=IP:127.0.0.1' -keyout "$private/server.key" -out "$private/server.crt" 2>"$out/openssl.log"
database_container_id=$(docker run -d --publish 127.0.0.1::5432 --name "$container" \
    --tmpfs /var/lib/postgresql/data -e PGDATA=/var/lib/postgresql/data \
    --label attune.validation=native-profile -e POSTGRES_PASSWORD=native-profile-fixture \
    "${ATTUNE_NATIVE_PROFILE_POSTGRES_IMAGE:-postgres:18}")
owned_containers+=("$database_container_id")
docker cp migrations "$container:/attune-migrations"
docker cp docker/run-migrations.sh "$container:/run-attune-migrations"
pg() { docker exec -i "$container" psql -X -v ON_ERROR_STOP=1 "$@"; }
runtime_pg() { docker exec -i -e PGPASSWORD=native-profile-fixture "$container" psql -X -v ON_ERROR_STOP=1 -h 127.0.0.1 -d native_trial "$@"; }
for i in $(seq 1 45); do docker exec "$container" pg_isready -h 127.0.0.1 -U postgres >/dev/null 2>&1 && break; sleep 1; done
docker cp "$private/server.key" "$container:/tmp/native-profile.key"
docker cp "$private/server.crt" "$container:/tmp/native-profile.crt"
docker exec -u root "$container" chown postgres /tmp/native-profile.key /tmp/native-profile.crt
pg -U postgres <<'SQL'
ALTER SYSTEM SET ssl = on;
ALTER SYSTEM SET ssl_cert_file = '/tmp/native-profile.crt';
ALTER SYSTEM SET ssl_key_file = '/tmp/native-profile.key';
SELECT pg_reload_conf();
CREATE ROLE trial_creator LOGIN CREATEDB CREATEROLE;
SQL
pg -U postgres <<'SQL'
SET SESSION AUTHORIZATION trial_creator;
SET createrole_self_grant = '';
CREATE ROLE installation_owner NOLOGIN;
CREATE ROLE offline_migrator LOGIN PASSWORD 'native-profile-fixture';
GRANT installation_owner TO offline_migrator WITH INHERIT FALSE, SET TRUE;
CREATE ROLE trial_supervisor LOGIN PASSWORD 'native-profile-fixture';
CREATE ROLE trial_api LOGIN PASSWORD 'native-profile-fixture';
CREATE ROLE trial_cache_owner NOLOGIN;
CREATE ROLE trial_operator LOGIN;
CREATE ROLE trial_readiness LOGIN;
GRANT installation_owner TO CURRENT_USER WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
CREATE DATABASE native_trial OWNER installation_owner;
REVOKE installation_owner FROM CURRENT_USER GRANTED BY CURRENT_USER;
ALTER ROLE offline_migrator IN DATABASE native_trial SET role = 'installation_owner';
SQL
pg -U postgres -d native_trial <<'SQL'
CREATE EXTENSION pgcrypto;
CREATE EXTENSION "uuid-ossp";
SQL
docker exec "$container" env DB_HOST=127.0.0.1 DB_USER=offline_migrator DB_NAME=native_trial DB_PASSWORD=native-profile-fixture MIGRATIONS_DIR=/attune-migrations STANDARD_INDEX_SEEDER=/usr/bin/true bash /run-attune-migrations >"$out/migrations.log" 2>&1
pg -U postgres -d native_trial <<'SQL'
SELECT attune.recorded_rollout_operator_role() AS capability \gset
SET SESSION AUTHORIZATION trial_creator;
SET createrole_self_grant = '';
CREATE ROLE :"capability" NOLOGIN;
GRANT :"capability" TO trial_operator WITH ADMIN FALSE, INHERIT FALSE, SET FALSE;
SQL
port=$(docker port "$container" 5432/tcp)
(
    umask 077
    pg -At -U postgres -d native_trial <<'SQL' >"$private/roles.json"
WITH roles AS (
    SELECT rolname, jsonb_build_object('name',rolname,'oid',oid::bigint) AS identity FROM pg_roles
)
SELECT jsonb_build_object(
    'version',1,'operation','configure','schema','attune',
    'installation',attune.recorded_rollout_installation()->>'uuid',
    'capability',(SELECT identity FROM roles WHERE rolname=attune.recorded_rollout_operator_role()),
    'owner',(SELECT identity FROM roles WHERE rolname='installation_owner'),
    'migrator',(SELECT identity FROM roles WHERE rolname='offline_migrator'),
    'operator',(SELECT identity FROM roles WHERE rolname='trial_operator'),
    'cache_owner',(SELECT identity FROM roles WHERE rolname='trial_cache_owner'),
    'role_creator',(SELECT identity FROM roles WHERE rolname='trial_creator'),
    'readiness',(SELECT identity FROM roles WHERE rolname='trial_readiness'),
    'supervisor',(SELECT identity FROM roles WHERE rolname='trial_supervisor'),
    'previous_operator',NULL,
    'runtimes',(SELECT jsonb_agg(identity) FROM roles WHERE rolname IN ('trial_api','trial_readiness','trial_supervisor'))
);
SQL
    python3 - "$private" "$port" <<'PY'
import json
from pathlib import Path
import sys
from urllib.parse import urlencode

inputs = Path(sys.argv[1])
query = urlencode({"sslmode": "verify-full", "sslrootcert": str(inputs / "server.crt")})
url = f"postgresql://offline_migrator:native-profile-fixture@{sys.argv[2]}/native_trial?{query}"
(inputs / "database.json").write_text(json.dumps({"database_url": url}))
roles = json.loads((inputs / "roles.json").read_text())
roles["supervisor"] = roles["readiness"]
(inputs / "conflicting-roles.json").write_text(json.dumps(roles))
PY
)
if python3 scripts/provision-rollout-admin.py --managed-postgresql \
    --credentials "$private/database.json" --inventory "$private/conflicting-roles.json" >"$out/conflicting-roles.log" 2>&1; then
    echo 'Bootstrap accepted a supervisor sharing the readiness login' >&2
    exit 1
fi
python3 scripts/provision-rollout-admin.py --managed-postgresql \
    --credentials "$private/database.json" --inventory "$private/roles.json" | tee "$out/validation.log"
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
BEGIN;
SET LOCAL ROLE installation_owner;
SET LOCAL search_path = attune, pg_temp;
GRANT USAGE ON SCHEMA attune TO trial_supervisor, trial_api;
GRANT SELECT ON native_partition_registry,event,event_default TO trial_supervisor;
INSERT INTO event(trigger_ref, created) VALUES ('native.profile.fixture','2000-02-01 12:00:00+00');
INSERT INTO file_evidence_owner(version,artifact,root_read) VALUES (900001,900001,900001);
INSERT INTO file_evidence_pin(owner,kind,source,source_created)
SELECT 900001,'event',id,created FROM event WHERE trigger_ref='native.profile.fixture';
COMMIT;
SQL
runtime_pg -U trial_supervisor <<'SQL' | tee -a "$out/validation.log"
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
runtime_pg -U trial_supervisor <<'SQL' | tee -a "$out/validation.log"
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
runtime_pg -U trial_supervisor <<'SQL' | tee -a "$out/validation.log"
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
INSERT INTO native_summary_hour VALUES ('event_volume','2000-02-01 12:00:00+00',now());
INSERT INTO event_volume_hourly_summary VALUES ('2000-02-01 12:00:00+00','native.profile.fixture',1);
GRANT SELECT ON native_summary_hour,event_volume_hourly_summary TO trial_supervisor;
UPDATE file_evidence_owner SET metadata_gone=true,object_done=true,staging_done=true WHERE version=900002;
DELETE FROM file_evidence_owner WHERE version=900002;
SQL
for isolation in 'REPEATABLE READ' 'SERIALIZABLE'; do
runtime_pg -U trial_supervisor -v isolation="$isolation" <<'SQL' | tee -a "$out/validation.log"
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
runtime_pg -U trial_supervisor <<'SQL' | tee -a "$out/validation.log"
SET search_path = attune, pg_temp;
DO $test$
DECLARE partition_id BIGINT;
BEGIN
 SELECT id INTO STRICT partition_id FROM native_partition_registry WHERE parent='event' AND lower_bound='2000-02-01';
 BEGIN
    PERFORM native_partition_expire('event',partition_id,NULL);
    RAISE EXCEPTION 'expiry accepted a missing cutoff';
 EXCEPTION WHEN invalid_parameter_value THEN NULL;
 END;
 IF native_partition_expire('event',partition_id,'2000-02-01') THEN
   RAISE EXCEPTION 'expiry dropped a leaf newer than the cutoff';
 END IF;
 IF NOT native_partition_expire('event',partition_id,'2000-02-02') THEN
   RAISE EXCEPTION 'expiry after completed pin cleanup failed';
 END IF;
 IF EXISTS (SELECT 1 FROM event WHERE trigger_ref='native.profile.fixture')
    OR EXISTS (SELECT 1 FROM native_summary_hour WHERE kind='event_volume' AND bucket='2000-02-01 12:00:00+00')
    OR EXISTS (SELECT 1 FROM event_volume_hourly_summary WHERE trigger_ref='native.profile.fixture') THEN
   RAISE EXCEPTION 'expired fixture rows or summaries are still visible';
 END IF;
 RAISE NOTICE 'expiry after completed pin cleanup passed';
END $test$;
SQL
if runtime_pg -U trial_api -c "SELECT attune.native_partition_ensure_day('event','2000-02-01',100)" >"$out/api-denial.log" 2>&1; then exit 1; fi
grep -F 'permission denied for function native_partition_ensure_day' "$out/api-denial.log"
if runtime_pg -U trial_api -c "SELECT attune.native_partition_expire('event',1,'2000-02-01')" >>"$out/api-denial.log" 2>&1; then exit 1; fi
grep -F 'permission denied for function native_partition_expire' "$out/api-denial.log"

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
GRANT INSERT, DELETE ON audit_event TO trial_supervisor;
GRANT USAGE ON SEQUENCE audit_event_id_seq TO trial_supervisor;
-- Runtime retention also reclaims unused configuration sources.
GRANT SELECT, UPDATE, DELETE ON work_queue_item_configuration_input TO trial_supervisor;
GRANT SELECT, DELETE ON sensor_generation_schema_binding,managed_sensor_generation,
    managed_sensor_metadata_revision,component_configuration_revision,execution_secret_value TO trial_supervisor;
GRANT SELECT ON work_queue_item,runtime_input_queue_configuration_reference,runtime_accepted_batch_item,
    sensor_workload_assignment,sensor_log_generation_binding,runtime_secret_origin_reference,sensor_rule_config_delivery,
    managed_sensor_metadata_current,component_configuration_current,component_configuration_layers,
    runtime_input_configuration_reference TO trial_supervisor;
SELECT outcome FROM native_partition_ensure_day('audit_event','2000-02-01',100);
UPDATE runtime_retention_target_config SET max_age_seconds =
    CASE WHEN target = 'audit_events' THEN 604800 ELSE NULL END;
UPDATE runtime_retention_config SET enabled=true, cache_retention='{"enabled":false}',
    native_maintenance='{"enabled":true,"partition_lookahead_days":9,
        "operation_timeout_milliseconds":5000,"max_partition_cycle_milliseconds":30000}' WHERE id;
SQL
service="$container-supervisor"
service_image=${ATTUNE_NATIVE_PROFILE_SUPERVISOR_IMAGE:-ghcr.io/attune-system/attune/supervisor@sha256:677d156f1c2bb10f8053da2a02bd6981e43f3f3e808ed126e9f223f0e62ab027}
service_container_id=$(docker create --name "$service" --network "container:$container" -e ATTUNE_CONFIG=/tmp/native-test.yaml "$service_image")
owned_containers=("$service_container_id" "${owned_containers[@]}")
cat >"$out/supervisor-config.yaml" <<'YAML'
environment: native-profile-fixture
database:
  url: postgresql://trial_supervisor:native-profile-fixture@127.0.0.1:5432/native_trial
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
for i in $(seq 1 60); do
 if [ "$(pg -At -U postgres -d native_trial <<'SQL'
SELECT EXISTS (
    SELECT 1 FROM attune.native_partition_registry WHERE parent='event'
    AND lower_bound=date_trunc('day',clock_timestamp(),'UTC')+interval '9 days'
) AND to_regclass('attune.audit_event_p20000201') IS NULL
AND EXISTS (
    SELECT 1 FROM attune.audit_event WHERE event_type='maintenance.retention.target_completed'
    AND resource_ref='audit_events' AND (details->>'partitions_dropped')::bigint > 0
) AND (
    SELECT count(*)=3 FROM attune.native_maintenance_schedule
    WHERE job IN ('partition','retention','summary') AND last_success IS NOT NULL
);
SQL
)" = t ]; then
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
echo 'Published supervisor created and retired partitions through its normal loop and shut down cleanly' | tee -a "$out/validation.log"

# Model an installation bootstrapped before the partition entrypoints shipped.
# Restore the invoker functions and retain the transport and all live leaves.
pg -U postgres -d native_trial <<'SQL' | tee -a "$out/validation.log"
BEGIN;
SET LOCAL ROLE installation_owner;
SET LOCAL search_path TO attune, pg_temp;
DROP FUNCTION native_partition_ensure_day(native_partition_parent,timestamptz,bigint);
DROP FUNCTION native_partition_expire(native_partition_parent,bigint,timestamptz);
ALTER FUNCTION native_partition_ensure_day_private(native_partition_parent,timestamptz,bigint)
    RENAME TO native_partition_ensure_day;
ALTER FUNCTION native_partition_expire_private(native_partition_parent,bigint,timestamptz)
    RENAME TO native_partition_expire;
GRANT EXECUTE ON FUNCTION native_partition_ensure_day(native_partition_parent,timestamptz,bigint),
    native_partition_expire(native_partition_parent,bigint,timestamptz) TO PUBLIC;
COMMIT;
SQL
python3 scripts/provision-rollout-admin.py --managed-native-maintenance \
    --credentials "$private/database.json" --inventory "$private/roles.json" | tee -a "$out/validation.log"
runtime_pg -At -U trial_supervisor -c \
    "SELECT outcome FROM attune.native_partition_ensure_day('event','2000-02-03',100)" | grep -Fx applied

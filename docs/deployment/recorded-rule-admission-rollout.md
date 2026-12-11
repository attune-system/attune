# Recorded rule admission on Helm

This is an opt-in deployment procedure for an existing PostgreSQL installation.
The database ownership transition and observation transport run offline. The
candidate observation SQL remains outside the migration ledger. The Helm
profile starts the exact processes chosen by the operator. The executor admits
matching pack-managed rules only when those processes have published current
evidence for the active rollout.

For a fresh Cloud SQL or other managed PostgreSQL database, use the
[managed PostgreSQL bootstrap](managed-postgresql-bootstrap.md).

## Plan and inventory

Use a restore of the target database and equivalent storage, broker and
Kubernetes settings to rehearse these steps. Save a recoverable backup and the
previous Helm values and workload placement. Keep the counter rules disabled
while changing the cohort. Block new admission, drain work and log delivery,
then stop all database clients, including supervisors, sensors, and maintenance
Jobs. Disable any automation that would recreate those clients while the
operator is working. Hold an external change lock over the application
database, catalog, credentials and Helm release throughout the cutover.

For a logical backup, restore into a new disposable database in three ordered
`pg_restore` invocations using `--section=pre-data`, `--section=data`, and
`--section=post-data`. Wait for the data phase to finish before loading indexes,
constraints, and triggers in the final phase. A single parallel restore can
install a parent trigger while a child partition is still loading. Keep the
archive until the restore and the custody checks have passed.

1. Capture `deployment/rollout-admin/inventory.sql` from a direct DBA
   connection. Match the target database, schema, installation UUID and role
   names and OIDs to DBA custody. Check the migration runner claim and compare
   the complete existing history to the source of the deployed migration
   image. Identify objects and grants outside the target schema as well.
2. Provision a certificate-verified TLS endpoint for the DBA and the offline
   operator. The provisioning driver and rollout CLI enforce `sslmode=verify-full`. Rehearse runtime clients
   with their final database network and TLS configuration as well.
3. Inventory the exact application DML, function, sequence and lock grants for
   each service, including triggers, object/log transport, cache and retention.
   Apply those grants directly to the corresponding logins. An observation
   login cannot have roles or members. Runtime credentials must lack schema
   CREATE and owner membership. Keep the rollout/binding/observation tables,
   runner claim and history outside runtime DML. The managed-queue acceptance
   fixture's broad table grants are for its disposable test database.
4. Resolve cache and native maintenance before approving production use.
   Both target counter namespaces have an active live backing. Ordinary DML
   can service existing live cache generations, subject to validation. Creating
   backing partitions, publishing snapshots, reclaiming generations, refreshing
   cache statistics and maintaining native partitions require DDL privileges. An ordinary reporting
   API login cannot perform the existing owner-only cache creator path.
   Preserve and test the live cache backings for these sensors. Exercise the
   actual supervisor retention configuration. Both native and cache retention
   were enabled in revision 51, so production needs a maintenance design that
   preserves them under the new ownership. See the [native maintenance candidate](../../deployment/rollout-admin/runtime-grants.md#recorded-rollout-with-native-maintenance)
   for its current scope. The [cache role profile](../../deployment/rollout-admin/cache-runtime-profile.md)
   explains the two-API creator roster and the non-reporting maintenance login.
   Rehearse the optional in-place cache ownership transfer for the existing
   `cache_entry` parent and every generation leaf. Capture their exact OIDs,
   bounds and usage before and after, and preserve all cache generation rows.
   The cache grant supplement checks the resulting ownership before granting access.

Inventory the exact current replica counts and placement. Retain the existing
object storage and PVC posture, Bubblewrap node selector, pod and container
security settings, and ingress/TLS configuration. Use `executor.nodeSelector`
for the approved executor placement and `sensorWorkers[].apiUrl` for the
existing sensor HTTPS ingress. For Bubblewrap pools retain
`ATTUNE_WORKLOAD_SANDBOX=bubblewrap` and use `bubblewrapProfiles.appArmor`
and `bubblewrapProfiles.seccomp` for the node-local profiles. The chart renders
private pod users and the unmasked proc mount for this configuration. Compare
the rendered pods against the deployed workloads because manual Deployment
patches do not carry over to StatefulSets. Check the executable paths selected by
the restored runtime versions. Revision 51 mounts a `node22` compatibility
launcher in the sensor Pod, and the worker runtime image only provides `node`.
Include that launcher in the approved sensor runtime image or preserve its mount
in the new Pod specification before resuming the sensors.

## Move ownership once

Before transferring ownership, apply the forward migration
`20261206000001_recorded_rollout_docker_ledger.sql` through the **original**
runner built from the candidate source, while the existing migration
credentials still work. In the Docker installation, use the Docker migration
runner. It verifies the already applied files and appends the new row. The new
function presents the original runner's checksums to the offline operator.
Keep the original ledger and claim. Use an offline CLI built from the same
source as the applied ledger.

From DBA custody, create a dedicated, unused NOLOGIN owner with no role
relationships. Separately prepare an offline migrator, an offline rollout
login, the installation-specific NOLOGIN rollout capability, and distinct
ordinary logins for all application processes. Use the private input and
verified-TLS conventions in the [offline provisioning guide](../../deployment/rollout-admin/README.md).
Create the following owner-0600 inventory with externally verified values.

```json
{
  "version": 1,
  "database": "attune",
  "database_oid": 10001,
  "installation": "00000000-0000-0000-0000-000000000001",
  "schema": "attune",
  "schema_oid": 10002,
  "legacy": {"name": "attune", "oid": 10003},
  "owner": {"name": "attune_installation_owner", "oid": 10004}
}
```

Run the one-shot cutover only after every other connection to the target is
closed and the target is fenced against reconnects.

```sh
python3 scripts/provision-rollout-admin.py --transfer-installation-ownership \
  --dba-credentials /private/dba.json --inventory /private/ownership.json
```

The driver verifies both the original and final ledger in one transaction. It
transfers the target database, installation schema, supported schema-local
objects and runner claim to the NOLOGIN owner, revokes PUBLIC and legacy
CONNECT to the target, and installs the observation transport as that owner.
For a cache-enabled cutover, add `cache_owner` to the ownership inventory as
the exact `{name, oid}` of a separate unused NOLOGIN role. The same transaction
transfers the cache parent and attached leaves in place and installs the cache
creation candidate. Apply the separate cache grant profile before serving
traffic. Keep the supervisor native DDL profile and its invoker grants under
the same offline change window.

Other databases and the legacy login's cluster-wide status are outside that
transaction. This matters if the legacy role owns a previous Attune database.
If the driver reports failure or the connection drops during commit, inspect
the exact ledger, object owners, ACLs, and transport before doing further work.
Current ownership and transport checks deliberately reject a second transfer.

Grant CONNECT explicitly to the approved clients, including the offline
migrator, rollout login, reporters, sensor, supervisor, and required
monitoring or backup roles. Grant the migrator direct SET-only access to the
installation owner. Configure that login to assume the owner on every connection
to the target database using `ALTER ROLE migrator IN DATABASE target SET role =
'installation_owner'`, substituting the inventoried names. The migration runners
inherit that database-scoped setting when they connect. Before the next schema
change, verify that `session_user` is the migrator and `current_user` is the
installation owner over the same connection path the runner will use. Keep
using the original migration runner and ledger.
Run the existing rollout provisioning driver in configure mode and verify
the result through `attune-rollout-admin verify-provisioning`. Keep the DBA,
migrator, capability and operator credentials out of application Pods.

## Stage, bind and start the cohort

1. Choose a new rollout generation UUID. Use the current compatible platform
   catalog epoch/revision and an immutable digest describing the exact deployed
   service image set. Assign distinct instance and boot UUIDs to every API,
   executor, notifier and direct action worker process. The fixed masks are
   API `15`, executor `65`, notifier `16` and worker `40`. The two API
   members need separate entries, logins and Secrets. The sensor and supervisor
   need separate database credentials and have no observation membership.
2. Use the offline CLI to stage the operator's membership manifest and retain
   the receipt in private custody. The receipt expires 15 minutes after staging.
   If it expires while the cohort is quiesced, confirm the active predecessor
   is still the intended one, then stage the same manifest with a new receipt
   path before activating. In a direct DBA transaction bind each
   staged `(generation, instance, boot, login)` with
   `bind_recorded_consumer(uuid, uuid, uuid, name)`. Confirm the exact role OID
   before binding. Grant each bound login schema USAGE and EXECUTE on
   `report_recorded_consumer(jsonb, uuid, uuid, uuid, integer, bigint, boolean)`.
   Grant EXECUTE on `current_recorded_consumer_evidence(uuid)` to the API and
   executor logins. These grants cover publication and evidence reads. The DBA
   performs binding and the offline operator controls staging and activation.
3. Create a separate immutable runtime Secret for every process slot. Supply
   `database-url` with its dedicated runtime DSN. For a reporter also supply
   `identity.json` with exactly `snapshot`, `instance` and `boot` from
   the staged manifest. Kubernetes Secret references are the only identifiers
   placed in values. Keep the non-database shared runtime settings in their
   own Secret. The chart copies each reporting identity into a private regular
   mode-0600 file as the final service UID. PostgreSQL binds the process-local
   claim on first use.
4. With the original Deployments stopped, apply the profile first with
   `recordedAdmission.quiesced=true`. Wait for the old Pods to disappear.
   Confirm the paused StatefulSets have the correct Secrets, selectors,
   sandbox settings, and placement. Prepare the PostgreSQL CA Secret and a
   separate readiness login with schema USAGE, database CONNECT, and EXECUTE
   on `current_recorded_consumer_evidence(uuid)`. Supply the login through the
   chart's readiness Secret. Activate the staged receipt, then apply the
   same cohort with its generation UUID and `quiesced=false`.
   Database migrations and ownership stay offline. The chart verifies core
   publication with the authorized registrar and requires current evidence
   for every member. Use forward recovery after the ownership transition.
5. Confirm every expected process has published current evidence through
   the real transport. Include the two APIs, the action worker's live
   registration, and the executor's actual boot. HTTP health alone cannot
   prove membership. Confirm sensor and supervisor operation separately. Only
   then enable the two `count_and_log` rules for a bounded window and restore
   their original disabled state afterward. For each pack, observe at least
   two increasing counter values and correlate each event's ID to its rule's
   enforcement and a completed `read_counter`. Check the completed execution's
   recorded admission and result against the source payload. Informational
   sensor log finalization messages do not substitute for this evidence.

## Replace a process and recover

Treat a process restart as a lost boot, including liveness restarts, eviction,
or StatefulSet replacement. The replacement cannot reclaim a previously
claimed boot even if Kubernetes still presents the old Secret. A missing
observation disables new managed admissions after withdrawal or expiry.
An old pending event may never acquire an enforcement, so verify with newly
emitted events when service returns.

Quiesce the entire coordinated cohort, drain and join the Pods, and keep the
counter rules disabled. Confirm zero Pods before changing Secrets or starting
a replacement. Stage a new generation with fresh boot IDs and dedicated
reporter logins for **every** expected reporter. Bind the logins, create new
immutable Secrets and confirm the exact Helm slot mapping. Activate the new
receipt using the current active pointer as its predecessor, then resume and
verify fresh evidence for all members. Retire old credentials and Secrets only
after observing the replacement and confirming no remaining references or
sessions. Never copy a previous boot claim or force-delete a potentially
running reporter.

After ownership transfer, a rollback to the shared-owner chart will try to
restore a retired database credential. Recover with the separated role profile
and a compatible image set, fresh generation and fresh boots. If that fails,
keep admission quiesced and use the approved restore or compensating ownership
procedure. A Helm rollback cannot reverse PostgreSQL changes or pack
publication. Restoring or reverting live ownership is a separate DBA action.

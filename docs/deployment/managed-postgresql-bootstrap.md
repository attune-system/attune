# Bootstrap recorded admission on managed PostgreSQL

Use this procedure for a fresh Attune installation on PostgreSQL 16 or later.
The role creator provisions the database and cluster roles. The offline
migrator runs Attune's migrations and configures recorded admission as the
installation owner. The offline rollout operator stages and activates
generations. Each runtime process uses a separate database login and each
reporter uses a new login for each boot.

The managed provisioner installs two native partition entrypoints for the
inventoried supervisor login. They create, repair, and retire daily partitions
for `event`, `execution_history`, and `audit_event` as the NOLOGIN installation
owner. The supervisor keeps its scoped login and its ordinary maintenance grants.

Keep cache-dependent workloads disabled in this pre-production profile.
The first live cache write and snapshot generation creation need DDL that the
scoped API login cannot perform, even when recorded readiness passes.
On a fresh database, set
`ATTUNE__CACHE_RETENTION__ENABLED=false` in the supervisor's environment before
it seeds retention settings. If those settings already exist, update the
persisted `cache_retention.enabled` value using `GET` and `PUT` on
`/api/v1/retention-config`. The
[runtime DDL inventory](../../deployment/rollout-admin/runtime-grants.md)
describes the separate native maintenance and cache ownership requirements.

Cloud SQL's built-in PostgreSQL administrator can create databases and roles
through its `CREATEDB` and `CREATEROLE` attributes. Use a login with those
attributes and `NOSUPERUSER` as the provider role creator for setup, then use
the scoped migrator for the Attune tooling. A superuser is outside this
procedure's supported authority model. See
[Cloud SQL roles](https://docs.cloud.google.com/sql/docs/postgres/users).

## Establish verified connections

Use a PostgreSQL endpoint whose DNS name matches the server certificate.
For direct Cloud SQL connections, choose a CA mode and endpoint with a DNS name
that the certificate covers. Cloud SQL documents which networking and CA modes
support hostname verification. Use the matching CA chain with
`sslmode=verify-full` on every connection and provide its absolute path with
`sslrootcert`. A private IP or a DNS alias alone does not establish certificate
identity. See [Cloud SQL server identity verification](https://docs.cloud.google.com/sql/docs/postgres/configure-ssl-instance#server-identity-verification).

Use a DBA-managed environment with Python, psycopg 3 and the matching Attune
source. The bootstrap driver accepts a regular, owner-only mode-0600 JSON
file containing just `database_url`. The URL uses the migrator's credentials
and includes `sslmode=verify-full&sslrootcert=/private/postgres-ca.pem`. The
driver disables GSS negotiation so libpq verifies TLS. Keep the administrator,
migrator, and operator credentials outside the runtime namespace.

The provider role creator is a standing owner-equivalent trust anchor for this
procedure. PostgreSQL's implicit `ADMIN` grant lets it administer the owner and
migrator that it creates, including granting itself `SET` or resetting the
migrator's authentication. The runtime and offline roles remain narrowly
scoped for ordinary use, but they do not isolate this installation from the
provider creator. Keep that credential under the same controls as an
installation-owner credential.

## Create the database and migrate

1. As a `LOGIN CREATEDB CREATEROLE NOSUPERUSER` provider role creator,
   provision a dedicated NOLOGIN database and
   schema owner, a migrator login, an offline rollout login, a readiness
   reader, and distinct service logins. Use the secret manager for passwords.
   Create every Attune role with
   `NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`. Reserve
   another unused NOLOGIN role as the cache owner for the inventory. In every
   creator session, clear `createrole_self_grant` before creating any role and
   confirm the effective value is empty. This prevents an additional automatic
   `SET` or `INHERIT` membership. It does not remove the creator's implicit
   `ADMIN` authority.

   ```sql
   SET createrole_self_grant = '';
   SELECT current_setting('createrole_self_grant') = '' AS self_grant_disabled;
   ```
2. Create the target database owned by the installation owner. Reconnect to
   that database, SET the installation-owner role, and create the `attune`
   schema. Reset to the provider role creator before removing its temporary
   SET membership. Install
   `uuid-ossp` and `pgcrypto` in `public` using the provider's extension
   permissions. Revoke PUBLIC database CONNECT and grant CONNECT to the
   intended logins. Keep schema CREATE with the installation owner. Grant the
   migrator one direct SET-only membership and configure its database-scoped
   startup role.

   ```sql
   GRANT attune_install_owner TO CURRENT_USER
       WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
   CREATE DATABASE attune OWNER attune_install_owner;
   \connect attune
   SET ROLE attune_install_owner;
   CREATE SCHEMA attune AUTHORIZATION attune_install_owner;
   RESET ROLE;
   REVOKE attune_install_owner FROM CURRENT_USER GRANTED BY CURRENT_USER;
   GRANT attune_install_owner TO attune_migrator
       WITH ADMIN FALSE, INHERIT FALSE, SET TRUE;
   ALTER ROLE attune_migrator IN DATABASE attune SET role TO attune_install_owner;
   ```

3. Run the published `attune-api --migrate` command for the exact release as
   the migrator. In the API container the executable is
   `/usr/local/bin/attune-service --migrate`. Set
   `ATTUNE__DATABASE__URL` from a private secret and make the CA file readable
   at the path in the URL. The command records the SQLx migration ledger and
   reconciles the platform catalog. Before running it, use the same DSN to
   confirm that `session_user` is the migrator and `current_user` is the
   installation owner.
4. As the owner, read `SELECT attune.recorded_rollout_installation()`. Inventory
   the exact installation UUID and capability role name. Have the provider
   role creator create that exact NOLOGIN capability and grant it to the
   rollout login with `ADMIN FALSE, INHERIT FALSE, SET FALSE`. PostgreSQL gives
   the creator an ADMIN-only membership in each role it creates, including the
   offline rollout login and reporter logins. Treat the creator as a standing
   trusted credential administrator for both classes of login. It can reset
   the offline rollout login and exercise receipt and activation authority
   without the separately held operator password. The operator boundary is
   therefore not independent of the creator. It can also change reporter
   authentication. Someone with that authority and a staged identity can
   authenticate as the reporter and claim an unused boot. Keep creator
   credentials and staged identities in separate offline custody, hold the
   deployment change lock through activation, and grant the creator neither
   SET nor INHERIT on the operator, capability, or reporter logins.
   [PostgreSQL role attributes](https://www.postgresql.org/docs/16/role-attributes.html)
5. Prepare the mode-0600 inventory using the
   [offline provisioning inventory](../../deployment/rollout-admin/README.md#dba-ownership-and-configurerotation)
   with `operation: configure` and `previous_operator: null`. Add
   `role_creator` and `readiness` as exact `{"name":"ROLE","oid":12345}`
   objects. Add `supervisor` as another exact name and OID. Include both logins
   in `runtimes`. Keep the readiness login free of application data grants
   and use a dedicated non-reporting login for the supervisor. The capability
   membership must exist before this command runs. The driver verifies that the owner, migrator,
   operator, capability, and every runtime retain only the documented
   memberships. This rejects a creator session that added automatic `SET` or
   `INHERIT`, a temporary owner grant that was not removed, or any extra
   administrator.

   ```sh
   python3 scripts/provision-rollout-admin.py --managed-postgresql \
     --credentials /private/migrator.json --inventory /private/roles.json
   ```

   This transaction verifies the owner and entire migration history, installs
   the observation transport, configures the offline operator, grants the
   readiness reader access to the aggregate evidence function, and installs
   native partition maintenance for the inventoried supervisor. It rejects
   a pre-existing transport. If PostgreSQL drops the connection during
   commit, inspect the exact installation before retrying.

### Add native maintenance after an earlier managed bootstrap

Use the current offline driver and source matching the applied migration
ledger. Add the exact supervisor login name and OID to the current inventory
as `supervisor` and include it in `runtimes`, as above. Stop the supervisor and
hold the deployment change lock while applying the supplement. Restart the
supervisor with the same scoped credentials once provisioning succeeds.

```sh
python3 scripts/provision-rollout-admin.py --managed-native-maintenance \
  --credentials /private/migrator.json --inventory /private/roles.json
```

The supplement verifies the ledger, installation UUID, and managed role
custody. It preserves existing partition data and recorded consumer bindings.
It expects the original invoker functions, so inspect the installed functions
and grants before retrying after a lost commit acknowledgment.

## Prepare and start the service cohort

Use the [recorded Helm profile](https://github.com/attune-system/attune-charts/tree/main/charts/attune#operator-staged-recorded-admission)
with the fresh database. This profile starts services on a migrated,
preprovisioned database. Alongside the rollout inventory, maintain a
deployment-owned PostgreSQL grant manifest for the exact service images and
enabled features. Apply its CONNECT, schema USAGE, table and column,
sequence, and function grants directly to each service login. Use a
database-scoped `search_path` of `attune, public` for each login, including
the notifier. The bootstrap supplies the rollout, reporting, and native partition
EXECUTE grants.

Use the published services' access checks as the minimum for a reporter to
become ready. For API, executor, and notifier, see
`api_access_available`, `executor_access_available`, and
`notifier_access_available` in the
[recorded consumer repository](../../crates/common/src/repositories/recorded_consumer_observations.rs).
For direct action workers, see `recorded_access_available` in the
[worker delivery repository](../../crates/common/src/repositories/worker_delivery.rs).
Those checks cover reporting prerequisites. The grant manifest also needs the
enrollments, application operations, and background jobs enabled in your
deployment, including the non-reporting sensor and supervisor. Review the
[runtime grant inventory](../../deployment/rollout-admin/runtime-grants.md)
for supervisor maintenance requirements.

For claimed queue recovery, action workers record claims and launch or stop
observations in `workflow_recovery_recorded_claim`. The API can acquire its
shared row lock with `SELECT` on the table and `UPDATE` on the immutable
`execution` column. When the supervisor reconciles a cancelling queue child,
give it `SELECT` on the claim table and `SELECT`, `INSERT`, and `UPDATE` on
`execution_runtime_read_fence` so it can close the recorded read fence.

Exercise the enabled paths with the published images and actual logins on an
owned environment before starting the cohort. Avoid fixture-wide table grants.

Use `attune-rollout-admin verify-provisioning` as the offline operator. Stage
the manifest with the reconciled catalog revision, image set digest, and a
distinct instance and boot UUID per API, executor, notifier and direct action
worker. Use the manifest's generation for `recordedAdmission.generation`.

Write the exact staged roster and provisioned login OIDs to a mode-0600 binding
inventory of this shape, with one entry for every reporter. Hold the same
deployment change lock for role administration, binding, Secret preparation,
and activation. Finish all role creation and changes before binding.

```json
{
  "generation": "00000000-0000-0000-0000-000000000001",
  "reporters": [
    {
      "instance": "00000000-0000-0000-0000-000000000002",
      "boot": "00000000-0000-0000-0000-000000000003",
      "login": {"name": "api_boot_1", "oid": 12345}
    }
  ]
}
```

```sh
python3 scripts/provision-rollout-admin.py --bind-recorded-consumers /private/bindings.json \
  --credentials /private/migrator.json --inventory /private/roles.json
```

The bind transaction installs the reporter grants and checks that the complete
inactive roster is present. It verifies role OIDs and rejects the dedicated
readiness login, protected receipt and rollout grants, and inherited or SET
access to reporter logins. Keep the exact reporter OIDs and credentials fixed
until all Secrets have been matched to the roster and the offline operator
has activated the staged receipt. The
[operator command reference](offline-rollout-admin.md) covers receipt lifetime
and recovery.

For the chart's optional initial administrator Job, provision a separate login
with CONNECT, schema USAGE, and the following bootstrap-only grants. These
allow the existing init-user script to create a chosen administrator and
assign `core.admin`. Install these grants as the installation owner with
`search_path` set to `attune, public`. Retire this login after the administrator
has changed their password and issued the core registrar token.

```sql
GRANT SELECT (id, login, password_hash, attributes),
      INSERT (login, display_name, password_hash, attributes),
      UPDATE (password_hash) ON identity TO attune_initial_user;
GRANT SELECT (id, ref, management_origin) ON permission_set TO attune_initial_user;
GRANT SELECT (identity, permset), INSERT (identity, permset)
    ON permission_assignment TO attune_initial_user;
GRANT USAGE ON SEQUENCE identity_id_seq, permission_assignment_id_seq
    TO attune_initial_user;
```

For a restart, quiesce and join all existing Pods, prepare new reporter logins
with the same runtime grants, and stage, bind and activate a fresh generation.
Use new Secret names for the reporter boots. Resume the chart with the new
generation and confirm its recorded readiness hook succeeds. A Pod restarted
with its old Secret cannot reclaim its consumed boot.

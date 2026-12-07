# Runtime grant and DDL inventory at ceda62b1

This is a source requirement inventory, not a claim about unknown production ACLs.
`inventory.sql` is the exact read-only cluster/installation ACL capture contract;
no production connection/inventory was supplied. Retain its role OIDs, column and
table ACLs, membership options, function owners/search paths/ACLs with IaC state.
Do not generate an ownership manifest from that discovery without external DBA
ownership proof. The assets grant **no application runtime DML**: its complete
per-service least-privilege set remains a deployment integration prerequisite.

| Principal/caller | Exact current operations/requirements | Strict rollout posture |
| --- | --- | --- |
| Development PostgreSQL `attune` shared owner | Compose POSTGRES_USER, migrations and services share owner credentials; docker/init-roles.sql also creates svc_attune/attune_api with database ALL | Denied, never treated as production proof |
| Offline SQLx migrator | Installation schema CREATE/ownership via explicit owner SET; canonical migration top-level table/type/index/trigger/function/constraint DDL; owns `_sqlx_migrations` | Separate offline login/NOLOGIN owner; no ledger conversion |
| API cache snapshot refresh, `CacheGenerationRepository` in common/repositories/cache.rs | `create_cache_generation_partition`: CREATE TABLE LIKE cache_entry INCLUDING DEFAULTS/CONSTRAINTS; ADD generation CHECK; ATTACH LIST partition; ALTER child OWNER TO parent owner | Requires schema CREATE and effective parent ownership today; conflicts with strict runtime no-CREATE/owner-membership |
| API cache live write, common/repositories/cache/live.rs `CacheLiveRepository::apply_conn` | Same create_cache_generation_partition on first live backing generation | Same conflict; not fixed here |
| API/supervisor cache cleanup, `CacheGenerationRepository::drop_if_cleanup_eligible` | `drop_cleanup_cache_generation` canonical replacement in 20261015006013: protected traversal, DROP exact generation child, usage/state DML | Effective child ownership; cache owner assumption conflicts with strict runtime role if added |
| Supervisor cache statistics, supervisor/cache_retention.rs → `CacheStorageRepository::refresh_statistics` | ANALYZE cache_entry(generation,external_id,id,size_bytes); preflight `pg_has_role(current_user,parent_owner,'USAGE')` | Requires effective parent ownership even when idle; ordinary runtime cannot receive owner membership |
| Supervisor native partition maintenance, repositories/native_maintenance/partitions.rs `ensure_day`/`expire_before` | `native_partition_ensure_day`: CREATE leaf LIKE parent INCLUDING ALL, ALTER OWNER, ADD/VALIDATE temporary DEFAULT exclusion and leaf bounds, ATTACH partition, DROP exclusion, move bounded DEFAULT rows. `native_partition_expire`: DROP exact registered leaf after retention evidence guards | Dedicated maintenance ownership requirements remain; not granted to API/worker/operator by these assets |
| Explicit artifact benchmark/operator fixture diagnostics | ArtifactReadDiagnostics::analyze_event_fixtures ANALYZE event; ArtifactRepository::analyze_read_fixtures ANALYZE artifact,artifact_version,execution,execution_secret_value,runtime_schema_binding | Not called by artifact handlers; no diagnostic ownership granted to ordinary runtime |
| Offline encryption conversion | encryption_conversion_apply performs guarded UPDATE, not runtime DDL; trigger creation/replacement and function search_path ALTER are migration-time DO blocks | Distinct existing operator contract; no encryption credentials/grants used by rollout Jobs |
| Offline rollout operator | Schema USAGE, five rollout metadata SELECTs, four receipt/ledger EXECUTEs, exact direct capability membership; no schema/table/sequence DDL/DML | This lane only; accepted-work authority remains independent |

`ddl-source-inventory.json` is reproducible with
`python3 scripts/inventory-rollout-ddl.py`. It retains all canonical dollar-quoted
function definitions containing dynamic DDL and their lexical Rust references,
including replaced definitions for provenance. Current effective definitions must
be read in migration order (not counted as independent live functions). The
canonical runtime DDL functions are create_cache_generation_partition,
drop_cleanup_cache_generation, native_partition_ensure_day and
native_partition_expire. Installation-only top-level/DO DDL is executed by the
offline migrator, not a service. Static Rust ANALYZE diagnostics are listed above;
EXPLAIN ANALYZE is query execution, not DDL authority. Lexical references can
include colocated test candidates; the index is not a call-graph proof or a grant
synthesizer. The read-only live function-definition capture is decisive for an
installation, and absent until an owner supplies it.

API ordinary cache DML currently spans namespace/permission bindings, generation,
clone, ingest chunk, cache entries, iteration pins, usage/quota/statistics metadata
and their trigger effects. Executor cache iteration reads generation/entry/schema
and permission snapshots and retains iteration pins; supervisor reclaims pins,
metadata, partitions and statistics. All use repository transactions and their
existing grants. Neither broad schema DML nor cache-owner membership is safe to
invent from this summary. The exact per-service runtime ACL inventory and future
DDL separation design must be approved before a production profile can satisfy
both cache functionality and rollout verification. Current source posture is
explicitly denied; an isolated no-DDL role fixture is the only passing posture
validated by this slice.

## Recorded rollout with native maintenance

The optional [native-maintenance candidate](native-maintenance.candidate.sql)
keeps the existing partition function interfaces. It wraps repair in the
exclusive file-evidence gate and gives the two entrypoints a fixed search path.
Both entrypoints require `READ COMMITTED` so their pin checks can see commits
from writers that held the evidence lock first. Only the installation owner
can call the underlying repair and expiry functions directly. Expiry checks
file-evidence pins and removes summary coverage in the same transaction.
Native parents and leaves stay with the installation owner. New leaf creation
targets the installation schema.

On a disposable restore, first use the ownership transfer runbook. In one
direct DBA transaction, assume the NOLOGIN installation owner locally, set the
installation schema first on the local search path, and apply the candidate.
Grant EXECUTE on these two signatures directly to the inventoried supervisor
login before committing. Bind these grants to its verified role OID and retain
the normal connection, schema USAGE, and table and sequence grants separately.

```sql
GRANT EXECUTE ON FUNCTION
    native_partition_ensure_day(native_partition_parent, timestamptz, bigint),
    native_partition_expire(native_partition_parent, bigint, timestamptz)
TO supervisor_login;
```

The API, executor, notifier, action worker, sensor, and rollout operator do not
receive either entrypoint. These signatures take the day, repair budget or
expiry cutoff supplied by the supervisor. Review that supervisor authority and
its runtime retention configuration before enabling the profile. A direct SQL
caller with the supervisor login can pass a cutoff that expires eligible leaves
earlier than configured retention. Pin and partition integrity checks still
apply. The normal supervisor loop retains its repository-owned transaction,
timeout, scheduler and cancellation controls.

Partition schedule `last_success` can advance while a pinned DEFAULT day still
needs repair. Check the completion audit's `deferred_pinned` count or the
`partition_deferred` diagnostic for that backlog. The next scheduled sweep can
retry after the pins clear.

The [native profile smoke runner](../../scripts/test-native-maintenance-profile.sh)
contains the tested supervisor grants for partition and summary scheduling,
reconciliation, source and DEFAULT reads, summary writes, startup state and
audit. This covers native jobs with ordinary row retention, cache cleanup and
corrective maintenance disabled in the fixture. Those other supervisor paths
require separate grants and validation.

On disposable PostgreSQL 18 the runner applied all 218 Docker migrations and
installed the candidate. SQL probes verified that the separate supervisor
could repair DEFAULT rows after evidence cleanup, that a pinned DEFAULT row
returned `deferred_pinned` without moving, that a pin prevented leaf expiry,
and that expiry resumed after cleanup. Both entrypoints reject `REPEATABLE READ`
and `SERIALIZABLE`. The API and supervisor calls to unauthorized functions
were denied. The published supervisor then created
future leaves and completed both normal partition and summary jobs under its
separate login. Its test had no pinned backlog during the service run. Use a
supervisor built with `DeferredPinned` handling before enabling the candidate
for a live backlog.

Remaining checks include conflicting ownership and grants, timeout and
cancellation through the built supervisor, and subsequent migration
compatibility. The candidate stays offline and outside the ledger while
these checks and the independent cache and per-service grant work are pending.

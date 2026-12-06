# Recorded execution consumer readiness

Managed rule and queue admission depend on a current operator-staged rollout.
API, executor, notifier and action workers each report evidence for their own
deployment-assigned boots. Missing, stale or incompatible evidence denies new
admission and scheduling. Default Compose and Helm startup leave those paths
disabled.

## Consumer inventory

These are implementation and test entrypoints, not a readiness certification.
Tests using directly admitted fixtures exercise their boundary contracts without
establishing coordinated production startup or successful queue execution.

| Prerequisite | Implementation entrypoints | Boundary evidence to run |
| --- | --- | --- |
| Execution admission | `repositories/execution_runtime_admission.rs`, `repositories/runtime_authority.rs` in common | common `execution_admission_tests`, `runtime_authority_repository_tests` |
| API consumers | API `auth/middleware.rs`, `recorded_consumers.rs`, `routes/*/recorded.rs` | API `recorded_execution_events_tests` and its `recorded_consumers` modules; reject unconverted routes |
| Artifact disclosure | API `recorded_disclosure.rs`, `recorded_files.rs`; common origin repositories | API recorded file/artifact disclosure and protected completion cases |
| Runtime read provenance | API Key routes; common `repositories/runtime_read.rs`, `key_access.rs`; worker `secrets.rs` | recorded Key classification and worker `recorded_input_restoration_tests` |
| Notifier delivery | notifier `recorded_authority.rs`, `websocket_server.rs` | notifier `recorded_authority_transaction_tests` including revocation/delivery fencing |
| Worker completion | worker `executor.rs`, common staged completion and worker-delivery repositories | worker `support/recorded_completion_cases.rs`, recorded restoration tests |
| Native executor consumers | executor scheduler, retry manager, workflow/native common repositories | common native materialization, retry and outcome cases plus executor consumer tests |

The API checks the rollout before accepting managed queue items. The executor
checks before admitting a managed enforcement, creating its execution, dispatching
a managed queue item, or creating a recorded workflow retry. Each write
transaction checks again before commit. Scheduling also verifies the worker
registration and boot. Missing recorded evidence never authorizes delegation.

### Current startup and compatibility gaps

- A recorded action worker reserves the operator-assigned boot while registering.
  It publishes after its execution and cancellation subscriptions are live and
  its recorded delivery access checks pass. Its installed boot, registration and
  scheduled attempt fence the claim. Subsequent worker delivery and completion
  use the retained attempt, admission and delivery permits.
- Scheduler worker selection matches recorded work to the admitted registration
  and boot as well as the normal runtime and placement checks. A recorded
  delivery names that boot and the scheduling attempt. The worker checks both
  before claiming the execution.
- API authentication validates recorded credentials and rejects routes without
  an explicit `RecordedRuntimeConsumer` marker. This protects unconverted
  routes, but a marker alone does not prove the route's data-origin, revocation
  or commit/delivery fences. API health exposes catalog compatibility rather
  than a coordinated recorded-consumer handshake.
- The notifier verifies its listener, signing configuration and database
  access. The API verifies its serving and broker dependencies and recorded
  storage access. The executor checks its subscriptions and the database
  privileges required for recorded processing. Each role renews its own lease.
- Recorded ad hoc enqueue and manual recorded rescheduling remain disabled.
- Managed dispatch locks the queue and the selected item before resolving that
  item's admitted concurrency, batch size, coalescing and delay settings. The
  owning record retains their configuration and Key versions. A Key used only
  for a dispatch setting stays outside the action renderer's inputs.

The [coordinated authority cutover](../deployment/postgresql-only.md#execution-authority-cutover)
requires compatible service releases before admission resumes. Any production
wiring must preserve that release contract, reject unsupported workers, and
validate the actual owning consumer paths. Neither configuration booleans nor
process-hygiene and executable-sink inventories certify these seven consumers.

The catalog identifies the schema contract. The offline rollout operator
separately stages the exact expected replicas and boots. The
`execution_authority::consumer_contract` protocol validates role-local evidence
against that membership. See the [offline provisioning procedure](../../deployment/rollout-admin/README.md)
and [Helm rollout runbook](../deployment/recorded-rule-admission-rollout.md).

### Candidate PostgreSQL observation transport

The [candidate SQL](../../deployment/rollout-admin/consumer-observations.candidate.sql)
and `RecordedConsumerObservations` repository provide a transport for the
existing PostgreSQL installation. The candidate is outside the migration ledger.

- The deployment stages its exact expected membership as before. The DBA binds
  each expected instance and boot to a dedicated, unprivileged PostgreSQL login
  with no role memberships or members. It grants that login schema usage and
  execution of the reporting function. A replacement boot uses a fresh
  membership generation and login. Bindings do not change at runtime.
- A report requires the authenticated PostgreSQL session login, exact rollout
  snapshot, instance, boot, and required role mask. The first ready report
  binds the boot to a randomly generated process-local claim. Only that
  process can renew or withdraw the report. Withdrawal and expiry retain the
  claim, so restarting with the old identity file and login cannot reuse the
  boot. The database assigns the observation time and limits freshness to
  30 seconds. Startup code establishes the local prerequisites before
  publishing.
- The worker role also names the actual action-worker registration. Its row
  must carry the exact snapshot, boot and instance as the recorded capability,
  with the boot as its registration incarnation. Replacement, missing
  capability and heartbeat expiry immediately invalidate the observation. The
  aggregate carries the eligible registration IDs and boots. Scheduling
  rechecks them in the worker-assignment transaction alongside normal placement.
- The DBA grants the admission and dispatch roles only execution of the evidence
  reader for this transport. It returns observations from the active rollout
  and current catalog. The evidence rows and database clock sample share one
  statement snapshot. The repository runs
  the exact membership validator, requiring every replica. The transaction
  holds the active rollout and catalog row locks so they cannot switch underneath
  the effect that uses the evidence. A service uses its authenticated boot
  identity when requesting an effect check. The database reader returns its
  actual session binding when the private process claim matches. The repository
  checks the snapshot, role, instance and boot. A login with only the evidence reader
  grant can inspect the aggregate without authorizing an effect.
- The tables have no service-owned DML grants. Binding uses the DBA connection,
  and reporter login identity relies on `session_user` plus the exact catalog
  role identity. Runtime evidence cannot stage or activate a rollout. A valid
  observation carries no execution grant or permission to access protected data.

The notifier takes its boot identity from the optional
`ATTUNE_RECORDED_CONSUMER_IDENTITY_FILE`. The private file belongs to the
service user, uses mode `0600`, and contains the exact staged `snapshot`,
`instance`, and `boot` JSON fields. The notifier connection uses the dedicated
login associated with that boot. A configured JWT secret, acknowledged
PostgreSQL subscriptions, a bound WebSocket listener, and database access
for the notifier's recorded authorization reads and locks are required before
it reports. The notifier checks access again at each renewal. With reporting
configured, it checks the dedicated LISTEN connection every five idle seconds.
It withdraws its report at the next reporting check if the listener is
disconnected, and attempts withdrawal during supervised shutdown. If
connectivity is lost, the database lease expires. Service startup without
this identity keeps the existing listener interval. API, executor and workers
use the same identity file format with their own dedicated logins. The sensor
manager produces events through its existing generation-scoped credential.

Actions and sensors are trusted, inspected, approved cooperative workloads.
Hostile sibling-process containment and candidate process isolation are not
prerequisites for recorded authority or queue operation. Environment clearing,
descriptor control, opt-in tokens, purpose-scoped credentials and secret-safe
stdin delivery remain required. See the
[trusted-workload plan](../plans/local-process-workload-isolation.md).

## Managed queue authority boundary

Existing `InvocationPolicy::dispatch_template_digest` and
`managed_dispatch_metadata_revision` bind immutable queue mapping/target
metadata. `work_queue_item_runtime_admission` records selected runtime authority
and requester attribution. Neither record is a queue-owned credential input
grant. Input materialization and optional execution API access remain separate.

Restoration must preserve three distinct proofs:

1. The exact accepted queue template, pinned target/schema, configuration
   revision and referenced credential origins were admitted by an authorized
   active owner. Later projection/configuration edits cannot rebind accepted
   items to different credentials or mappings.
2. Each record contributor authorizes their supplied data and its origins.
   Fixed queue credentials do not require enqueue-only contributors to possess
   plaintext Key rights. Contributors cannot choose arbitrary Keys by changing
   payload fields, and their grants must never be unioned.
3. Runtime API access uses the explicitly selected execution admission. Receiving
   a credential parameter does not grant Key API access. Protected completion,
   acknowledgements, retries and leases retain their existing attempt fences.

Fixed input material lives in the canonical v1
`work_queue_item_configuration_input` owning record. Its stable ID and exact
item/queue/policy/configuration, target/schema, declaration and owner-qualified
Key bindings are also authenticated inside its encrypted envelope. Key value or
configuration drift does not select new bytes for historical items. Applicable
policy and runtime-owner revocation still denies new effects. Record-dependent
Key selectors are rejected deterministically at admission.

Managed dispatch has an explicit Queue branch in the existing canonical v1
`runtime_accepted_batch_manifest` / `runtime_accepted_batch_item` records. Each
member retains its own fixed-input reference, independently captured contributor
manifests, original payload/schema and encrypted protected payload fields.
Canonical validation requires exact membership, execution attachment, unique
dense member ordinals and a compatible admitted configuration cohort. The Action
branch retains its separate invariants. Typed render selections preserve each
member's provenance; a fixed-input receipt never supplies contributor or runtime
API grants. Queue-authored sites require their exact fixed-input ID, including
record-only expressions; missing bindings cannot fall back to nonqueue reads.

Retries copy the accepted manifest and ciphertext. Original item IDs remain
retained source references rather than lifetime owners. Owning fixed inputs can
be reclaimed only after their original item, receipt references, accepted batch
references and file-evidence pins are gone, under exclusive graph admission.
Configuration and policy evidence remains retained independently of active
authority. File-evidence closure and offline encryption authentication include
the owning inputs and accepted manifests.

Contract fixtures cover mixed fixed/record expressions, structured secret
subleaves, independent direct-Key ceilings and internal admitted-component
receipt transfers. Transfer issuance validates the actual source attempt,
selected authority, delivered field and exact destination queue/item. Retained
consumption permits completed or removed source executions while independently
checking retained policy, origin and disclosure fences. Authenticated per-field
transfers determine the exact retained parent-receipt ID set; those IDs alone
never authorize delivery. Corruption, conversion rollback and last-reference
reclamation cases exercise the owning record and canonical graph.

The public enqueue API accepts literal secret fields. Retained receipt transfer
is internal. The owned PostgreSQL capture/reclaim tests check shared/exclusive
graph ordering, cancellation and visibility of committed references. The
[host acceptance lane](../testing/running-tests.md#managed-queue-acceptance-on-owned-services)
exercises publication, admission and terminal acknowledgement with live consumers.

## Operator-owned rollout membership

Forward migration `20261119000007` adds append-only staged deployment generations
and a separate singleton active pointer. This state is independent of platform
catalog state, pack releases, authority grants and retained receipts. Stage does
not activate. Members may repeat a service role for replicas, but instance and
boot UUIDs must each be unique. Each member asserts its role's complete fixed
mask; overlapping masks remain conjunctive in the pure validator. Canonical
stored JSON and a database-generated SHA-256 digest retain the exact expected
set. The active pointer has a monotonically incremented revision and records the
activating session user, backend PID and database time. Activation locks that
pointer, compares its prior ID/revision, and revalidates the exact staged digest.

The boot model is **exact preassigned boots**. The offline deployment owner must
assign or collect every expected boot before staging/activation. Every process
restart/replacement requires a newly staged authoritative generation. Observed
services cannot approve new boots, change expected membership or elect themselves.
If this model is operationally unacceptable, redesign must precede integration;
observations cannot silently become the membership authority.

`RecordedRolloutRepository` supplies stage/load/active/activate seams only. The
mutation functions require exact direct `session_user` membership in the
separately DBA-created NOLOGIN role named by
`recorded_rollout_operator_role()`. Its installation-specific random name is
metadata, not a role grant. Migration creates
no roles or membership grants. The DBA must separately grant function EXECUTE
and read access to the offline deployment login; runtime logins receive no
mutation grants or operator membership. Inherited membership and `SET ROLE` do
not satisfy the direct-session check. SECURITY DEFINER functions use a fixed
migration-selected installation schema plus `pg_catalog`; temporary schemas are explicitly searched last. That schema must be
DBA-owned and unavailable for service CREATE. Migration rejects installation CREATE ACL grants beyond the schema owner.
Runtime logins must not be database
owners/superusers or have schema/trigger/function replacement privileges. A DBA
can always change database enforcement; this boundary does not constrain DBAs.

The offline `attune-rollout-admin` CLI stages and activates membership with
receipts. The DBA installs the observation transport and binds dedicated reporter
logins before the services start. The expected set and the independently
published observations must both be current for new recorded admission.
Retained execution effects use the original admission and attempt fences.

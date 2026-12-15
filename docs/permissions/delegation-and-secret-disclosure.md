# Permission delegation and secret disclosure

## Pack registration

Pack ownership records the primary owner or installer; it is not an additional
authorization gate. Applicable RBAC grants authorize access regardless of who
owns the pack. Global `packs:read` includes packs installed by other identities.
Explicit owner, pack, ref, and ID constraints still limit their grants. Reading a
pack does not authorize configuration, replacement, deletion, or secret disclosure;
each operation requires its own applicable permissions. Access does not transfer
ownership.

`packs:install` is trusted deployment authority for the matching pack. A global
grant permits deployment to any pack; a ref-scoped grant permits deployment only
to matching pack refs. The same permission authorizes replacing that pack with
an explicit replacement request. Deployment does not additionally require
`packs:configure` or personal possession of every permission declared by the pack.

`core.editor` retains global pack read access. Its namespace-claim grant allows
first installation through `constraints: {pack_state: uninstalled}`. A separate
grant permits install and configure on packs owned by the requesting identity,
through `constraints: {owner: self}`. Ownership includes the primary owner or
current membership in the pack's declared owner roles. Redeploying or
configuring other packs requires an additional matching grant. `core.admin` retains global
install authority. Ownership remains attribution, not an extra deny on other
applicable grants.

`uninstalled` means no persisted pack or namespace entry exists. An existing pack
with NULL `installed_by` does not qualify. The platform namespace `core` remains
reserved even without a pack row. Missing namespace context fails closed.
Preflight resolves the actual pack owner; activation resolves it again under the
pack mutation lock before effects. Concurrent first uploads cannot both claim
the same ref. The create endpoint requires both matching create and install
authority under that lock and cannot use a namespace claim to mark a pack as
standard. Its normal editor grant uses the same `uninstalled` constraint.

Authorized deployers may publish permission sets broader than their own grants
and select permission refs in deployed components. Permission definitions must
remain in the deploying pack's namespace and cannot overwrite another pack's
components or platform-managed policies. Global or cross-pack runtime authority
still uses explicit external scope and recorded approvals when selected for runtime
use. Deployment can issue those approvals for its target pack without granting them
to the human uploader.
Schema validity, reference resolution, immutable releases, concrete target pins,
and secret-disclosure contracts remain enforced.

Publication is separate from runtime admission. Unused human IAM definitions may
contain `owner: self` or `pack_owner: self`; they are stored without runtime grants
or runtime approvals. Every definition still requires valid authoring metadata,
scope and namespace ownership. Selecting a human-relative definition for execution
remains invalid. Only the permission refs needed by each pinned invocation ceiling
are compiled and approved for runtime use. Omission uses pinned action defaults;
`[]` selects none. Dynamic workflow tasks admit their finite targets' defaults plus
literal task refs, not every published definition or the parent's selected API refs.
Retained bindings keep their recorded permission bodies independently of current
definitions. Sensor-purpose and rule-input selections retain their own admission
checks. An unused external definition no longer requires a runtime approval merely
to be published under trusted deployment authority.

Registration checks deployment authority before candidate tests and again in
the activation transaction. Runtime approval issuance rechecks an active
deployer's authority for the specific subject pack. Direct component edits and
explicit approval APIs do not acquire this deployment exception. Publishing a
permission set does not create user or role assignments for it. Updating an
already assigned permission set does change the grants of its existing assignees,
so pack deployers must be trusted to administer the policies in their packs.

Outside trusted pack deployment, delegation compares resource, action, and scope constraints.
A restricted grant cannot authorize an unrestricted grant by matching a context with missing target fields.
Scope narrowing is allowed when the evaluator can prove containment.
Unsupported containment relationships fail closed.

The registration transaction captures authority before updating the pack's permission sets.
A transaction-bound `AuthorizedPackDeployment` retains the original namespace
context and locked IAM snapshot before candidate mutations. After row creation it
binds to the exact pack ID, ref and actor. Component metadata admission and runtime
external approvals validate that binding and the database transaction ID, rather
than treating the newly created row as an uninstalled namespace. The capability
cannot authorize another deployment transaction or another pack. First-install
authority therefore survives row creation without granting later replacement or
personal permission-administration authority.
A candidate permission-set change cannot supply missing deployment authority
for its own activation. An authorized deployer may update an assigned set.
The first registering identity initializes `pack.installed_by`; redeployment
preserves that primary owner. Install records and deployment audits identify
the current deploying identity separately.
Included rules run under a separate system-owned pack identity. Deployment
captures their input grants and explicitly assigns their execution permission
sets to that identity. Ownerless rules cannot create executions.

## Pack-owner component constraints

`constraints: {pack_owner: self}` requires the requesting identity to be the
persisted primary owner or a current declared owner-role member of the target's
structurally managing pack. It does not
grant permissions by itself. Another applicable grant can still authorize the
operation. Only `self` is accepted for `pack_owner`.

This constraint supports pack metadata and managed actions, rules, policies,
queues, triggers, sensors, runtimes, and dashboards. Workflow metadata uses the
Actions resource with its actual managing ownership. Platform components,
standard packs, packs without a matching primary owner or declared role membership,
missing parents, and ad hoc components do not
qualify. A matching ref prefix, `pack_ref`, or association-only pack FK is not
ownership. Repositories resolve the actual structural FK and
`management_origin = 'pack'` before evaluating the pack's persisted ownership.

`owner: self` remains target-own authorization. It is not reinterpreted as pack
ownership for a rule's runtime identity, an execution's executor, a dashboard's
author, or identity-owned data. `pack_owner` does not apply to execution lineage,
queue items, secrets, caches, or permission administration. Unsupported resource
declarations are rejected; unsupported projections fail closed.

Request-local IAM matching and SQL visibility can narrow `pack_owner` into
explicit managing-pack IDs after querying current primary owners and, for access
credentials, current declared-role membership. These copies
retain all other constraints. Assignment, policy serialization, and delegation
use the canonical relative grants, not those narrowed copies. Captured runtime
policies continue to reject human-relative grants, including `pack_owner`.

API-created actions, rules, queues, and dashboards are ad hoc. Associating one
with an owned pack does not make it eligible for `pack_owner` create authority.
Policy and runtime creation can qualify when their real structural destination
pack is owned by the caller. Managed queue ownership cannot be changed by a
component edit. Existing component editing interfaces do not gain new ownership
transfer powers. No bundled editor component grants are changed by this feature.

## Declared pack owner roles

Pack manifests may declare exact identity-role names:

```yaml
owner_roles: [platform-team, automation-maintainers]
```

The typed `pack.owner_roles` column is separate from arbitrary `meta`. Declaring
roles does not create memberships, assign permission sets, or grant actions.
The first human owner remains recorded in `installed_by` across deployments.
Access-token identities with current persisted membership in a declared role
can satisfy `pack_owner: self` and `owner: self` on pack targets. Non-pack
`owner: self` still refers only to the target's own identity. Execution and sensor
credentials do not borrow a human's owner-role membership. Registered pack
runtime identities cannot use owner-role membership either.

Membership is queried from active identity and role-assignment rows for each
ownership authorization, not JWT metadata or role-name caches. Removing a role
therefore removes its ownership eligibility on the next request. Existing
independent global/scoped grants can still authorize the operation.

Names remain case-sensitive exact strings, with no trimming or case folding.
Lists accept at most 64 entries; names require 1–255 characters, must not be
whitespace-only, and cannot contain control characters. Exact duplicate names
are collapsed in first-occurrence order. Null, scalars and non-string entries
are rejected. Missing declarations default to [] on new packs; replacement
omission preserves the stored list, and an explicit [] clears it.

Deployment requires Install against the previous owner/role declaration before
candidate effects and again under the pack mutation lock. The activation
transaction holds current membership rows and keeps the previous declaration
through runtime approval rechecks, then writes the new list before commit.
Candidates cannot add a caller's role to authorize their own replacement. An
authorized member may deliberately remove its own role.

The create API already requires Create and Install. Updating `owner_roles`
through the pack metadata API requires an access token plus matching Configure
and Install against the previous declaration, with a fresh transaction check.
Changes to `is_standard` also require Install because that flag affects ownership
eligibility. Configure alone cannot rewrite ownership. Scoped or global trusted
installers may publish role declarations without joining those roles themselves.

Migration `20261021000001_pack_owner_roles.sql` adds the column and list-integrity
constraint. It must be applied with the compatible services during a coordinated
rollout. Catalog revision remains 2; the editor's component grants are unchanged.

## Credential consumers

Generic identity authorization accepts Access and delegated Execution credentials
only. Both must have an authorization snapshot; absence never bypasses RBAC.
Execution grants retain their selected permission ceiling and scoped `standard`
behavior. Recorded execution credentials require a converted, target-aware
consumer and cannot be flattened into mutable IAM grants.

Sensor, Worker, and Refresh credentials cannot use generic IAM authorization,
read identity grants, or delegate permission sets, including empty or
`standard`-only selections. In particular, Sensor and Worker credentials cannot
administer identities, roles, permission sets, assignments, or integration tokens.
Dedicated sensor and worker APIs continue to enforce their own signed scopes,
workload generations, worker assignments, and recorded consumer restrictions.

The database-connected sensor manager uses a separate file-delivery credential
to drain staged general artifacts. Each credential binds an allocated version
to the registered process incarnation and its current sensor workload
generation. A manager can finish a staged version after disablement within the
remaining lease. The manager stops periodic renewal when a sensor is disabled
or otherwise ineligible. The credential authorizes internal upload, exact-version
reservation renewal, and completion. The sensor child credential still requires
an enabled, nonretired sensor for ordinary API calls. An already-bound runtime
log can append or seal while its exact workload generation still holds the
lease after disablement. Protected logs retain their dedicated disclosure
rules.
The manager uses the database timestamp from the pre-launch binding lookup to
select prior staged versions after startup. A background task retries them with
backoff while the assignment is current. The manager renews the pending object
reservation with fresh exact-version authority during transfer. Publication
separately retains the same assignment and verifies the stored bytes and
current credential. The manager cancels and joins recovery before draining on
stop. After an interrupted pass, the next pass begins after the
last attempted version and wraps around. Published files can be revisited to
finish staging cleanup.
Pending bytes available only on an inaccessible node remain unpublished.

## Execution authority

Execution authority is persisted in `execution_authority_selection`, independently
of managed/ad hoc ownership. Ordinary API requests select human delegation in the
creation transaction after checking the active attributable owner and coverage of
selected named sets. Executable and schema snapshots remain immutable. Tokens
bind the assigned worker's persisted attempt. Native workflows receive a separate
server-owned producer fence in the admission transaction, with no worker assignment
or bearer credential; terminal transitions close it atomically. Child creation and
completion callbacks retain the open parent fence. Empty selections omit the API token
but retain input, log and completion protections. Selected grant-definition edits
invalidate a running delegated credential rather than leaving stale consumer
snapshots effective. API grant refreshes revalidate the source attempt, and
bounded disclosure receipts retain it through commit. Streaming execution
transports and notifier frames recheck it after connection authentication.

An active rollout with fresh consumer observations is required for managed rule
and queue admission. Recorded origins, rule sponsorship and queue sponsorship
remain separate. Missing or revoked admission never enables human delegation.
The coordinated migration requires old
unrecorded active work to drain first, retains recorded bindings, and marks
historical rows without proof unavailable for new execution authority. It does
not retrospectively authorize delegation or rewrite recorded approvals. See
[the cutover procedure](../deployment/postgresql-only.md#execution-authority-cutover).
Fresh ordinary API-created ad hoc and managed executions use the same explicit
delegation path.

Workflow child-input publication also validates that persisted selection, rather
than deriving it from executable ownership or a missing admission. Delegated
children retain the active sponsor, parent producer fence, selected-grant ceiling,
immutable executable/schema and workflow lineage. Reopening recorded inputs
retains their original acceptance, receipts and deadlines; it never reseals them.

A deterministic authority or input-contract rejection before an advancement
commit rolls back its new children. For explicitly delegated workflows, a separate
transaction then fails the parent and workflow with code
`workflow_input_admission_rejected`, cancels pending prerequisites and closes the
native producer. The diagnostic contains no denied values or underlying error
text and follows the bound error-channel policy. Already running children may
finish, but their callbacks cannot schedule further tasks in the failed workflow.
Recorded rejection/recovery keeps its original source-proof contract. Database
failures and failures after a commit attempt do not take this terminal path;
committed Requested children remain available to the existing publication
recovery path with their original IDs and authority.

Successful delegated plaintext Key reads record immutable owner-qualified origins
under the execution and worker attempt before returning bytes. Completion closes
the attempt before collecting those origins. API-capable delegated processes use
encrypted log frames and suppress stdout/stderr mirroring from the outset. Their
opaque result fields are encrypted and retain both exact Key origins and a
conservative frozen read/approved-operation grant ceiling. Plaintext result files and raw process
results are not copied to ordinary artifact/service paths. Disclosure and input
propagation must cover that ceiling and every actual Key origin. API-capable log
bodies require explicit execution read/decrypt rights even for nonsensitive
schemas; `standard` alone does not grant execution decryption. Its scoped
Key/artifact/cache grants stay unchanged. Retries and child
creation retain the selected mode and cannot exceed their source's named grants
or acquire `standard` when the source did not select it. Ad hoc rule matches pin
the original active owner, selected refs, grant digest, executable and schema;
later rule edits cannot reselect that pending enforcement's authority. Queue
contributors likewise retain their accepted owner and selection.

Workflow recovery requires an Access credential. The original owner can
confirm, or an operator can confirm with scoped Executions/Recover on the
source. Both need read access to the required execution history. Confirmation
revalidates the original owner's active status, Execute permission and original
grant selection. The linked execution keeps that owner, while its admission and
audit event identify the confirming operator. For ad hoc rule workflows, dispatch
retains immutable evidence of the match-time delegated selection with the source
execution so recovery can validate it after enforcement retention. An operator
with scoped Recover and Read permissions can also recover an eligible recorded
workflow at its unlaunched entry. The linked run inherits the recorded policy,
sponsor and revocation dependency. A queue workflow also requires its live
original lease. [Recorded workflow recovery](../api/api-executions.md#preview-and-confirm-workflow-recovery)

Ad hoc rule creation requires an Access credential with Rules/Create and coverage
of the effective execution permission selection (omission uses action defaults;
`[]` selects none). It establishes durable sponsorship by that active identity.
The v1 rule stores no originating credential ceiling: event admission checks the
sponsor's current Execute, configuration and Key authority and pins accepted
work. Consequently Execution credentials cannot create rules, even with Create,
Execute, all input grants, or empty/`standard` selections. Checking these grants
once would allow future sponsor or role grants to expand a delegated creator's
authority. Use an authorized Access caller or trusted pack deployment instead;
creation does not transfer ownership or synthesize a recorded admission.
Actual behavioral edits to ad hoc rules also require Access, for the same durable
sponsorship reason. This includes input, condition, trace, permission-selection,
component and placement changes, even when a bounded Execution credential covers
all current inputs. Metadata-only edits and unchanged full-form saves retain
Rules/Update authorization without requiring Access. Managed rules retain their
captured input admission checks. Enabled transitions keep their separate Access
boundary. None of these edits transfers the original owner attribution.

At release 0.11.0, immediate Execute, selected-ref, Key and configuration checks
already fenced an editor from borrowing the sponsor's current grants. Retaining
the sponsor and invoking a trusted target with its scoped `standard` capabilities
are intentional. The residual ad hoc Execution-edit gap was temporal: a persisted
behavior change could consume later sponsor grants or action defaults beyond its
originating credential. Requiring Access closes that producer path without
inventing a second authority format or changing pending enforcement pins.

Queued native workflows publish terminal completions through the same consumer
as workers, including cancellation and immediate completion. Redelivery can replay
a pending completion after broker failure and stops once its dispatch is terminal.
Protected queue acknowledgements are consumed under the original active owner's
current admitted read scope and the closed worker or native workflow producer
attempt. Native compiler-tracked public literals remain public; protected values,
including a whole-result ciphertext, are decrypted only inside the repository to
extract validated controls. Scoped
`standard` applies to native controls, without granting the human owner private
body disclosure. Completion retains
the queue lease generation through commit and validates the acknowledgement's
version, item IDs and statuses. Only those protocol controls update ordinary queue
state. Freeform summary/error details remain in the encrypted execution result;
they are not copied into queue item summaries or errors. Invalid protected
acknowledgements produce a fixed diagnostic without echoing their private fields.

Worker startup advertises `delegated_execution_authority_v1` only for the protected
input/token/log/completion implementation with output encryption configured.
Dispatch requires that capability;
incompatible workers fail with a readiness diagnostic before assignment. Apply
the migration and deploy the matching API, executor, worker and notifier together.
Older service binaries do not implement this authority contract.

A system-owned encrypted Key remains outside `standard`. A selected external
permission set must name its actual `system.<local_ref>` and system owner scope.
Raw plaintext retrieval requires both `keys:read` and `keys:decrypt`. `keys:use`
authorizes only supported approved operations, such as profile-constrained JWT
signing, and never authorizes private-key or plaintext disclosure. The delegated
requester must cover these selected grants; independent requester IAM still
requires the disabled recorded-authority rollout.

Execution API access remains opt-in through `permission_set_refs`.
Named refs resolve to active permission sets, and their grants must remain covered by the current active executor identity.
The API and notifier enforce this bound independently.
Freezing or removing that identity prevents named-token authorization.

Workflow child creation checks rendered permission refs, including ordinary tasks, `with_items`, batches, and cache iteration.
Queue batches need one attributed requester to obtain execution API access or resolve explicit key values.
Execution-token enqueue preserves its requesting identity.
Missing ownership never implies identity `1` or another privileged actor.

### Reserved standard invocation authority

The reserved `standard` ref retains its scoped key and artifact contract.
It is an invocation capability: an authorized caller can invoke a trusted action
that reads its own action/pack Keys without personally possessing those Key
grants. It does not grant that caller direct plaintext access. Action publication
and configuration are therefore trust boundaries: code receiving a secret can
send it elsewhere, and `standard` does not promise to sandbox that code's output.
Named-ref delegation comparisons intentionally omit this reserved capability;
they are not proof of target authorization. Invocation still requires Execute
and the execution producer's target, input and credential-ceiling checks.

For delegated credentials, the API resolves standard scope from the persisted
execution action and, for workflow tasks, the immediate containing workflow.
Both signed action and pack scope arrays must match that scope. A mismatched
workflow parent or an expanded signed selector fails closed before consumer
effects. A valid signature alone cannot expand this context. Children cannot
select `standard` when their source did not select it. Recorded credentials use
their separately admitted target-aware consumers and never inherit this generic
metadata path. Missing retained containing-workflow or parent records invalidate
the delegated credential rather than falling back to its signed selectors.
Retries retain their original containing parent and task metadata; nested
workflows add only the immediate containing workflow, as the worker token
producer does. Freezing the attributable delegated owner or closing/replacing
the attempt invalidates the credential independently of standard scope.

Within that scope, Keys allow Read/Decrypt, artifacts allow Read/Create/Update/
Delete subject to their additional content policies, and caches allow Read only.
System, identity, unrelated pack/action and other owner types remain outside the
capability. A workflow child receives its own action/pack and the containing
workflow action/pack; it does not receive every ancestor or sibling action.
It does not grant shared system-key access.
Sensor standard cache access remains read-only within the sensor and its pack.
Named sensor cache grants are admitted under trusted pack deployment and
captured in the immutable executable release. An admitted workload generation
uses those grants without a live dependency on the installer's identity or
current access. Tokens remain fenced to a current, eligible workload assignment.
Sensors declare explicit named `config.signing_permission_set_refs` for approved
JWT signing. Deployment checks and captures only their Key `use` grants. Runtime
requires the admitted grant and the operator signing profile. The reserved
`standard` ref does not grant signing, and signing grants do not authorize
plaintext Key reads or decryption.

Sensors declare `config.input_permission_set_refs` for server-rendered Key input
templates. Deployment validates and captures only Key and Pack read/decrypt grants from
these explicitly named sets. Rendering resolves only referenced Keys with that
release-owned authority. Signing grants cannot authorize input resolution.
Secret pack-configuration templates require the captured Pack read/decrypt grants.
Public configuration selectors remain usable without decrypt authority; a
redacted source cannot be substituted into a rendered input.

Sensor SDK Key reads separately retain implicit read/decrypt access to Keys owned
by the sensor's pack. Signing and input permission sets do not remove that access.
Keep a signing Key outside that pack-owned scope when the sensor must have only
`use` access to its private material, and grant the approved signing profile
explicitly.

Successful SDK plaintext reads record immutable Key ownership origins under the
current fenced generation, without storing credential values. Pack-scoped sensor
logs require sensor visibility and decrypt authority even when no schema declares
secrets. Their plaintext also requires read access to every recorded Key, plus
decrypt access for encrypted Keys. Streams recheck these origins before each
frame. Service mirroring and status/alert stderr excerpts remain disabled for
these potentially sensitive generations.
Catalog revision 3 adds global `triggers:decrypt` to the bundled `core.admin`
permission set, alongside the other supported disclosure grants. Earlier catalogs
omit this authority. For operators who do not need full administrator access,
assign sensor-scoped `triggers:update` and `triggers:decrypt` grants instead.
The decrypt requirement does not imply that a particular log line contains a
secret; it protects logs from a generation capable of obtaining pack-owned Keys.

## Key values and approved operations

`keys:read` grants metadata access to encrypted keys.
Returning their plaintext requires `keys:read` and `keys:decrypt` on the key's actual owner-qualified ref.
Workers do not enumerate system, pack, or action keys into action input.

Explicit rule, workflow-task, and queue templates resolve only referenced keys.
Resolution checks the active rule owner, workflow executor, or attributed queue requester.
Pack-installed rules declare `input_permission_set_refs` separately from execution
`permission_set_refs`. Deployment captures only Key and Pack read/decrypt grants
from those input sets after validating the registrar's delegation authority.
Enforcements, executions, workflow children, and retries retain that input
authority. Installer freeze or permission-set edits do not replace captured
input grants. Freezing the pack runtime identity stops input delivery.
Input grants do not become execution API permissions. Changing deployed rule
inputs requires the caller to cover its captured input grants.
Retained workflow/default declarations use purpose-qualified input receipts.
Execution config, execution results and workflow variables are separate entities,
even at the same JSON pointer. A render session evaluates the exact admitted
declaration once and retains the evaluator's selected source fields. Supplied
strings remain literal values. Condition proofs remain control dependencies;
they do not claim that a condition's boolean rendered a published value.

An external declared Key input requires independent input-purpose consent.
`POST /api/v1/packs/{pack_ref}/external-input-approvals` takes either an existing
`renderer_execution`, or `policy_revision` with `invocation_binding` before any
renderer exists. Both forms require declaration revision, source path, exact expression, read/decrypt
grants and optional expiry. The issuer must currently cover those grants or
manage permissions. The fixed approval applies only to that declaration, not
selected SDK refs. Its revocation and expiry remain dependencies of propagated
receipts after the original Key read. Human inactivity does not revoke it.
Inspect, replace and revoke these approvals through the existing external
approval controls. Replacement affects future reads, not receipts that depend
on the explicitly revoked predecessor. Input-only approvals cannot be reused
to admit runtime API grants.

An encrypted key requires read and decrypt authority before arbitrary action code receives its value.
Key-derived destination parameters must be marked `secret: true`.

Rules never configure plaintext secret values. Secret-marked `trigger_params`
and `action_params` must contain whole Key templates such as
`"{{ keystore['system.api_token'] }}"`. Secret objects and lists may contain Key
templates at their text leaves, or use one Key template for the entire value.
Literal credentials, mixed text, and non-Key templates in secret destinations
are rejected. Schema compilation prohibits defaults beneath secret markers,
including defaults containing Key templates. API writes and
pack registration use the same compiled-schema check; admission rechecks stored
definitions before rendering. Resolved runtime copies remain encrypted and
retain their original Key provenance. The authoring row stores selectors only.

Approved operations have a different contract.
The JWT signer accepts `keys:use` or `keys:read`, checks an operator profile, and returns a constrained assertion.
The signer keeps the private key inside the API process.
Read permission does not authorize raw private-key retrieval.
The [shared JWT signing guide](../guides/shared-jwt-signing.md) describes profile configuration and action use.

## Recorded secret origins

Execution visibility and entity-level decrypt authorization precede field disclosure.
Each encrypted field records the resolved origin at materialization time.
Key origins include the key ID, canonical ref, owner type, owner identity or ref, and encryption state.
Template records identify the component, input path, and expression that produced the value.

Disclosure checks every recorded origin.
A value that combines two keys requires read authority on both keys and decrypt authority on each encrypted key.
Changing `config.signer_ref` from key A to key B does not change the origins of historical values.
Decrypt authority on B alone cannot disclose a value resolved from A.

Workflow parameter and result references retain their source execution and path.
Source execution checks use the same visibility, ancestry, and decrypt rules as direct execution reads.
Transforms, published variables, and item or batch expansion preserve those references.
Sensitive workflow variables and output-map values stay encrypted at rest.
Action output secrecy follows the immutable admitted `out_schema` and
`output_policy`. Secret inputs, runtime reads, and selected API permission refs
never expand the set of secret output paths. Public fields can contain author-
approved derived summaries; executable/schema publication authority controls
that declaration, and execution callers cannot override it. Source delivery
still requires its original authorization before action code receives a value.

Declared secret outputs conservatively retain applicable secret input/runtime
origins for disclosure. Structured public siblings stay visible even when a
protected sibling's source is unavailable. Sanitized stdout is a public projection;
its encrypted raw original has a separate channel reference and is never stored
as a replacement for that public string. Explicit secret channels require
execution decrypt and recorded-origin access. Input sensitivity alone does not
require decrypt access to a public output channel. Private runtime-log artifact
access controls continue to apply independently of public result projections.

See [Schema driven action output secrecy](../plans/action-output-secret-classification.md)
for the canonical representation, channel defaults, and coordinated development
reset boundary.

For human Access-token runtime-log browsing, safe artifact headers and visible
version summaries are metadata, not grants to disclose a body. Content authority
is evaluated against the exact selected version and its producing execution (or
sensor generation), including all of that content's required recorded sources.
Unrelated versions in the same shared action-level log container neither grant
nor deny access to the selected body. Each selected source graph remains bounded,
and guarded chunks/frames recheck revocation and freshness. Recorded credentials
retain their separate typed-consumer restrictions. See
[Artifact reads](../api/artifact-reads.md) for metadata fields and selection rules.

Workers recheck recorded key origins before restoring secret action parameters.
Local caller-supplied values can pass through unattributed batches without granting key or API authority.
Unavailable source records, unknown provenance, missing bindings, and cycles fail closed.
Older rows without recorded provenance remain redacted and cannot establish authority for secret delivery.

Event-derived values record the original event ID and secret path. Execution
plaintext disclosure requires read/decrypt access to that event and its retained
binding, not merely permission to decrypt the destination execution. Missing or
expired event sources fail closed. Webhook transport keys and supplied headers
use a separate server-owned encrypted metadata contract; trigger-instance
parameters do not classify emitted payloads or transport metadata.
Current pack metadata never substitutes for a missing historical binding.

Queue-derived execution values record the original queue ID, ref, pack ref, item
ID, and path. Recorded execution credentials need read and decrypt authority on
both the surviving item and its recorded parent queue, in addition to execution
visibility and decrypt authority. Payload updates do not change historical
origins. Accepted input receipts retain their original buffers and purpose
authority through independent source retention. Locally supplied queue values
may still flow through unattributed batches without granting Key or execution
API rights.

Schema definitions are non-sensitive metadata available to any authenticated
caller. Type visibility governs pack references, not schema inspection or Key
assignment. Key value updates validate under the retained schema binding.
Changing or rebinding a schema over preserved material requires Key read and
applicable decrypt authority; a caller cannot use schema validation to inspect
encrypted material using update authority alone.

Origin JSON uses the existing `execution_secret_value.source_kind` and `source_ref` columns.
The canonical pre-production contract remains v1.

## Trusted initialization

Operator-owned bootstrap creates a real registrar identity and attributes pack deployment metadata to it.
HTTP bootstrap revokes its temporary integration credential after registration.
The identity remains while packs or rules reference it.
Editable pack metadata, identity attributes, and NULL owners do not establish privileged runtime trust.

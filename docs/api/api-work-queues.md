# Work Queue API

## Definition and item permissions

Queue definition metadata and queued business items use separate RBAC resources:

- `queues:read/create/update/delete` controls queue definitions.
- `queue_items:read/create/update/delete` controls listing, enqueuing, updating, and deleting items inside a queue.

Creating a work queue item requires a `queue_items:create` permission grant for the target queue. Item endpoints authorize against the queue, so grant constraints follow the same resource-scope semantics used elsewhere in RBAC:

| Scope | Grant shape | Meaning |
|-------|-------------|---------|
| Queue-scoped | `{"resource":"queue_items","actions":["create"],"constraints":{"refs":["ops.review"]}}` | Can enqueue items only in queue `ops.review`. |
| Queue ID-scoped | `{"resource":"queue_items","actions":["create"],"constraints":{"ids":[42]}}` | Can enqueue items only in queue id `42`. |
| Pack-scoped | `{"resource":"queue_items","actions":["create"],"constraints":{"pack_refs":["ops"]}}` | Can enqueue items in any queue owned by pack `ops`. |
| System-scoped | `{"resource":"queue_items","actions":["create"]}` | Can enqueue items in public queues. Private/restricted queues need a constrained item grant, execution pack context, or queue-management override. |

Use the most specific grant possible. For pack-owned queues, prefer `refs` when granting access to a single queue and `pack_refs` when granting access to all queues in a pack. Omitting constraints grants access across all queues.

## Queue reference visibility

Work queues have `reference_visibility` and `reference_allowed_pack_refs` fields:

- `public` (default): any pack may target the queue; broad `queue_items:*` grants can operate on items.
- `private`: only the queue's own pack may target it; direct API item operations require a constrained `queue_items:*` grant or queue-management access.
- `restricted`: the queue's own pack and `reference_allowed_pack_refs` may target it; direct API item operations still require a constrained item grant or queue-management access.

List/detail endpoints accept `referencing_pack_ref` for discovery, so UIs can
show queues usable from a selected pack. Item endpoints require an access or
execution credential with authority for the operation on the target queue,
including for public queues. Execution-scoped calls use server-derived execution
pack context.

Trace reports include queue origins only when the corresponding items or
dispatches are visible to the caller. The manual execution label requires a
retained successful execution request audit record. The trace still includes
authorized records when that evidence is pending, expired, or unavailable
within the lookup deadline.

## Step a disabled queue

Turn off **Processing enabled** in the queue detail page and select **Dispatch
next item** or **Dispatch next batch**. The same scoped `queues:update`
permission controls the switch and the step. The step also works when the queue
is closed to new items.

`POST /api/v1/queues/{ref}/step` takes no body and returns `202 Accepted` when
the executor has a step to process. The executor creates one execution using
the queue's normal priority, batching, concurrency, and delay rules, including
the 256-item dispatch limit. Items added after the request wait for a later
step or for automatic processing.
`GET /api/v1/queues/{ref}` reports `manual_dispatch_pending` while the step is
waiting. `manual_dispatch_waiting_for_rollout` reports missing aggregate rollout
evidence for a pending pack-managed step. `manual_dispatch_waiting_for_executor`
reports the absence of a compatible executor with fresh capability evidence.
An executor needs its own fresh report to claim a pending step. Pack-managed
dispatch also requires its current recorded boot identity.
A step returns `409 Conflict` if processing is enabled, no items are ready,
another step is pending, or the required rollout or executor is unavailable.
Re-enabling processing clears a pending step. If the executor finds no
eligible items, it clears the step.
Unclaimed steps survive an executor restart, rollback, or temporary loss of
capability. Queue details show the blocker until a compatible executor
returns. Once the executor leases the work, publication retries and
stale-lease remediation follow the ordinary dispatch lifecycle. An unpublished
lease occupies a dispatch slot until publication succeeds or the lease is
resolved. The supervisor can release the slot once the dispatch reaches the
configured stale threshold, even if publication was denied and the execution
is still requested.
See the [rollback procedure](../../deployment/rollout-admin/README.md#rolling-back-manual-queue-dispatch)
for draining unpublished leases and inventorying pending steps if the API
loses read access to the request table.

## Batch requester grouping

With `batch_mode: batch`, eligible items aggregate across requesters by default.
To keep each requester's items in separate batches, set
`config.dispatch.separate_requesters: true`. Omission or `false` selects
aggregation. Items without enqueue-time requester attribution form their own group
only when separation is enabled. The grouping ID is immutable and survives human
identity deletion; it grants no runtime or inspection authority. Existing items
whose requester was already deleted remain unattributed. Release ID, digest and
the pinned executable snapshot remain batch boundaries,
independently of requester grouping, priorities, and payload coalescing.

```yaml
batch_mode: batch
config:
  dispatch:
    separate_requesters: false
    batch_size:
      source: literal
      value: 16
```

For API-managed queues, choose **Requester grouping** in the queue form, or use:

```bash
attune queue update ops.inbox --requester-grouping separate
attune queue update ops.inbox --requester-grouping aggregate
attune queue show ops.inbox
```

Pack-managed queues use the same field in their queue YAML. Existing API
restrictions on editing pack-managed definitions still apply. API create/update
accept the field inside `config`; detail inspection returns the stored value.
The CLI preserves other configuration fields when changing this setting.

Grouping does not transfer input authority or permission to inspect private
results and logs. Each item keeps its own requester attribution. Recorded queue
admission validates every item's accepted authority independently; contributors'
grants are never combined. Dispatches without recorded authority still require a
single requester for Key resolution and execution API grants. The grouping
control does not bypass coordinated execution-credential readiness checks.

## Dispatch execution permissions

Work queues can also define `permission_set_refs` to control the execution-scoped API token granted to executions dispatched from that queue. Omit or set `permission_set_refs` to `null` to inherit the dispatch action's defaults, set it to `[]` to force no execution API token, or set one or more permission-set refs to grant that exact execution access. API-created queue overrides must be delegable by the caller.

An API-created queue remains ad hoc even when associated with a pack. Human
enqueue to a published action requires `actions:execute` for that action and
delegation of the selected permission refs, in addition to item-create access.
Acceptance pins the target Action invocation, queue dispatch template, action
schema, requester attribution, and input authority. It does not invent a
pack-managed Queue invocation or depend on the queue creator's current IAM.
Single and batch dispatches validate those accepted records, including target
policy revocation. Ad hoc tunables must use literal values on this path. Drain
accepted items before changing dispatch behavior. A recorded execution's enqueue
additionally retains its originating execution admission as a dependency.

Apply `20261104000001_ad_hoc_queue_human_acceptance.sql` and update the API,
executors, workers, and other admission consumers together. Historical pending
items without an accepted dispatch binding need cancellation and a new enqueue.

## Selector-based item maintenance

Administrators can preview and bulk-maintain unprocessed queue items with PostgreSQL SQL/JSONPath selectors:

- `POST /api/v1/queues/{ref}/items/query/preview` returns the total mutable match count plus up to 100 items.
- `POST /api/v1/queues/{ref}/items/query/apply` applies `cancel`, `patch_payload`, or `reprioritize` to matching mutable items.

Selectors evaluate against a JSON document with `payload`, `metadata`, `item_key`, `priority`, `status`, `enqueue_source`, and `attempt_count`. Only mutable pending items (`queued` and `retry`) are selected; leased, completed, failed, cancelled, and dead-lettered items are skipped. `patch_payload` uses a static JSON Merge Patch object and validates every resulting payload against the queue `item_schema` before persisting changes.

The API and CLI accept full PostgreSQL SQL/JSONPath. The web UI defaults to a friendlier condition mode where an administrator enters a predicate such as `@.priority == 50 && @.payload.customer == $customer`; the UI sends it as `$ ? (<predicate>)`. Raw JSONPath mode remains available for advanced path-specific selectors.

Example preview request:

```json
{
  "selector": {
    "path": "$.payload.customer_id ? (@ == $customer_id)",
    "vars": { "customer_id": 123 }
  },
  "limit": 100
}
```

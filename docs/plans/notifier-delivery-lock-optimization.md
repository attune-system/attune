# Notifier delivery lock optimization

## Local workload

The notifier was built from `edcc6c5a` with the local hot-path tracing changes.
The sample used disposable PostgreSQL 18.1 and authenticated Access WebSockets.
Each baseline run generated 324 notifications from committed event, enforcement,
execution, workflow status, queue, and queue-item changes. The one-client run
received all 324 frames. The two-client run received all 648 frames. The clients
shared one Access identity. The trace-tag WebSocket test passed separately.

The two-client baseline produced 144 queue-item delivery samples.

| Queue-item stage | Median | p95 |
| --- | ---: | ---: |
| Full Access authorization at delivery | 4.58 ms | 5.30 ms |
| IAM reads and locks | 1.68 ms | 2.00 ms |
| Final visibility check | 1.46 ms | 2.15 ms |
| Target resolution and row locks | 0.57 ms | 0.86 ms |
| Queue membership locking | 0.35 ms | 0.68 ms |
| Schema advisory lock acquisition | 0.13 ms | 0.31 ms |

The stages overlap. Their timings include SQL execution and round trips, so they
cannot by themselves quantify time spent waiting on a lock. Across the
two-client baseline, socket flush took 29 µs at p95.

### Controlled contention

These trials issued a committed PostgreSQL notification for an existing queue
item while a separate session held the test lock.

- **Schema advisory lock.** In three two-client trials, an exclusive schema
  advisory lock was held for another 120 ms after PostgreSQL reported both
  notifier sessions waiting. The median schema-lock stage reached 126 ms.
  All six frames arrived after release.
- **Queue-item row lock.** In three two-client trials, a queue-item row lock was
  held for another 120 ms after PostgreSQL reported both notifier sessions
  waiting on the blocking transaction ID. The median target-resolution stage
  reached 124 ms. All six frames arrived after release.
- **Connection-pool starvation.** In two four-client trials, an advisory lock
  synchronized four deliveries for one queue-item notification. All four
  sockets closed with code `4401` on each trial. In the instrumented trial,
  PostgreSQL showed all four sessions in the notifier's four-connection pool
  idle in open transactions with no blockers after the advisory lock was
  released. Each delivery needed another connection for the final visibility
  check. In both trials, that stage took about five seconds, matching the
  pool's acquire timeout.

This sample exercises Access delivery with a single identity and does not
establish the production frequency of contention or cover recorded execution
and workload credentials. The raw timings and PostgreSQL session observations
are in the local captures at
`/tmp/attune-notifier-sample.XoRZdL/summary-first-run.json` and
`/tmp/attune-notifier-sample.XoRZdL/summary.json`.

## Recommended work

### 1. Use one database connection per Access delivery

Route the final visibility queries through the transaction that already holds
the current identity, permission, and target locks. Keep the fanout path able
to run its visibility check independently. Carry the transaction through the
repository layer and verify that every helper reached at delivery uses it,
including nested operational visibility and lineage queries. This addresses the
reproduced disconnects and keeps the current authorization boundary at dequeue,
after socket readiness. Inspect lock order and lifetime where a helper issues
its own row lock, since moving from the pool to the transaction can extend that
lock through commit.

- [Access delivery](../../crates/notifier/src/websocket_server/human_delivery.rs)
- [Visibility authorizer](../../crates/notifier/src/websocket_server.rs)
- [Notifier pool configuration](../../crates/notifier/src/service.rs)

### 2. Reuse queue metadata inside the authorization transaction

Queue-item target resolution already reads and locks the item and parent queue.
The visibility code independently loads the item and queue for its authorization
context, then the private-queue predicate loads the queue again. Reuse the
repository-resolved queue metadata for both visibility and authorization where
it contains the required fields. Keep the queue identity derived from the
stored item relation. Preserve the private-queue predicate shared by subscription
admission and delivery, including scoped queue-item grants and pack ownership.
Measure query count and transaction duration before broadening this to other
entity types.

- [Target resolution](../../crates/common/src/repositories/runtime_target.rs)
- [Queue authorization and visibility](../../crates/notifier/src/websocket_server.rs)

### 3. Remove repeated acquisitions and evaluate a narrower lock scope

The Access transaction takes the shared schema-graph advisory lock before IAM
reads, and runtime target resolution takes it again in that transaction.
Queue membership locking also reads and locks the identity row before the Access
path reads and locks it again. Reuse the acquired schema admission and locked
identity row while keeping the acquisition order and the first lock through
commit. Keep the resolver's default graph admission for other callers. The
controlled advisory wait was on the first acquisition, so the measured wait
does not estimate the savings from removing the second round trip. Audit any
narrowing of schema lock scope separately against graph writers and reclamation.

- [Schema advisory locking](../../crates/common/src/repositories/schema_type.rs)
- [Queue membership locking](../../crates/common/src/repositories/iam_ownership.rs)

Socket serialization and fanout tuning are lower priorities for this sample.
Fanout already evaluated one authorization fingerprint per notification in
both baselines. A many-identity workload would be needed to rank fanout changes.

## Independent review

The review confirmed that the pool fix has the strongest evidence. The source
shows opportunities to reuse queue metadata and deduplicate lock acquisitions.
The local sample cannot rank the savings of those two changes.

- Cover every database-backed Access visibility branch. Reuse the
  connection-capable event visibility query and the existing enforcement
  visibility predicate. Keep execution lineage SQL in the repository layer.
  The notifier denies when a parent is missing in its first 64 lookups, while
  the historical repository projection stops at the last surviving ancestor.
  Preserve the notifier's denial behavior and reject cycles. Keep recorded
  and workload credential paths outside this change.
- Managed-queue visibility takes a role membership row lock of its own. Under
  PostgreSQL's default isolation, a membership added between statements may
  become visible after the target lock is acquired. Preserve the early
  membership fence and audit subsequent acquisitions against graph and queue
  writers. Propagate query errors explicitly, including errors from the inquiry
  creator lookup, so a failed query cannot fall through to an allow decision.
- Queue metadata reuse can share the repository projection needed for the
  connection fix. Measure the query savings separately. The current resolver
  returns item-oriented metadata. Delivery also needs the stored parent queue
  ID and reference, reference visibility, and the distinction between pack
  association and managing ownership.

Filtered event visibility now uses the notification's `(id, created)` pair at
fanout and delivery. A qualified enforcement supplies rule visibility only
to the event with its recorded creation timestamp. Legacy
links lacking a timestamp remain ambiguous when multiple events share the
ID. Tests cover these cases and missing or malformed notification timestamps.
Queue subscription admission now supplies the socket's identity
attributes, like fanout. Delivery reloads the attributes under the current IAM
locks. The four-socket test uses an attribute-conditioned private-queue grant.

Access transactions acknowledge commit or rollback before returning their
connection. Cancellation disposes the session. PostgreSQL can continue running
a statement after disconnect, so a five-second transaction-local statement
deadline bounds server-side work. The cancellation test keeps the target
blocker held while a graph writer acquires admission and the notifier serves a
control frame. Control frames use IAM alone and skip graph admission.
Notifications retain graph admission through their visibility decision.

## Acceptance tests

1. Reproduce the former starvation case with four real Access WebSockets and
   the default four-connection pool. Wait until PostgreSQL confirms all four
   delivery transactions are blocked on the advisory lock. Release it and verify
   all four receive the frame within a bounded deadline shorter than the pool
   acquire timeout. Verify each socket answers a WebSocket ping and delivers an
   application response through the checked writer. Include a private managed
   queue and exercise each database-backed Access branch with a one-connection
   pool to catch nested checkouts.
2. Confirm fanout has enqueued the frame, then revoke the grant or freeze the
   identity before delivery authorization. Require a `4401` close and no frame.
   Cover both direct and role-derived grants, plus pack-owner membership
   for queue delivery. Verify that revocation waits when delivery already holds
   the relevant lock and that the next frame is denied. Keep an authorized
   control and test private-queue subscription and delivery parity, association-only
   pack ownership, stale copied queue references, and missing targets.
3. Check lock ordering with concurrent graph and queue writers. Inject a
   visibility query failure and cancel a delivery during a lock wait. Keep
   the row blocker held while a separate writer takes exclusive graph admission
   and the working pool serves another query.
4. Rerun the same local workload before and after each optimization. Record
   delivered frames, disconnects, per-stage timings, transaction duration, and
   query counts for queue-item delivery. Use PostgreSQL wait observations for
   contention claims.

## Combined implementation replay

A fresh PostgreSQL replay of the tracing baseline reproduced four `4401`
closes. With the connection, metadata, and lock deduplication changes together,
all four frames arrived and every socket stayed open. Both builds delivered
all 324 single-client frames and 648 two-client frames. In the two-client
run, median queue-item Access authorization fell from 4.67 ms to 2.54 ms
across 144 samples per build.

For the replay's ad hoc queue item, statement logs showed ten application
statements inside the old delivery transaction, followed by four visibility
queries through the pool. The new path issued seven application statements
inside its transaction, including visibility. The timings reflect the
combined change on this workload. The new queue target stage also moves a
managed pack metadata lock into final visibility, so the authorization total
is the comparable measure for managed queues.

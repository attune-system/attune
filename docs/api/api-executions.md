# Execution Management API

This document describes the Execution Management API endpoints for the Attune automation platform.

## Overview

Executions represent the runtime instances of actions being performed. The Execution Management API provides observability into the automation system, allowing you to track action executions, monitor their status, analyze results, and understand system activity.

**Base Path:** `/api/v1/executions`

## Data Model

### Execution

```json
{
  "id": 1,
  "action": 5,
  "action_ref": "slack.send_message",
  "config": {
    "channel": "#alerts",
    "message": "Error detected in production"
  },
  "parent": null,
  "enforcement": 3,
  "executor": 1,
  "status": "completed",
  "result": {
    "message_id": "1234567890.123456",
    "success": true
  },
  "created": "2024-01-13T10:00:00Z",
  "updated": "2024-01-13T10:00:05Z"
}
```

### Execution Summary (List View)

```json
{
  "id": 1,
  "action_ref": "slack.send_message",
  "status": "completed",
  "parent": null,
  "enforcement": 3,
  "created": "2024-01-13T10:00:00Z",
  "updated": "2024-01-13T10:00:05Z"
}
```

### Execution Status Values

- **`requested`** - Execution has been requested but not yet scheduled
- **`scheduling`** - Execution is being scheduled to a worker
- **`scheduled`** - Execution has been scheduled and queued
- **`running`** - Execution is currently in progress
- **`completed`** - Execution finished successfully
- **`failed`** - Execution failed with an error
- **`canceling`** - Execution is being cancelled
- **`cancelled`** - Execution was cancelled
- **`timeout`** - Execution exceeded time limit
- **`abandoned`** - Execution was abandoned (worker died, etc.)

## Endpoints

### List All Executions

Retrieve a paginated list of executions with optional filters.

**Endpoint:** `GET /api/v1/executions`

**Query Parameters:**
- `page` (integer, optional): Page number (default: 1)
- `per_page` (integer, optional): Items per page (default: 20, max: 100)
- `status` (string, optional): Filter by execution status
- `action_ref` (string, optional): Filter by action reference
- `pack_name` (string, optional): Filter by pack name
- `result_contains` (string, optional): Search in result JSON (case-insensitive substring match)
- `enforcement` (integer, optional): Filter by enforcement ID
- `parent` (integer, optional): Filter by parent execution ID

**Response:** `200 OK`

```json
{
  "data": [
    {
      "id": 1,
      "action_ref": "slack.send_message",
      "status": "completed",
      "parent": null,
      "enforcement": 3,
      "created": "2024-01-13T10:00:00Z",
      "updated": "2024-01-13T10:00:05Z"
    }
  ],
  "pagination": {
    "page": 1,
    "page_size": 20,
    "total_items": 1,
    "total_pages": 1
  }
}
```

**Examples:**

```bash
# List all executions
curl http://localhost:3000/api/v1/executions

# Filter by status
curl http://localhost:3000/api/v1/executions?status=completed

# Filter by action
curl http://localhost:3000/api/v1/executions?action_ref=slack.send_message

# Filter by pack
curl http://localhost:3000/api/v1/executions?pack_name=core

# Search in execution results
curl http://localhost:3000/api/v1/executions?result_contains=error

# Multiple filters with pagination
curl http://localhost:3000/api/v1/executions?pack_name=monitoring&status=failed&result_contains=timeout&page=2&per_page=50
```

---

### Get Execution by ID

Retrieve detailed information about a specific execution.

**Endpoint:** `GET /api/v1/executions/:id`

**Path Parameters:**
- `id` (integer): Execution ID

**Query Parameters:**

- `include_secret_values` (boolean, optional, default `false`): Explicitly request
  authorized disclosure of protected parameters, structured result fields, and
  original output channels. Requires execution visibility, decrypt permission,
  and authorization for the value's recorded origins.

The ordinary response keeps public output fields visible and replaces only
schema-secret values with redaction markers. Secret parameters and runtime API
reads do not themselves classify output as secret. Classification uses the
execution's immutable `out_schema` and `output_policy` binding; later action
edits do not change it. See [action output secrecy](../action-output-secrecy.md).

Execution detail responses use `Cache-Control: private, no-store`.

With disclosure enabled, authorized structured values are restored in `config`
and `result`. Original protected channels are returned separately in
`revealed_output_channels`, keyed by `stdout`, `stderr`, or `error`. A sanitized
`result.stdout` remains the public projection: clients must not replace it with
its private original in a shared cache.

A `200` response can still contain redaction markers when a particular value's
origins are no longer available or authorized. An absent original channel is not
proof that its public projection contains no secrets. Missing permission to make
a disclosure request returns `403`; an ordinary redacted read remains available
with the appropriate read permission.

CLI users can request disclosure with
`attune execution show ID --include-secret-values` or
`attune execution result ID --decrypt`. Local stdio MCP callers use
`executions_export` with an explicit `output_file`. Inline `executions_get`
stays redacted. See
[CLI and MCP disclosure](../cli/cli.md#file-only-execution-disclosure-through-mcp).

**Response:** `200 OK`

```json
{
  "data": {
    "id": 1,
    "action": 5,
    "action_ref": "slack.send_message",
    "config": {
      "channel": "#alerts",
      "message": "Error detected in production"
    },
    "parent": null,
    "enforcement": 3,
    "executor": 1,
    "status": "completed",
    "result": {
      "message_id": "1234567890.123456",
      "success": true
    },
    "created": "2024-01-13T10:00:00Z",
    "updated": "2024-01-13T10:00:05Z"
  }
}
```

**Errors:**
- `404 Not Found`: Execution with the specified ID does not exist

---

### List Workflow Cache Iterations

Retrieve safe operational status for native cache iterations belonging to a
workflow execution. The caller must be authorized to read the execution.

**Endpoint:** `GET /api/v1/executions/:id/workflow-cache-iterations`

**Path Parameters:**
- `id` (integer): Top-level workflow execution ID

**Response:** `200 OK`

```json
{
  "data": [
    {
      "task_name": "process_users",
      "namespace_id": 42,
      "generation_id": 73,
      "state": "scanning",
      "scanned_count": 1200,
      "dispatched_count": 48,
      "page_size": 100,
      "batch_size": 25,
      "concurrency": 4,
      "created": "2026-08-05T10:00:00Z",
      "updated": "2026-08-05T10:00:05Z",
      "completed_at": null,
      "error_summary": null
    }
  ]
}
```

The response deliberately omits the scan cursor, cache entries, external IDs,
and values. `error_summary` is bounded. Valid states are `scanning`,
`completed`, `failed`, and `cancelled`.

**Errors:**
- `401 Unauthorized`: Authentication is missing or invalid
- `403 Forbidden`: The execution is not visible to the caller
- `404 Not Found`: Execution with the specified ID does not exist

---

### List Executions by Status

Retrieve all executions with a specific status.

**Endpoint:** `GET /api/v1/executions/status/:status`

**Path Parameters:**
- `status` (string): Execution status (lowercase)
  - Valid values: `requested`, `scheduling`, `scheduled`, `running`, `completed`, `failed`, `canceling`, `cancelled`, `timeout`, `abandoned`

**Query Parameters:**
- `page` (integer, optional): Page number (default: 1)
- `per_page` (integer, optional): Items per page (default: 20, max: 100)

**Response:** `200 OK`

**Examples:**

```bash
# Get all running executions
curl http://localhost:3000/api/v1/executions/status/running

# Get all failed executions
curl http://localhost:3000/api/v1/executions/status/failed

# Get completed executions with pagination
curl http://localhost:3000/api/v1/executions/status/completed?page=1&per_page=50
```

**Errors:**
- `400 Bad Request`: Invalid status value

---

### List Executions by Enforcement

Retrieve all executions that were triggered by a specific rule enforcement.

**Endpoint:** `GET /api/v1/executions/enforcement/:enforcement_id`

**Path Parameters:**
- `enforcement_id` (integer): Enforcement ID

**Query Parameters:**
- `page` (integer, optional): Page number (default: 1)
- `per_page` (integer, optional): Items per page (default: 20, max: 100)

**Response:** `200 OK`

**Example:**

```bash
curl http://localhost:3000/api/v1/executions/enforcement/42
```

---

### Get Execution Statistics

Retrieve aggregate statistics about executions.

**Endpoint:** `GET /api/v1/executions/stats`

**Response:** `200 OK`

```json
{
  "data": {
    "total": 1523,
    "completed": 1420,
    "failed": 45,
    "running": 12,
    "pending": 28,
    "cancelled": 15,
    "timeout": 2,
    "abandoned": 1
  }
}
```

**Description:**
- `total`: Total number of executions (limited to most recent 1000)
- `completed`: Executions that finished successfully
- `failed`: Executions that failed with errors
- `running`: Currently executing
- `pending`: Requested, scheduling, or scheduled
- `cancelled`: Cancelled by user or system
- `timeout`: Exceeded time limit
- `abandoned`: Worker died or lost connection

**Example:**

```bash
curl http://localhost:3000/api/v1/executions/stats
```

---

### Preview and confirm workflow recovery

Use an Access token to send `POST /api/v1/executions/{id}/workflow-recovery/preview`
with an empty JSON object. The preview identifies one eligible starting task,
completed results that can be reused, the pinned releases, and any attempts that
require acknowledgement. It returns an eligibility reason when recovery is unavailable.

An eligible failed or cancelled delegated workflow can resume from a terminal
unsuccessful task, including one that was cancelled after it started. Attune
checks the retained attempt history and requires a closed producer fence for
claimed attempts. A claimed unsuccessful attempt may already have affected an
external system. The preview lists those attempts and the operator can confirm
the retry based on the retained history. If a child finishes successfully
during cancellation, recovery can reuse its validated result when its successor
never dispatched.

A pinned external reconciliation policy still requires worker settlement and
signed provider evidence. Managed queue handoffs also retain the launch and stop
checks described below.

Preview recovery on the outer workflow to continue a cancelled or failed
delegated subworkflow invoked by a static action task. The linked subworkflow
starts from its own unfinished task with its saved inputs and completed
results. The preview shows nested task paths and any attempts that may have
already produced effects. Each level needs readable retained history and
pinned releases. Recovery supports up to eight levels of nested calls within
its existing attempt budget. A nested continuation requires a graph without
cache scans or signed reconciliation policies.

The original owner or an operator with scoped `executions:recover` permission
on the source can confirm a delegated recovery at
`POST /api/v1/executions/{id}/workflow-recovery`. The owner must retain Execute
permission and the original grant selection. Recorded recovery requires scoped
Recover permission. All operators need read access to the required history.
The audit entry records the confirming operator separately from the run's
authority.

Send the preview's `selected_task` as `task`, the `preview_token`, the
`idempotency_key`, and the IDs of acknowledged replay attempts in
`acknowledged_attempts`. For a parallel start, `selected_task` identifies the
first task in the preview's stable order. Every task with a non-null `startup_retry_count`
starts in the same admission and needs acknowledgement for its listed replay
attempts. A successful confirmation returns HTTP 201 with the
linked `execution_id`. Retrying the same confirmation returns that ID with HTTP 200
when the caller can still see the linked execution.

If the linked run fails or is cancelled, preview recovery on that run. Attune reuses results
from earlier runs and tasks completed in the failed recovery. A fresh preview
includes uncertain attempts from across the retained chain. The lineage
endpoint can return both `recovered_from` and `recovered_by` when both links
are visible to the caller. This repeat path requires the historical evidence
and original recovery authority to remain available.

An ad hoc rule occurrence, including a scheduled occurrence, can recover if its
original dispatch saved a human-delegated match selection. The linked run uses
that occurrence's saved inputs, pinned releases and grants after schedule edits
or disablement. Retiring the original rule or revoking its sponsorship prevents
a new recovery. A recorded root can recover at its pinned entry if it failed
or was cancelled before initialization. An initialized recorded root can also
recover after cancellation if its only admitted entry child was never claimed
by a worker. The linked run retains the original policy and accepted inputs.
Recorded tasks with external named-type dependencies require retained type pins
and are currently ineligible.
A managed queue workflow with one static entry can recover while all of its
original items are leased. The source can stop before initialization or cancel
after admitting its sole entry child. For a claimed child, Attune checks the
recorded launch decision and a closed runtime-read fence. If launch was
authorized, it also requires a stop observation from the exact worker attempt.
Claimed entries require the direct worker launch protocol.
If the action may have run, confirmation requires an
acknowledgement of its possible effects. A claimed task that may have run under
a signed reconciliation policy remains ineligible for this queue handoff.
Confirmation transfers the single
item or the whole batch to the linked execution with a new acknowledgement token
and preserves the original deadline and each attempt count. A batch gets a
new receipt for the replacement dispatch. The preview returns the deadline in
`queue_lease_expires_at`. Every member must still be leased when the first
child is admitted. Ad hoc queue dispatches are ineligible.

In eligible workflows, `publish` directives in the remaining tasks run
normally. To reuse a completed publishing step, Attune must have captured the
exact public variable state when it applied the transition. Missing or protected
checkpoints make that recovery boundary ineligible. A static fork can recover
several terminal failed branches in one linked run. Threshold and conditional
joins use retained evidence of applied outcomes and triggering transitions.
A successful join that already ran is reused. A fresh iteration can initialize
in the remaining suffix. A failed or cancelled `with_items` task can start from
its saved public membership when its ordinal and retry history is complete.
Failed iterations also require a recorded aggregate outcome. Attune reuses
settled successful items with validated public results and starts remaining
items in their original order. The operator acknowledges possible effects for
the items being retried. When a pinned reconciliation policy applies, Attune
requires a signed statement for every uncertain attempt. A verified success can
supply the result for one item or a whole batch.

The preview gives the starting and reused batch counts in `startup_batch_count`
and `reused_batch_count`. An iteration attempt has a zero-based `item_index`,
which identifies the item or whole batch being acknowledged. Recovery farther
downstream can reuse a completed iteration when its committed outcome proves
both its named task result and the result that drove the transition. A publishing
iteration also needs its public transition checkpoint. A completed cache scan
can be reused when its settled batch successes account for the sealed snapshot.
If the pinned task policy requires reconciliation, an earlier claimed failure
requires settlement and a signed `not_applied` outcome. Several batches or a
successful retry require the recorded transition attempt. A publishing edge
into an ordinary successor also requires its public checkpoint
from that same attempt. Admission preserves the separate
`result()` and named task values. When the attempts differ, preview exposes
the first through `transition_execution_id` and `transition_output_paths`.
The linked run and later recoveries can use those values after cache reclamation
while the contributing execution evidence remains available.

A failed or cancelled cache scan can continue at its first unfinished batch while
the original generation is readable. Earlier successes advance the starting
cursor. Later successes retain their original ordinals and are skipped after
their membership is checked. For such a scan, the highest ordinal supplies the
named task result, and the completion that advances the scan supplies `result()`.
The platform verifies every attempt from the
initial dispatch through the terminal retry. The preview warns about possible
effects from claimed unsuccessful attempts. When a pinned task policy requires
reconciliation, these attempts need settlement and signed evidence.
A verified success can supply a whole batch's schema-bound public result.
Replay and earlier failures of reused batches require a signed `not_applied`
outcome. If the signed successes and retained results cover the entire sealed
snapshot, the linked run starts at the ordinary successor or completes if the
scan is final. The highest newly verified ordinal supplies `result()`, and the
last ordinal overall supplies the named result. Confirmation saves those
views, so startup can apply the transition after the snapshot is reclaimed.

This supports a linear delegated workflow with a literal workflow-pack cache
namespace and the `standard` permission set. Batch inputs and dispatch settings
must be independent of the completion callback. When the linked run has batches
left to dispatch, confirmation pins the exact generation. Startup rechecks
cache access, membership, and admitted public inputs and requires an available
scan slot. It continues on the admitted snapshot if a different generation
becomes active. A later confirmation that needs to resume scanning requires the
same generation to be readable when it acquires its new pin.

For an eligible closed inquiry wait, the preview lists the original inquiry
creator with the `approval_request_reissued` acknowledgement reason. Recovery
reruns that creator so it can request a new decision in the linked run.
This includes a released wait whose guarded action failed or was cancelled.
The preview warns if the original guard may have acted. If its pinned policy
requires reconciliation, each claimed unsuccessful attempt needs settlement
and a signed `not_applied` outcome before replay. The linked run waits for a
response to the new inquiry.
If the guarded action already completed successfully, later work can recover
using that completed result and its original public inquiry response.

#### Signed external reconciliation

Declare `recovery_policies` in the pinned workflow definition. The key under it
is the task name. `operation_input` is a JSON Pointer into the task's materialized
public inputs. `public_key` is the base64url encoding of the verifier's 32-byte
Ed25519 public key, without padding.

```yaml
recovery_policies:
  charge:
    account: billing-production
    operation_input: /payment_id
    public_key: <Ed25519-public-key>
```

A preview with `reconciliation_required` returns `reconciliation_challenges`
with `execution_id`, `challenge`, `account` and `operation` for each required
attempt. An iteration challenge also includes the zero-based `item_index` of
the item or whole batch. The trusted verifier checks the final provider outcome
for each exact account and operation after receiving the challenge. It issues a JSON statement
with `challenge`, `account`, `operation`, `issued_at` and `expires_at` as Unix
seconds, and `outcome`. A statement is valid for at most 15 minutes.
Earlier uncertain attempts of a reused task also need verified outcomes if its
policy requires reconciliation.

- An `outcome` of `{"status":"not_applied"}` certifies that the attempt produced
  no effect and the operation cannot still take effect from that attempt.
- An `outcome` of `{"status":"succeeded","data":{...}}` supplies public data
  for the task's pinned structured output schema. Use an array of records for
  JSONL output. In a linear workflow, Attune applies the verified task's success
  transition and its publishes before dispatching the successor. A verified final
  task applies any terminal publish and completes the linked run using the pinned
  workflow output map.

For `with_items`, each signed outcome covers one entire dispatched item or
batch. Recovery can reuse verified results for some ordinals and replay the
remaining ordinals. When verified results cover every pending ordinal, the
iteration can advance to an ordinary successor or complete at the end of the
workflow. Its highest newly verified ordinal supplies `result()` for that
transition. The highest ordinal overall supplies `task.<name>`.

The verifier signs the ASCII string `attune:workflow-recovery:outcome:v1`, a
single zero byte, and the exact JSON statement bytes in that order. Encode
the statement and raw signature separately as unpadded base64url and join
them with `.`. Submit these strings in the `reconciliation` array in the
preview request, and send the same array with the resulting confirmation.
Attune verifies every required statement and allows a single disposition to
commit for the source run.

## Use Cases

### Monitoring Active Executions

Track what's currently running in your automation system:

```bash
# Get all running executions
curl http://localhost:3000/api/v1/executions/status/running

# Get scheduled executions waiting to run
curl http://localhost:3000/api/v1/executions/status/scheduled
```

### Debugging Failed Executions

Investigate failures to understand and fix issues:

```bash
# List all failed executions
curl http://localhost:3000/api/v1/executions/status/failed

# Get details of a specific failed execution
curl http://localhost:3000/api/v1/executions/123

# Filter failures for a specific action
curl http://localhost:3000/api/v1/executions?status=failed&action_ref=aws.ec2.start_instance
```

### Tracking Rule Executions

See what actions were triggered by a specific rule enforcement:

```bash
# Get all executions for an enforcement
curl http://localhost:3000/api/v1/executions/enforcement/42
```

### System Health Monitoring

Monitor overall system health and performance:

```bash
# Get aggregate statistics
curl http://localhost:3000/api/v1/executions/stats

# Check for abandoned executions (potential worker issues)
curl http://localhost:3000/api/v1/executions/status/abandoned

# Monitor timeout rate
curl http://localhost:3000/api/v1/executions/status/timeout
```

### Workflow Tracing

Follow execution chains for complex workflows:

```bash
# Get parent execution
curl http://localhost:3000/api/v1/executions/100

# Find child executions
curl http://localhost:3000/api/v1/executions?parent=100
```

---

## Execution Lifecycle

Understanding the execution lifecycle helps with monitoring and debugging:

```
1. requested   → Action execution requested
2. scheduling  → Finding available worker
3. scheduled   → Assigned to worker, queued [HANDOFF TO WORKER]
4. running     → Currently executing
5. completed   → Finished successfully
   OR
   failed      → Error occurred
   OR
   timeout     → Exceeded time limit
   OR
   cancelled   → User/system cancelled
   OR
   abandoned   → Worker lost
```

### State Ownership Model

Execution state is owned by different services at different lifecycle stages:

**Executor Ownership (Pre-Handoff):**
- `requested` → `scheduling` → `scheduled`
- Executor creates and updates execution records
- Executor selects worker and publishes `execution.scheduled`
- **Handles cancellations/failures BEFORE handoff** (before `execution.scheduled` is published)

**Handoff Point:**
- When `execution.scheduled` message is **published to worker**
- Before handoff: Executor owns and updates state
- After handoff: Worker owns and updates state

**Worker Ownership (Post-Handoff):**
- `running` → `completed` / `failed` / `cancelled` / `timeout` / `abandoned`
- Worker updates execution records directly
- Worker publishes status change notifications
- **Handles cancellations/failures AFTER handoff** (after receiving `execution.scheduled`)
- Worker only owns executions it has received

**Orchestration (Read-Only):**
- Executor receives status change notifications for orchestration
- Triggers workflow children, manages parent-child relationships
- Does NOT update execution state after handoff

### State Transitions

**Normal Flow:**
```
requested → scheduling → scheduled → [HANDOFF] → running → completed
  └─ Executor Updates ─────────┘      └─ Worker Updates ─┘
```

**Failure Flow:**
```
requested → scheduling → scheduled → [HANDOFF] → running → failed
  └─ Executor Updates ─────────┘      └─ Worker Updates ──┘
```

**Cancellation (depends on handoff):**
```
Before handoff:
  requested/scheduling/scheduled → cancelled
  └─ Executor Updates (worker never notified) ──┘

After handoff:
  running → canceling → cancelled
           └─ Worker Updates ──┘
```

**Timeout:**
```
scheduled/running → [HANDOFF] → timeout
                                └─ Worker Updates
```

**Abandonment:**
```
scheduled/running → [HANDOFF] → abandoned
                                └─ Worker Updates
```

**Key Points:**
- Only one service updates each execution stage (no race conditions)
- Handoff occurs when `execution.scheduled` is **published**, not just when status is set to `scheduled`
- If cancelled before handoff: Executor updates (worker never knows execution existed)
- If cancelled after handoff: Worker updates (worker owns execution)
- Worker is authoritative source for execution state after receiving `execution.scheduled`
- Status changes are reflected in real-time via notifications

---

## Data Fields

### Execution Fields

| Field | Type | Description |
|-------|------|-------------|
| `id` | integer | Unique execution identifier |
| `action` | integer | Action ID (null for ad-hoc executions) |
| `action_ref` | string | Action reference identifier |
| `config` | object | Execution configuration/parameters |
| `parent` | integer | Parent execution ID (for nested executions) |
| `enforcement` | integer | Rule enforcement that triggered this execution |
| `executor` | integer | Worker/executor that ran this execution |
| `status` | string | Current execution status |
| `result` | object | Execution result/output |
| `created` | datetime | When execution was created |
| `updated` | datetime | Last update timestamp |

### Config Field

The `config` field contains the parameters passed to the action:

```json
{
  "config": {
    "url": "https://api.example.com",
    "method": "POST",
    "headers": {
      "Authorization": "Bearer token123"
    },
    "body": {
      "message": "Alert!"
    }
  }
}
```

### Result Field

For worker process runtimes, `result.duration_ms` measures process execution
through child wait completion, including stdin delivery and timeout/cancellation
termination. It excludes post-exit log draining, uploads, and sealing. Execution
lifecycle timestamps also include preparation and terminal-result persistence;
use them for time spent in the Running state. Workflow elapsed time measures
orchestration rather than an OS process.

For API-backed delegated process logs, completion follows bounded capture,
classified result persistence, and an encrypted worker-spool handoff. Upload and
sealing run asynchronously. Shared-file and recorded-action delivery retain their
existing settlement order. See [runtime log operations](../deployment/runtime-log-verification.md).

Execution detail responses include `log_delivery.stdout` and `log_delivery.stderr`.
Each reports `state` (`empty`, `finalizing`, `ready`, `incomplete`, or `unknown`),
immutable version/stream IDs when available, a revision and deadline when custody
exists, and a retry hint while finalizing. This is independent of `status` and the
frozen `result`: a completed action can have finalizing or incomplete logs.

Clients should keep open log subscriptions until verified EOF, or retry a finite
read of the same immutable version after HTTP 409 `LOG_FINALIZING` and `Retry-After`.
Do not retry a mutable latest selector into another execution. Stop on access
denial or `LOG_INCOMPLETE`; a client wait timeout alone is not proof of log loss.
The UI and CLI use a bounded 65-second delivery wait. MCP `executions_get` exposes
the same delivery projection without waiting for logs.

The `result` field contains the output from the action execution:

```json
{
  "result": {
    "status_code": 200,
    "response_body": {
      "success": true,
      "id": "msg_12345"
    },
    "duration_ms": 234
  }
}
```

For failed executions, result typically includes error information:

```json
{
  "result": {
    "error": "Connection timeout",
    "error_code": "ETIMEDOUT",
    "stack_trace": "..."
  }
}
```

---

## Query Patterns

### Time-Based Queries

While not directly supported by the API, you can filter results client-side:

```bash
# Get recent executions (server returns newest first)
curl http://localhost:3000/api/v1/executions?per_page=100

# Then filter by timestamp in your application
```

### Action Performance Analysis

```bash
# Get all executions for a specific action
curl http://localhost:3000/api/v1/executions?action_ref=slack.send_message

# Check success rate
curl http://localhost:3000/api/v1/executions?action_ref=slack.send_message&status=completed
curl http://localhost:3000/api/v1/executions?action_ref=slack.send_message&status=failed
```

### Enforcement Tracing

```bash
# Get the enforcement details first
curl http://localhost:3000/api/v1/enforcements/42

# Then get all executions triggered by it
curl http://localhost:3000/api/v1/executions/enforcement/42
```

---

## Best Practices

### 1. Polling for Status Updates

When waiting for execution completion:

```bash
# Poll every few seconds
while true; do
  status=$(curl -s http://localhost:3000/api/v1/executions/123 | jq -r '.data.status')
  echo "Status: $status"
  if [[ "$status" == "completed" || "$status" == "failed" ]]; then
    break
  fi
  sleep 2
done
```

**Better approach:** Use WebSocket notifications (via Notifier service) instead of polling.

### 2. Monitoring Dashboard

Build a real-time dashboard:

```bash
# Get current statistics
curl http://localhost:3000/api/v1/executions/stats

# Get active executions
curl http://localhost:3000/api/v1/executions/status/running

# Get recent failures
curl http://localhost:3000/api/v1/executions/status/failed?per_page=10
```

### 3. Debugging Workflow

When investigating issues:

1. Check statistics for anomalies
2. Filter by failed status
3. Get execution details
4. Check result field for error messages
5. Trace back to enforcement and rule
6. Check action configuration

### 4. Performance Monitoring

Track execution patterns:

- Monitor worker process duration via `result.duration_ms`; use `started_at` and
  `completed_at` for execution lifecycle latency (`created` also includes queueing)
- Track failure rates by status counts
- Identify slow actions by filtering and analyzing durations
- Monitor timeout frequency to adjust limits

### 5. Cleanup and Archival

Executions accumulate over time. Plan for:

- Regular archival of old executions
- Retention policies based on status
- Separate storage for failed executions (debugging)
- Aggregated metrics for long-term analysis

---

## Limitations

### Current Limitations

1. **Read-Only API**: Currently, executions cannot be created or modified via API. They are created by the executor service when rules trigger.

2. **No Direct Cancellation**: Cancellation endpoint not yet implemented. Will be added in future release.

3. **Limited History**: List endpoint returns most recent 1000 executions from repository.

4. **Client-Side Filtering**: Some filters (action_ref, parent) are applied client-side rather than in database.

5. **No Time Range Queries**: Cannot directly query by time range. Results are ordered by creation time (newest first).

### Future Enhancements

Planned improvements:

- **Cancellation**: `POST /api/v1/executions/:id/cancel` - Cancel a running execution
- **Retry**: `POST /api/v1/executions/:id/retry` - Retry a failed execution
- **Database-Level Filtering**: Move all filters to SQL queries for better performance
- **Time Range Queries**: Add `created_after` and `created_before` parameters
- **Aggregations**: More detailed statistics and analytics
- **Bulk Operations**: Cancel multiple executions at once
- **Execution Logs**: Stream execution logs via WebSocket
- **Export**: Export execution history to CSV/JSON

---

## Error Responses

### 404 Not Found

Execution does not exist:

```json
{
  "error": "Execution with ID 999 not found",
  "status": 404
}
```

### 400 Bad Request

Invalid status value:

```json
{
  "error": "Invalid execution status: invalid_status",
  "status": 400
}
```

---

## Integration Examples

### JavaScript/Node.js

```javascript
// Get execution statistics
async function getExecutionStats() {
  const response = await fetch('http://localhost:3000/api/v1/executions/stats');
  const data = await response.json();
  console.log(`Total: ${data.data.total}, Failed: ${data.data.failed}`);
}

// Monitor execution completion
async function waitForExecution(executionId) {
  while (true) {
    const response = await fetch(`http://localhost:3000/api/v1/executions/${executionId}`);
    const data = await response.json();
    
    if (data.data.status === 'completed') {
      console.log('Execution completed!', data.data.result);
      return data.data.result;
    } else if (data.data.status === 'failed') {
      throw new Error(`Execution failed: ${JSON.stringify(data.data.result)}`);
    }
    
    await new Promise(resolve => setTimeout(resolve, 2000));
  }
}
```

### Python

```python
import requests
import time

# Get failed executions
def get_failed_executions():
    response = requests.get('http://localhost:3000/api/v1/executions/status/failed')
    data = response.json()
    return data['data']

# Wait for execution
def wait_for_execution(execution_id, timeout=300):
    start_time = time.time()
    while time.time() - start_time < timeout:
        response = requests.get(f'http://localhost:3000/api/v1/executions/{execution_id}')
        data = response.json()
        status = data['data']['status']
        
        if status == 'completed':
            return data['data']['result']
        elif status == 'failed':
            raise Exception(f"Execution failed: {data['data']['result']}")
        
        time.sleep(2)
    
    raise TimeoutError(f"Execution {execution_id} did not complete within {timeout}s")
```

---

## Related Documentation

- [Action Management API](./api-actions.md)
- [Rule Management API](./api-rules.md)
- [Enforcement API](./api-enforcements.md)
- [Worker Service](./worker-service.md)
- [Executor Service](./executor-service.md)

---

**Last Updated:** January 13, 2026

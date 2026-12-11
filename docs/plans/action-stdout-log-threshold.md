# Action stdout log threshold

Status — Implementation plan, revised after GPT-6.2 Astra design review.

Attune will keep small action stdout in the execution result and skip creating
its `stdout.log` artifact. The deployment default is **4 KiB**, and actions can
set a threshold up to **1 MiB**. Every nonempty stderr stream, including
whitespace-only output, creates a `stderr.log` artifact from its first byte.
Silent streams create no artifacts. This applies to subprocess actions run by
workers, agents, and API-only action managers, including workflow child actions.
Workflow activity logs and sensor logs have separate producers and policies.
[Current execution log allocation](../deployment/runtime-log-verification.md#execution-log-allocation)

## Configuration and admission

Set the deployment default in the application configuration.

```yaml
default_stdout_log_inline_max_bytes: 4096
```

Set an override in an action's metadata, for example `actions/report.yaml`.

```yaml
stdout_log_inline_max_bytes: 1048576
```

| Value | Behavior |
| --- | --- |
| Action field omitted | Inherit the deployment default. |
| `0` | Allocate `stdout.log` on the first byte. Use this for immediate live tailing or for actions that rely on a downloadable artifact. |
| `1`–`1048576` | Use the existing result channel for eligible stdout through this many raw bytes, inclusive. Allocate `stdout.log` on the next byte or when the buffered output cannot be kept losslessly. |

- Validate the integer range `0`–`1048576` in application configuration, pack
  validation and registration, and the action API. Persist the optional action
  override through the action repository. Managed actions declare it in the
  published pack metadata. Ad hoc actions use the action create and update API
  and the Configure Action UI. Omitting the field in an update leaves the
  current override in place. Sending `null` restores inheritance.
  [Action API](../api/api-actions.md#update-action)
- Use the same resolution rule for direct API calls, rule enforcements, work
  queues, and workflow child admissions. Store the resolved value with the
  immutable execution launch data alongside the pinned action. Pass that value
  through worker and API-only manager launches. A retry reuses the original
  execution's resolved value, including when the action or the default has
  since changed. Keep the deployment value consistent across admitting
  services. [Execution creation](../../crates/common/src/repositories/execution.rs)
  · [Retry creation](../../crates/executor/src/retry_manager.rs)

## Worker capture and completion

1. **Delay stdout storage allocation.** Register attempt authority before
   launch, including for silent actions. Reuse the stdout writer initializer
   and add the threshold check in the shared process capture path. Keep the
   raw prefix in memory within the threshold and count bytes before decoding,
   parsing, or truncation. At the first byte above the threshold, open the
   normal artifact writer, replay the prefix once in order, and forward the
   rest of that read and subsequent reads. Use the same attempt-scoped
   allocator, capture limits, encryption, and finalization for shared files,
   object segments, and recoverable object delivery.
   [Worker allocation](../../crates/worker/src/executor.rs)
   · [Manager allocation](../../crates/worker/src/manager_action.rs)
   · [Shared capture](../../crates/worker/src/runtime/process_executor.rs)
2. **Decide inline eligibility before stdout finalization.** Require nonempty
   stdout and confirmed EOF. An ordinary nonzero exit qualifies on the same
   terms as a successful exit. The process runner currently finalizes logs
   before parsing stdout. Move the inline decision into the settlement window
   while the worker still owns the raw prefix and can open the writer. Parse
   stdout there and share a deterministic check for JSONB representability and
   result bounds with the worker and API-only manager completion paths. Check
   the full envelope, including parsed data, any queue acknowledgement, and
   protected channel values. Check actual capture truncation because the writer
   reserves space for its notice. A small raw byte count can still exceed a
   result size, depth, or node limit. PostgreSQL JSONB also rejects NUL
   characters, whether they arrive as raw bytes or appear after parsing an
   escaped value. Keep result authorization and provenance checks in the
   existing completion transaction.
   [Capture limits](../../crates/worker/src/runtime/log_writer.rs)
   · [Result validation](../../crates/common/src/output_classification.rs)
   · [PostgreSQL JSON types](https://www.postgresql.org/docs/18/datatype-json.html)
3. **Use artifact storage for ineligible output.** When the buffered stream
   contains invalid UTF-8, cannot fit the result capture bounds, or cannot be
   represented in the completion result, allocate the artifact and send the
   original prefix through the bounded writer. Keep persistable result fields
   and handle unrepresentable fields through the normal result validation
   path with a content-free diagnostic. Apply this to public output and
   encrypted originals across worker and manager completion paths. A fallback
   must leave a persistable result, including when parsed stdout contains
   `\u0000`. Preserve valid queue acknowledgements through existing validation
   and secrecy handling when another result field triggers fallback. Missing or
   malformed acknowledgements follow the existing queue handling. Keep
   allocation, replay, and seal within the current settlement deadline and
   preserve action status separately from delivery status.
   [Queue completion](../../crates/executor/src/completion_listener.rs)
4. **Record the outcome for each stream.** Publish `inline` only with the
   committed result and only when the stdout bytes are fully available through
   its existing classified channel. A confirmed empty stream is `empty`.
   Incomplete pipe drain, uncertain allocation, cancelled capture, and missing
   completion evidence retain the existing incomplete or unknown outcomes.
   Keep stderr independent, including when stdout capture fails. A worker
   lost before stdout allocation can lose its in-memory prefix. The `0`
   setting preserves first-byte allocation for actions that depend on it.
   [Runtime log settlement](../deployment/runtime-log-verification.md#interpret-delivery-outcomes)

## Result access and log clients

- Keep `output_format`, parsed `result.data`, and the admitted output policy
  on the existing completion path. Public stdout uses the public result.
  Sanitized and secret stdout keep their existing projection and encrypted
  original, with the recorded-origin checks used for authorized result reads.
  Use the existing execution result retention for inline content and the
  action's log retention settings for artifacts.
  [Output secrecy and recorded origins](../permissions/delegation-and-secret-disclosure.md#recorded-secret-origins)
- Add `inline` to the per-stream capture evidence and API availability state,
  with no artifact version or stream ID for that outcome. Bind live discovery
  to the active producing attempt and terminal availability to the attempt
  that committed the result. When a worker is replaced under the same execution
  ID, end any stream pinned to the previous attempt and have the watcher restart
  from cursor `0`. Earlier artifact versions remain available through their
  explicit version IDs under existing authorization. Both SSE discovery paths
  should send a terminal event with a distinct inline outcome at cursor `0`,
  carrying only status metadata. Reject nonzero resume offsets for inline
  output. Authorized clients retrieve bytes through the existing execution
  result read path. Independent log and result authorization continues to
  govern each read.
  [Execution SSE](../../crates/api/src/routes/executions.rs)
  · [Protected SSE](../../crates/api/src/routes/executions/streams.rs)
  · [Recorded result reads](../../crates/api/src/routes/executions/recorded.rs)
  · [Artifact version lookup](../../crates/common/src/repositories/artifact.rs)
- Show inline stdout in the execution result and explain its availability in
  the log view. For stdout that crosses the threshold, live delivery starts at
  allocation and includes the buffered prefix. In the CLI, use delivery of
  root stdout bytes to decide whether to suppress the final stdout result.
  Streaming stderr or child output must leave the root inline stdout visible
  exactly once. With log streaming enabled, the workflow watcher should also
  fetch the authorized result when a child completes with inline stdout and
  render it once under that child's existing label. Include children first
  discovered after completion. Deduplicate across terminal notifications and
  reconnects. Keep stdout's existing mirroring and secrecy rules independent
  of artifact allocation. [CLI execution watch](../../crates/cli/src/wait.rs)

## Implementation and validation

1. Wire and validate the deployment default, pack action metadata, persistence,
   action API and UI, and immutable launch value. Exercise action override
   clearing, consistent admission across services, and retries after settings
   change.
2. Implement shared capture, result eligibility, and per-stream evidence.
   Test empty output, whitespace-only stderr, and stdout at `N−1`, `N`, and
   `N+1` bytes for the default and the 1 MiB ceiling. Check threshold crossing
   within and across reads with exact prefix order, multibyte UTF-8 split across
   reads, invalid UTF-8, raw NUL, escaped NUL after parsing, and a worker cap at
   or below the threshold. Exercise the full result envelope at 1 MiB with
   structured output and protected channels. Verify that fallback decided after
   EOF writes the original bytes before the settlement deadline and preserves a
   valid queue acknowledgement when an unrelated field is unrepresentable.
   Cover successful and nonzero exit, cancellation, timeout, pipe drain failure,
   storage failure, and worker loss.
3. Ship the 4 KiB default with availability, both SSE paths, execution detail,
   and CLI rendering. Test authorized and denied result reads, root inline stdout
   with streamed stderr, and child inline stdout on completion, late discovery,
   and reconnect. Replace a worker after it creates a stdout artifact, then
   complete the replacement attempt with inline stdout. Verify that an already
   connected watcher and a reconnect both recognize the replacement's result
   without reusing the old artifact or cursor. Run `npm run generate:api` and
   `npm run check:api` from `web/` and include the updated client.
4. Run focused worker and manager acceptance across shared-volume and object
   backends, including recorded and delegated execution. Count stdout artifact
   versions, streams, and applicable delivery records. A qualifying execution
   creates zero of each for stdout, and any nonempty stderr retains its
   artifact. Count stdout artifacts separately from independent output files
   such as `result.json`. Set the threshold to `0` in existing first-byte
   streaming fixtures and exercise the new default in separate cases. Follow
   the schema, API client, and CI checks in the repository validation guide.
   [Independent result files](../../crates/worker/src/artifacts.rs)
   · [Streaming acceptance](../deployment/runtime-log-verification.md)
   · [Running tests](../testing/running-tests.md)

The 1 MiB ceiling is a worker buffering limit. PostgreSQL stores large JSONB
values using TOAST, and the normal worker path already adds bounded stdout to
the result. Measure the reduction in stdout artifacts and object or file writes
separately from result storage. Include concurrent 1 MiB captures when checking
worker memory and result delivery at the ceiling.
[PostgreSQL TOAST](https://www.postgresql.org/docs/18/storage-toast.html)
· [Worker result construction](../../crates/worker/src/executor.rs)

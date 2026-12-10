# Notifier service

The notifier service turns PostgreSQL `LISTEN/NOTIFY` messages into authenticated WebSocket notifications. Clients use the stream to invalidate cached API data and react to live state changes.

For the connection protocol, subscription filters, and exact payload for every stream, see the [Notifier WebSocket reference](../api/notifier-websocket.md).

## Data flow

```text
Database trigger or API publisher
  -> PostgreSQL NOTIFY channel
  -> PostgresListener
  -> Tokio broadcast channel
  -> subscription filter
  -> per-identity authorization check
  -> WebSocket text frame
```

`PostgresListener` opens one dedicated PostgreSQL connection and calls `listen_all()` once with the complete channel list. It parses each channel payload as JSON. A message must contain a string `entity_type` and a numeric `entity_id`; malformed messages are logged and discarded.

After 60 seconds without a notification, the notifier probes that same LISTEN connection with a protocol ping and a 10-second deadline. A receive error, probe error, or probe timeout discards the socket. Reconnection starts after one second and retries every five seconds after failures. Each connection/subscription attempt has a 10-second deadline and subscribes to the complete channel list once. The vendored SQLx listener's opt-in `abort_on_drop()` closes dedicated sockets directly, so failed or cancelled operations cannot leave background `UNLISTEN` cleanup waiting on a broken connection. The separate authorization pool does not establish LISTEN connection health.

The subscriber manager first selects connections whose filters match the message. The WebSocket server then checks whether each identity may read the referenced entity. It shares one authorization result among connections with the same authorization snapshot.

Sources: [`PostgresListener`](../../crates/notifier/src/postgres_listener.rs), [`SubscriberManager`](../../crates/notifier/src/subscriber_manager.rs), [WebSocket dispatch](../../crates/notifier/src/websocket_server.rs#L612-L730).

## HTTP endpoints

| Endpoint | Purpose |
| --- | --- |
| `GET /ws` | Authenticated WebSocket upgrade |
| `GET /health` | Returns `{"status":"ok"}` |
| `GET /stats` | Returns current connection and subscription counts |

The WebSocket endpoint accepts access, execution, and sensor JWTs. Browser clients send the JWT through the `attune.jwt.<jwt>` WebSocket subprotocol because the browser WebSocket API cannot set an `Authorization` header. Other clients can use `Authorization: Bearer <jwt>`. The service does not accept tokens in the query string.

Source: [WebSocket routing and authentication](../../crates/notifier/src/websocket_server.rs#L102-L155).

## Delivery model

The service provides best-effort live delivery. It does not persist WebSocket messages, acknowledge notifications, or replay messages after a disconnect. PostgreSQL also does not retain `NOTIFY` messages for disconnected listeners.

Clients should reconnect, restore their subscriptions, and fetch current state through the API. Publishers can use `auth_mode: "deferred"` when a message exceeds the safe payload threshold. Rule lifecycle messages always use this form and signal clients to fetch current rules through the authenticated API.

The notifier's in-process broadcast channel has a capacity of 1,000 messages. If its receiver lags, Tokio drops messages and the service logs the number dropped.

Source: [service orchestration](../../crates/notifier/src/service.rs#L48-L165).

## Authorization model

For human access tokens, subscription admission and fanout use the roles, grants,
and identity attributes captured at connection time. Delivery reloads current
IAM after the socket is ready, so a revoked grant cannot authorize a queued
frame. The execution row already read for the visibility check supplies the
list fields and trace tag to the authorized socket. PostgreSQL's shared
notification channels carry the wakeup hint. Reconnect to refresh the
subscription and fanout snapshot after receiving
new permissions. The notifier checks token expiry every 30 seconds.

Recorded execution credentials do not load human IAM. Upgrade validates the persisted execution, admission, attempt, sponsor, selected refs and external approvals. Fanout checks the resolved structural target, and the socket writer checks again after dequeueing each notification. Execution, admission, attempt, selection and expiry participate in the authorization fingerprint, so two executions with the same sponsor cannot share a permit. Terminal, revoked or unavailable authority closes the connection at delivery or the next 30-second liveness check. Database failures deny delivery. Reconnect cannot restore a revoked credential.

Recorded deliveries contain the notification envelope, `payload.auth_mode: deferred`, and the event creation timestamp for event notifications. Fetch content and trace tags through the API, which applies the underlying record's authorization and secret-origin disclosure. Unknown entity kinds and event notifications without an exact retained partition identity are denied for recorded connections. This is not a claim that all recorded HTTP consumers or production worker issuance are enabled.

Filter authorization limits what a connection may request. Delivery authorization checks each matching notification against the connected identity. Sensor tokens are narrower: they may subscribe only to `trigger_ref:<ref>` filters listed in the token and receive only matching `rule_lifecycle_changed` messages.

Source: [authorization snapshot and filter checks](../../crates/notifier/src/websocket_server.rs#L168-L252).

## PostgreSQL channels

The notifier listens on the following fixed channels:

```text
attune_notifications
execution_status_changed
execution_created
inquiry_created
inquiry_responded
inquiry_timeout
enforcement_created
enforcement_status_changed
event_created
workflow_execution_status_changed
artifact_created
artifact_updated
work_queue_created
work_queue_updated
work_queue_item_created
work_queue_item_updated
rule_lifecycle_changed
```

The [Notifier WebSocket reference](../api/notifier-websocket.md#stream-catalog) explains when each usable stream fires and gives its payload shape. `attune_notifications` is currently not usable by WebSocket clients because its generic publisher omits the required `entity_id`.

Source: [`NOTIFICATION_CHANNELS`](../../crates/notifier/src/postgres_listener.rs#L11-L30).

## Run and inspect the service

Start the notifier with the repository configuration:

```bash
make run-notifier
```

Check the HTTP endpoints:

```bash
curl http://localhost:8081/health
curl http://localhost:8081/stats
```

Run its unit tests:

```bash
cargo test -p attune-notifier
```

Set the service log level to `debug` to inspect PostgreSQL channel receipt, subscription changes, authorization denials, and WebSocket delivery failures.

## Operational constraints

- Keep the PostgreSQL listener on one `listen_all()` call. Calling `listen()` repeatedly in a loop can leave the listener without all intended subscriptions.
- Keep notification payloads below PostgreSQL's 8,000-byte limit. Guarded publishers switch to a compact payload at 7,000 bytes.
- Treat payloads as invalidation hints. The API remains the source of current state.
- Use TLS at the ingress or reverse proxy so that JWT-bearing WebSocket handshakes use `wss://`.

### Profile notification delivery

Enable the notifier's timing events for a short capture.

```sh
RUST_LOG=info,attune_notifier::hot_path=debug attune-notifier
```

Each timing event reports `stage` and `elapsed_us`. Compare latency distributions
by notification type and credential kind. The `fanout` event also reports
subscription matching time, candidate and send counts, and the number of
distinct authorization evaluations. Start there to see whether fanout cost
grows with the number of subscribers or with the number of distinct grants.

For database work, compare `fanout_visibility` and `access_visibility` by
entity type. Access delivery uses one working connection for its current IAM,
target locks, and visibility queries after the socket is ready. Its
authorization deadline is ten seconds, with a five-second PostgreSQL statement
deadline inside the transaction. Cancellation disposes the session. Access
notification authorization takes graph admission before IAM. Control replies
check IAM alone. Filtered event visibility uses the event ID and creation
timestamp together. Execution
timings separate the row lookup, lineage, and public-action fallback. Socket
delivery timings separate readiness and flush from the Access transaction,
recorded authority and clock checks, and workload liveness checks. Stages are
nested, so compare the parent totals and their child timings separately.

The timing events omit payloads, trace tags, tokens, and identity IDs.

For lock investigations, `access_schema_lock` measures acquisition of the
transaction-scoped shared schema-graph advisory lock. The Access identity,
direct grant, role grant, queue membership, and target stages time their
respective row-locking operations. Each elapsed time includes the query and
network round trip as well as any lock wait. Use PostgreSQL lock wait events to
confirm contention.

For recorded execution checks, also enable
`attune_notifier::recorded_authority=debug` to see the graph lock acquisition
and rollback-confirmed hold times.

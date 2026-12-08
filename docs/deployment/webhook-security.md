# Webhook credentials and receiver trust

Trigger list/detail responses and expansions expose webhook enablement, never the
bearer key. Schema metadata visibility remains public for public triggers.
`POST /api/v1/triggers/{ref}/webhooks/reveal` requires an access credential and
current `triggers:update` authority for that exact target. The response is
credential-bearing and uses `Cache-Control: no-store`. The UI's “Reveal and copy
URL” invokes this explicit operation. API clients can call the same endpoint;
ordinary CLI trigger output no longer prints a key. The Python E2E
`fire_webhook` helper requests explicit reveal for an already-enabled trigger;
auto-enable uses its management response. Both operations retain the caller's
existing grants, and denial stops delivery. Credential-bearing URLs are redacted
in helper diagnostics while the original transport target is preserved. Existing enable/regenerate
operations return a credential-bearing management response.

`referencing_pack_ref` is an authoring context, not an assertion clients may make
without authority: it requires `packs:configure` on the actual persisted pack.
This deliberate restriction is stronger than pack read. Omit it for ordinary
public schema reads; direct scoped trigger management visibility still applies.

## Receiver address

By default the receiver uses the actual socket peer, ignoring X-Forwarded-For and
X-Real-IP. Missing peer information fails closed. Behind operator-controlled
proxies configure `server.webhook_trusted_proxies` as an array (or comma-separated
list) of exact IP addresses/CIDRs. No networks are implicitly trusted. Proxies
must overwrite or append the actual upstream peer to a single X-Forwarded-For
header. The receiver validates the entire chain and walks right to left through
trusted hops, stopping at the first untrusted address. The resulting canonical IP
(including normalization of IPv4-mapped IPv6) drives both whitelist and rate-limit
checks. New webhook audit rows store SHA-256 credential fingerprints. Older
audit rows retain their original values.
A trusted socket peer must supply a valid chain. Invalid proxy networks,
malformed security sections, unknown security sections, and enabled security
features with missing/invalid settings reject requests before event creation.

HMAC authenticates the raw request body independently of address checks. Enabled
HMAC requires a nonempty secret, supported algorithm, and valid signature.
Neither an allowed address nor a bearer URL bypasses this requirement.

## Proxy logs

The bundled web image's Nginx access log records the client address, time,
method, protocol, status, response size, and duration. It omits the request
target (including the query string) and request headers for all routes, even
when Nginx rejects the request before selecting a route. The bundled proxy
discards HTTP error entries across all routes because they can include the
original request line, upstream URL, or referrer. Process-level diagnostics
remain available, and the proxy forwards the original target to the API.
Apply equivalent log protection at any additional ingress, reverse proxy, or
request tracing layer that handles webhook URLs.

Older bundled proxies could record the full webhook URL in access and error
logs. Error logs could also contain OIDC callback query strings or sensitive
referrer URLs. Restrict access to affected container logs and copies, including
rotated logs, log collectors, exports, and backups. Identify affected webhooks without
copying the URLs into tickets or incident notes. Follow your incident-response
and retention policies to preserve required evidence and redact or remove
exposed values from retained copies where permitted. Treat affected bearer
keys as exposed and rotate them using the procedure below. Verify logging
protection along the delivery path before using replacement keys. Include any
other credentials present in logged query strings in the incident review and
rotate those through their issuing systems.

## Receiver quota

PostgreSQL shares the rolling quota across API replicas for each trigger,
credential fingerprint, and canonical source IP. The receiver reserves a slot
after the payload size and IP checks, before signature verification and JSON
parsing. A request that holds a slot consumes it until expiry, including when
signature or body validation fails. Requests over the cap return HTTP 429.
If a database lock prevents timely admission, the receiver returns a retryable
HTTP 503. Audit logging and retention operate independently of the quota.

Each reservation expires according to the window in effect at admission.
Shortening the window takes effect immediately, and lengthening it does not
extend existing reservations. Quota accounting starts empty when the admission
table is introduced. The API reclaims expired reservations in bounded batches
while processing rate-limited requests.

During the upgrade, old receivers count audit rows and upgraded receivers use
reservations. Pause webhook ingress and drain old receivers before routing
webhooks to upgraded replicas. To preserve the rolling cap across the cutover,
keep webhook ingress paused for at least the longest configured quota window
after the old receivers finish handling their last requests. A shorter pause
starts the upgraded receivers with a fresh quota allowance. The migration keeps
the existing audit index available throughout cutover.

For deployments with separate migration and API roles, grant the API role
`SELECT`, `INSERT`, and `DELETE` on `webhook_admission` plus `UPDATE (id)` for
the row locks used during expiry cleanup. Apply these grants before routing
webhooks to upgraded replicas.

## Controlled rotation

This change does not rotate credentials. Treat previously disclosed URL keys as
potentially copied. An authorized operator should inventory senders, schedule a
cutover, regenerate the key explicitly, distribute the new URL through a secret
channel, update senders, and verify delivery. The old URL stops working immediately;
there is no overlap window. Avoid logging URLs, credentials, or signature headers.
Update HMAC secrets separately through controlled pack configuration, coordinate
senders, and verify signed delivery. Do not reset databases or rotate live keys
as part of installing this code change. Integrate the administration authorization
fixes from PR #44 and lifecycle authorization from PR #43 before rollout.

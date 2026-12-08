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
checks. New webhook audit rows store only SHA-256 credential fingerprints; old
raw-key rows are not rewritten. Rate accounting starts a new window at rollout.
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

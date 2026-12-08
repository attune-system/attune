# Interactive sessions

Local registration/password login, LDAP and OIDC (including device login) issue
persisted interactive refresh sessions. Integration-token access/refresh retains
its separate credential-record provenance and revocation policy. Sensor, Worker
and recorded execution authority are unchanged.

Each API instance shares a local password work limit across login, self-service
registration, password changes, and administrative password writes. An instance
admits one concurrent job when it has up to two available CPUs and two jobs when
it has more. Busy requests receive HTTP 429 with `Retry-After: 1`. Login checks
capacity before looking up the account. An admitted hash or verification holds
its slot until the work completes, even if the client disconnects.

Refresh rotates once under an identity/session transaction. Reuse of any prior
refresh credential revokes the entire family, committing before the rejection
response. Concurrent duplicate refresh calls produce at most one successful
rotation; the duplicate revokes that winner's refresh credential too. Clients
must serialize refresh and persist the replacement credential. A lost rotation
response requires signing in again. The family expires at its original refresh
expiry; rotation never extends it indefinitely.

`POST /auth/session/logout` accepts the session refresh credential and revokes
its family (also when the supplied credential was rotated). Browser cookie
logout uses a same-origin form POST to `/auth/logout`. The API requires
`Sec-Fetch-Site: same-origin` before revoking the cookie's family and clearing
auth cookies. It returns a 303 redirect to sign-in or the OIDC provider's
logout endpoint. Serve this route through the web UI's origin. Password-hash
changes revoke all interactive families and outstanding browser exchanges
atomically through the identity trigger, including administrative resets.
Identity deletion cascades. Frozen identities cannot refresh, issue sessions
or redeem exchanges.

Interactive access JWTs are capped at five minutes at issuance. Already-issued
access tokens are not individually revoked on logout/password change: they may
remain usable until expiration, plus the shared validator's 60-second clock
leeway. Integration access TTL is unchanged. During rollout, preexisting access
JWTs retain their originally configured expiry; pre-session interactive refresh
JWTs have no backing record and fail closed, requiring a new login. Apply the
forward migration before deploying the API; no database reset is needed.

OIDC browser callback returns a random 60-second single-use exchange code, bound
to a random HttpOnly SameSite browser cookie. The SPA immediately removes the
code fragment then posts it to `/auth/exchange`. Only the stored, sanitized
redirect is returned. Access/refresh bearers never appear in callback URLs.
Exchange payloads are encrypted with the configured shared encryption key;
OIDC browser login requires that key. Fragments are not normally sent as HTTP
referrers; history and same-origin script access were the relevant exposure.

Set `security.oidc.redirect_uri` to the absolute callback URL registered with
the provider. It must use HTTPS in production and for any non-loopback host.
Browser auth cookies always carry the `Secure` attribute, including on refresh
and removal. Outside production, HTTP callbacks on `localhost` or a loopback
IP such as `127.0.0.1` or `[::1]` work in browsers that accept Secure cookies
over loopback HTTP. Safari added support in version 27. Use local HTTPS if your
browser requires HTTPS for Secure cookies.

Expired/revoked session and exchange rows are retained until identity deletion;
operators should account for this metadata growth. Tokens are hashed in session
records. Exchange payload ciphertext is short-lived but currently retained after
expiry until identity deletion; successful redemption deletes it.

The browser UI requires Web Locks (a supported browser in a secure context) for
automatic refresh. Without it refresh fails before sending a credential; sign in
again in a supported environment. It never falls back to unsafe per-tab rotation.
While holding the lock, the UI records a hash of the credential before submitting
it. Tabs reuse a stored successor from the same rotation. If the outcome is
unknown, the recorded credential cannot be submitted again and the user must
sign in to renew the session. The web client uses recorded rotation lineage to
retry a delayed HTTP 401 only with credentials from the same browser login.
An interrupted notification refresh stops reconnecting for the affected
credentials and prompts the user to sign in again. Signing in from that prompt
is a user action.
The notification client waits for network recovery when the browser reports
that it is offline. A tab running older client code can still resubmit a
credential because it does not consult the attempt record.

Interactive JSON refresh updates HttpOnly auth cookies only when the incoming
refresh cookie exactly matches the submitted credential. Cookie-only refresh
also rotates cookies. JSON clients without cookies receive no cookies, and an
unrelated cookie session is never overwritten by an explicit body credential.
Integration refresh retains its separate existing cookie policy.

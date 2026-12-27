# 20 HTTP surface, authentication and inbox endpoints

Behavioural specification for a single-owner agent hub ("crabwire"). It describes what a client can observe.
The storage layout and code structure are free unless a section says otherwise.

Conventions

- "Base" is the public URL of the server with no trailing slash, e.g. `https://hub.example.com`.
- "Owner" is the one human who runs the instance. "Agent" is a named MCP client such as `claude-code`.
- All times are server clock. All TTLs are seconds unless noted. Boundary: a credential is expired once `now` passes its expiry.
- "Hashed" means only the SHA-256 of the value is stored. Compare secrets in constant time.
- "b64url(N)" is N random bytes from a CSPRNG, base64url, no padding (32 bytes → 43 characters).
- Audit action names are given in `code`; section 16 lists them.

---

## 1. Request pipeline

Apply in this order, outermost first:

1. Resolve the client IP (section 2), enforce body limits (section 3) and rate limits (section 4).
2. Update gate. While a self-update candidate is unconfirmed, every path except `/healthz` gets
   503 `{"error":"update_in_progress"}`, `Cache-Control: no-store`, `Retry-After: 10`.
3. Work out which configured public URL the `Host` header refers to (section 5.1).
4. Bearer gate for machine paths (section 6).
5. Locale selection for HTML (section 14).
6. Friendly HTML 404 (section 14).
7. Routing.

Unhandled errors: paths under `/api` and `/mcp` return 500 `{"error":"internal_server_error"}`; other paths return 500 as a small HTML page to browsers, else plain text. Never leak exception text.

## 2. Client IP

Input: TCP peer address, `trusted_proxies` (list of CIDR networks, see doc 22), `X-Forwarded-For`, `CF-Connecting-IP`. While `up` runs a tunnel, loopback is trusted unless `trusted_proxies` is set (doc 22 section 9.3).

| Situation | Result |
| --- | --- |
| No usable peer address | `-` |
| Peer is not in a trusted network | the peer; all forwarding headers are ignored |
| Peer trusted, `X-Forwarded-For` present | read all header instances as one comma-separated list, walk from right to left, take the first valid IP that is not itself trusted; invalid entries are skipped |
| … nothing found and at least one entry was invalid | the literal bucket `invalid-forwarded` |
| … nothing found, all entries valid and trusted | the literal bucket `trusted-only-forwarded` |
| Peer trusted, no `X-Forwarded-For`, exactly one valid `CF-Connecting-IP` | that address |
| … `CF-Connecting-IP` repeated or invalid | `invalid-forwarded` |
| … neither header | the peer |

Addresses that contain a zone id (`%`) are invalid. The same resolved value is used for rate limits, lockouts and audit.
The literal buckets keep malformed headers from locking out real clients.

## 3. Body limits

Default is 1 MiB (1,048,576 bytes). Exceptions:

| Path | Limit |
| --- | --- |
| `/mcp`, `/mcp/*`, `/companion/results` | 16 MiB |
| `POST /github/webhook` | 25 MiB, GitHub's own maximum; at most four bodies over 1 MiB or of unknown length are read at once, each within 10 s |
| `/companion/update-status`, `/auth/setup` | 1024 bytes |
| `/companion/emit` | 16 KiB + 256 bytes; a larger limit applies when the query is exactly the memory-sync event kind |
| `POST /api/memory/import` | memory archive maximum + 64 KiB |
| `PUT /files/put/*` | 20,000 MiB (the per-file limit in section 13 is checked later) |
| `POST /api/bot-identities/*` | icon upload maximum |

- A `Content-Length` over the limit, or one that is not a valid number, is refused before the body is read.
- A chunked body is cut off when it passes the limit.
- Response: 413 `{"error":"request_too_large","error_description":"request bodies are limited to N bytes"}`.
- An oversized `/hooks/*` request also writes a refused `webhook` audit row. Oversized companion requests are audited as `companion_refused`.

## 4. Rate limits

In memory, sliding window, monotonic clock. Each bucket holds at most 5000 keys and evicts the least recently hit one, without touching other buckets. Idle keys expire on their own.

| Bucket | Hits / window (s) | Key | Counts |
| --- | --- | --- | --- |
| register | 20 / 3600 | IP | `POST /register` |
| token | 120 / 600 | IP | `POST /token` |
| authorize | 60 / 600 | IP | `GET` and `POST /authorize` |
| bearer failure | 20 / 600 | IP | wrong bearer credential on MCP and inbox paths |
| pairing failure | 10 / 600 | IP | failed `POST /connect`, wrong poll token |
| pairing request | 20 / 600 | IP | `POST /connect/register` |
| companion pair failure | 10 / 600 | IP | |
| companion bearer failure | 20 / 600 | IP | |
| companion update report | 6 / 1800 | companion id | |
| login link failure | 10 / 600 | IP | |
| owner setup | 8 / 600 | TCP peer (not the forwarded IP) | |
| owner setup, all callers | 120 / 600 | one global key | |
| passkey options | 60 / 600 | IP | |
| passkey failure | 10 / 600 | IP | |
| sign-in refusal audit | 1 / 60 | path and reason | limits audit rows for some `/auth/*` refusals, not requests |
| hook state | 300 / 600 | agent | |
| hook failure | 10 / 600 | IP | |

A full failure bucket stops only wrong credentials. A valid bearer token, owner key, device key, hook address, sign-in link or passkey works even from an address that has used up its failures, because behind a proxy or container network many clients can share one address. These credentials have too much entropy for a guesser to gain from it. The short codes of `/connect` and `/companion/pair` are different: a full bucket refuses every code.

Refusal: 429 `{"error":"slow_down","error_description":"…"}` with `Retry-After: <whole seconds, rounded up, minimum 1>`, plus audit `rate_limited` with detail `<bucket> rate limit`.
Exceptions: the 429 of `POST /connect` and `POST /connect/register` has no `Retry-After` header. The 429 of `/auth/*` has only the `error` field.

## 5. OAuth 2.1 authorization server

The server is both the authorization server and the protected resource. The MCP endpoint is `<base>/mcp`. The only scope is `switchboard`.

### 5.1 Issuer per host

- The instance has one primary public URL and optional aliases. Each configured URL is its own consistent issuer.
- Match the `Host` header (host and port) against each URL. A missing port matches the default port of the URL scheme (443 or 80). An unknown host falls back to the primary URL.
- Every issuer, resource, endpoint and origin value in this document uses the URL matched for the current request.
- Tokens issued through one configured URL are valid on all of them.
- With no public URL, all OAuth endpoints return 404 `{"error":"oauth disabled: public_url is not configured"}`. Static keys keep working.

### 5.2 Metadata

`GET /.well-known/oauth-protected-resource` and `GET /.well-known/oauth-protected-resource/mcp`:

```json
{"resource":"<base>/mcp","authorization_servers":["<base>"],"scopes_supported":["switchboard"],
 "bearer_methods_supported":["header"],"resource_name":"crabwire"}
```

`GET /.well-known/oauth-authorization-server` and `GET /.well-known/openid-configuration` return the same document:

| Field | Value |
| --- | --- |
| `issuer` | `<base>` |
| `authorization_endpoint`, `token_endpoint`, `registration_endpoint`, `revocation_endpoint` | `<base>/authorize`, `/token`, `/register`, `/revoke` |
| `response_types_supported` | `["code"]` |
| `response_modes_supported` | `["query"]` |
| `grant_types_supported` | `["authorization_code","refresh_token"]` |
| `code_challenge_methods_supported` | `["S256"]` |
| `token_endpoint_auth_methods_supported`, `revocation_endpoint_auth_methods_supported` | `none`, `client_secret_post`, `client_secret_basic` |
| `scopes_supported` | `["switchboard"]` |
| `client_id_metadata_document_supported` | `true` |
| `authorization_response_iss_parameter_supported` | `true` |

OAuth JSON errors are `{"error":"<code>","error_description":"<text>"}` with `Cache-Control: no-store`. Every refusal writes audit `oauth_refused`.

### 5.3 Client identification

Three ways to be a client:

**A. Dynamic registration (`POST /register`)**

- Body must be a JSON object, else 400 `invalid_client_metadata`.
- `redirect_uris`: drop the entries that fail 5.4. If none remain → 400 `invalid_redirect_uri`. A mixed list is accepted with only the safe entries.
- `token_endpoint_auth_method`: an unsupported or missing value becomes `none`.
- `grant_types`: filtered to the two supported grants; default is both.
- `client_name`: trimmed to 100 characters.
- Before insert, remove dynamically registered or implicit clients that were never used and are older than 7 days.
- At most 500 clients → 503 `temporarily_unavailable`.
- Success 201, no-store: `client_id` (`cb_` + b64url(18)), `client_id_issued_at`, `redirect_uris`, `token_endpoint_auth_method`, `grant_types`, `response_types: ["code"]`, `client_name`. For confidential clients also `client_secret` (b64url(32), stored hashed) and `client_secret_expires_at: 0`.

**B. Client ID Metadata Document (client_id is an `https://` URL)**

- The URL must have a path other than `/`, no fragment, no userinfo, and a public host. Refuse `localhost`, `*.localhost`, `*.local`, `*.internal`, `*.lan`, `*.home.arpa`, single-label names and non-global IP literals. Never send a request to a refused host.
- When `auth.cimd_hosts` is configured, the host must equal or be a subdomain of an entry. When it is not, any public host is accepted, and the well-known native client documents in 5.9 match by exact pattern.
- Fetch: `GET`, `Accept: application/json`, no redirects, 5 s timeout, status 200, body ≤ 64 KiB, JSON object.
- The document's `client_id` must equal the URL exactly, and it must hold at least one allowed redirect URI.
- Treat the client as public with PKCE, whatever auth method the document states.
- Cache for 3600 s. Failure → `invalid_client` (401 on JSON endpoints, HTML error at `/authorize`).

**C. Unregistered public client**

- A `client_id` matching `[A-Za-z0-9][A-Za-z0-9._:-]{0,127}` that is unknown at `/authorize` becomes a public PKCE client bound to the `redirect_uri` it sent on first use. Later requests must use that URI. The 500-client cap applies.

### 5.4 Redirect URI rules

Refused always: a fragment; schemes `javascript`, `data`, `vbscript`, `file`, `blob`, `about`, `filesystem`; `http` for hosts other than `localhost`, `127.0.0.1`, `::1`; `https` with no host.
Allowed otherwise: `https`, loopback `http`, and custom app schemes.

If `auth.redirect_uris` is set, the URI must also match a pattern: an exact value, or a prefix pattern ending in `/*`. A loopback pattern matches any port.

Matching a request against the registered list: exact string match, or, for loopback `http`, the same host, path and query with any port.
Refused redirect URIs are named on the HTML error page and in the audit row.

### 5.5 `GET /authorize`

Parameters: `response_type`, `client_id`, `redirect_uri`, `code_challenge`, `code_challenge_method`, `resource`, `scope`, `state`.

1. Resolve the client and the redirect URI. `redirect_uri` can be omitted when the client has exactly one. Any failure here shows an **HTML** error page (400, or 503 at the client cap) and never redirects.
2. Protocol errors after that redirect with 302 to the client, with `error`, `error_description`, `iss`, and `state` when the request had that parameter (also when empty):
   - `response_type` is not `code` → `unsupported_response_type`
   - method is not `S256`, or the challenge does not match `[A-Za-z0-9_-]{43,128}` → `invalid_request`
   - `resource` given but unknown → `invalid_target`
3. Accepted `resource` values: `<base>` or `<base>/mcp` for any configured public URL, trailing slash ignored. Default: the current issuer's MCP URL.
4. Owner not signed in → 303 `/login?next=<full authorize path and query>`.
5. Signed in → consent page. It shows the self-declared client name (marked as unverified), the redirect host, the owner account, the requested scope and the mailbox address `agent:<name>` the client will get. It posts to the same path with hidden fields `req` (the request parameters and the computed agent name, authenticated with HMAC-SHA256, valid 15 min), `csrf`, and buttons `decision=approve|deny`.

### 5.6 `POST /authorize`

- Needs the owner and CSRF (section 9.3). A tampered or expired `req` → 400 HTML page.
- `deny` → redirect with `error=access_denied`, `iss`, `state`.
- `approve` → issue a code and redirect 302 with `code`, `iss` and `state`. Send `state` only when the request had a non-empty one.
- If the agent name computed now differs from the one on the page → 400 page asking the user to start again.
- When the redirect URI already has query parameters with the same names, replace them; keep the others.
- Code: b64url(32), hashed, 300 s, single use. Any exchange attempt consumes it, even a failed one.

### 5.7 `POST /token`

Body is form data or a JSON object. Client authentication:

- `client_secret_basic`: HTTP Basic, both parts URL-decoded.
- `client_secret_post`: `client_id` and `client_secret` in the body.
- `none`: `client_id` only. Basic credentials from such a client are tolerated and the secret is ignored.
- A client registered for `client_secret_post` that sends Basic is refused.
- Failure → 401 `invalid_client` with `WWW-Authenticate: Basic`.

`grant_type=authorization_code`:

| Check | Error |
| --- | --- |
| unknown, used or expired code; code of another client; code bound to a resource that is not configured now | `invalid_grant` |
| `redirect_uri` sent and different from the one authorized | `invalid_grant` |
| `code_verifier` not `[A-Za-z0-9._~-]{43,128}`, or its S256 hash differs | `invalid_grant` |
| `resource` sent and different | `invalid_target` |

`grant_type=refresh_token`: see 5.8. Any other value → 400 `unsupported_grant_type`.

Success 200, `Cache-Control: no-store`, `Pragma: no-cache`:

```json
{"access_token":"…","token_type":"Bearer","expires_in":3600,"refresh_token":"…","scope":"switchboard"}
```

Access token b64url(32), default 3600 s. Refresh token b64url(48), default 30 days. Both are configurable and stored hashed. Each token row carries client, agent name, resource and a family id.

### 5.8 Refresh rotation, replay and address changes

- Each refresh issues a new access and refresh token in the same family and retires the old refresh token.
- Reuse of a retired token always returns `invalid_grant`.
- Reuse **within 60 s** of rotation is only refused (handles client races).
- Reuse **after 60 s** revokes the entire family, access tokens included.
- `resource` can be omitted. When sent, it must name the resource the new token will have. For a token bound to an earlier address, the earlier value is accepted too.
- Audience: a bearer token is accepted only if its resource is one of the current resources or a recorded earlier primary address of this instance. The history keeps an address for the refresh TTL plus a margin. Refresh moves a token to the current resource. A resource that was never recorded is refused, even when the token row exists locally.
- Expired tokens are deleted one day after expiry.

`POST /revoke` authenticates the client like `/token` (401 on failure). If `token` (access or refresh) belongs to that client, revoke its whole family. Always 200 with an empty body otherwise, unknown tokens included.

### 5.9 Which agent name an OAuth client gets

First match wins:

0. The name the owner gave this client with `agent_rename`, unless another agent has it by now.
1. `auth.source_names` (domain → agent name): suffix match on the HTTPS redirect host or metadata-document host, or a loopback host.
2. The agent registry: first an exact metadata-document pattern, then redirect host or document host (host equals or is a subdomain of the entry).
3. A slug of `client_name` (≤ 40 characters), if the slug is free.
4. `<slug or "oauth">-<first 12 hex of SHA-256(client_id)>`, with `-2`, `-3`… on collision.

A slug is not free when it belongs to a built-in preset, a configured agent, a static key, an inbox-only key's agent, a paired agent, an agent used in a route, another client, or an agent with owner access that this client did not hold before.
A redirect URI with userinfo or a backslash is ignored for host matching. The result is stable for one client.

Built-in presets:

| Name | Redirect hosts | Metadata document |
| --- | --- | --- |
| `claude` | claude.ai, claude.com | hosts claude.ai, claude.com, anthropic.com |
| `chatgpt` | chatgpt.com, openai.com | same hosts |
| `grok` | grok.com, x.ai | same hosts |
| `muse` | agent.meta.ai | |
| `gemini` | oauth-redirect.googleusercontent.com | |
| `claude-code` | | `https://claude.ai/oauth/claude-code-client-metadata` |
| `codex` | | `https://chatgpt.com/oauth/codex/client.json`, with an optional path segment before `client.json` |
| `goose` | | `https://goose-docs.ai/oauth/client-metadata.json` |
| `opencode` | | `https://opencode.ai/oauth/opencode/client.json` |
| `cursor`, `dsh` | | none |

Blocks can add agents: the `capy` block adds `capy` (host capy.ai). Exact document matches come before host matches, so `claude-code` is not mistaken for `claude`.

## 6. Bearer gate

Protected paths: `/mcp` and below, `/inbox/poll`, `/inbox/events`, and `/companion/*` except `/companion/pair`.

- Read `Authorization`. Accept `Bearer <token>` (scheme case-insensitive) or a bare value with no spaces.
- Lookup order is free, but each credential type has its own prefix or store: static keys, paired keys (`crabwire_…`), OAuth access tokens, companion keys (`cwd_…`).
- A companion key outside `/companion/*` → 401 `invalid_token`, `WWW-Authenticate: Bearer error="invalid_token"`, no-store, audit `companion_refused`.
- MCP and inbox failures return 401 with one of:
  - no credential: `{"error":"unauthorized","error_description":"…"}`
  - wrong credential: `{"error":"invalid_token","error_description":"…"}`
- Challenge header: `Bearer resource_metadata="<base>/.well-known/oauth-protected-resource", scope="switchboard"`, plus `, error="invalid_token"` for a wrong credential. With no public URL it is just `Bearer`.
- Only wrong credentials count toward the lockout. Over the limit → 429 `slow_down`, but only for another wrong one; a valid credential from that IP still works (section 4).
- Audit: a missing credential is `auth_missing`, at most once per IP per 600 s. A wrong one is `auth_failure`. Its detail describes only the **shape** of the token (length, whitespace, quotes, doubled "Bearer", `NAME=value` form) and the first 80 characters of the user agent. Never record the token.
- An inbox-only key on `/mcp` → 403 `insufficient_scope`.

### 6.1 Caller kinds

| Kind | Source | Agent name | Notes |
| --- | --- | --- | --- |
| static key | env `CRABWIRE_KEY_<NAME>` | name | client id `key:<name>` |
| inbox-only key | static key listed in `auth.inbox_keys` | mapped agent | inbox endpoints only |
| paired key | pairing (section 7) | code's agent | client id `connect:<key id>`; never gains owner access |
| OAuth | access token | section 5.9 | |
| companion | device pairing | device id | companion endpoints only |
| owner session | cookie or Access JWT | `admin:<label>` | console only |

- Per-agent limits (`scopes`, `tools`, `targets`) apply to keys and OAuth agents alike.
- **Unrestricted owner**: the key named `owner` when no limit or inbox mapping is set for it, an owner session, or an agent with owner access (6.3).
- Memory: a paired key uses the grants stored with the key. Others can use shared scopes, but `agent:<other>` only when it is listed. `*` means all.

### 6.2 Static keys

- Every `CRABWIRE_KEY_<NAME>` variable is a key. Name: lowercase, `_` → `-`. Minimum length 24 characters, else a config error.
- Default inbox-only mapping: `channel` → agent `claude-code`.

### 6.3 Owner access for agents

Decides whether a signed-in agent can use owner-only tools. Precedence: `auth.owner_agents` (always) → `auth.scoped_agents` (never) → stored off → stored on → `auth.agent_owner_access` (default true).

- Applies only to static keys and OAuth agents with no scope, tool or target limit.
- Suspended while the agent acts on third-party content (window `trust.third_party_window_seconds`, default 900 s).
- An agent without it can request a one-time grant, for any owner-only tool but `login_link`. It gets a link
  `/grant/<43-character token>`.
- `GET /grant/{token}` shows the request. `POST` takes `decision=once|always|deny` and `csrf`; owner sign-in is required.
- Request TTL 15 min, at most 3 open per agent. A one-time grant lasts 10 min and covers one tool. `always` is not offered to agents in `auth.scoped_agents`.
- Unknown, used or expired → 410 page. Unknown decision → 400.
- Audit: `owner_grant_requested`, `owner_grant_approved`, `owner_grant_denied`, `owner_grant_revoked`, `agent_scope_default`.

## 7. Pairing

Agent name: `^[a-z0-9][a-z0-9-]{0,39}$` after trim and lowercase, and not one of `slack`, `local`, `mailbox`, `agent`, `auto`, `admin`, `config`, `core`, `memory`.

Codes: 10 characters from `ABCDEFGHJKLMNPQRSTUVWXYZ23456789`, shown as `XXXXX-XXXXX`, stored hashed, 600 s, one use. Input is uppercased and stripped of everything outside `A-Z0-9`, so spacing and dashes do not matter.

### 7.1 `POST /connect`

Unauthenticated. Body `{"code":"…"}`.

200, no-store:

| Field | Value |
| --- | --- |
| `agent`, `project`, `client` | as set when the code was made; the last two can be null |
| `key_id` | `ak_` + 12 hex |
| `key` | `crabwire_` + b64url(32); shown once, stored hashed |
| `mcp_url`, `inbox_events_url` | `<base>/mcp`, `<base>/inbox/events` |
| `header` | the literal template `Authorization: Bearer <key>`, with the placeholder, not the key |
| `note` | short usage hint |

Unknown, used or expired → 400 `{"error":"invalid_grant","error_description":"…"}` (the three cases are not distinguished). Over 10 failures → 429 `slow_down`. Audit `connect_redeem` ok or refused. Redemption is atomic: two concurrent calls give one key.

Memory grants stored with the key: `agent:<self>`, the configured `auth.key_scopes` of the agent, and `project:<slug>` when the code has a project. A configured `*` expands at issue time to `general` plus every project that is not private.
The last-used time is updated at most once per 60 s.

### 7.2 Agent-initiated pairing

`POST /connect/register` with `{"agent":"…","project":null,"client":null}` (`client` ≤ 120 characters). Invalid name, unknown project or no public URL → 400 `invalid_request`. Success:

```json
{"approve_link":"<base>/claim/<code>","poll_url":"<base>/connect/register/<16 uppercase hex>",
 "poll_token":"<secret>","expires_in_s":1800,"do":"<what to tell the owner>"}
```

`GET <poll_url>` with `Authorization: Bearer <poll_token>`:

| Status | Body |
| --- | --- |
| 202 | `{"status":"pending"}` |
| 200 | `{"status":"approved","code":"XXXXX-XXXXX"}`, returned once; this code lives 30 min from approval |
| 410 | `{"status":"used"}` or `{"status":"expired"}` |
| 404 | `not_found`: unknown id or wrong token (counts as a pairing failure) |

The owner approves on the claim page (section 8). Audit `connect_register`.

### 7.3 `POST /pairing/code`

Owner HTML form (`agent`, `project`, optional `deliver=1`, `csrf`). Shows a page with the code once. With `deliver=1`, and when that agent already has one working sign-in that can collect secrets, crabwire issues the key at once and stores it for the agent to collect as a named secret; the page then confirms this and shows no code. Otherwise a code is shown as usual.

### 7.4 Revocation

A revoked key fails at once. Revoking by agent name revokes all of its keys. Audit `connect_revoke`.

## 8. Claim links and stored credentials

A claim link lets the owner hand a secret to the server without putting it in a chat.

- URL `/claim/<b64url(32)>`, code stored hashed, TTL 30 min, one use.
- `GET` shows a form. The owner must be signed in. When the instance has no owner sign-in method, the form asks for the owner key (`owner_key`) instead.
- `POST` takes `token` (single field) or one form field per credential name (grouped link), plus `csrf`.
- CLI mode: `Authorization: Bearer <owner key>` replaces session and CSRF. The key must be the unrestricted key named `owner`.
- With `Accept: application/json` exactly, the response is JSON:

| Status | Body |
| --- | --- |
| 400 | `{"error":"claim_input","message":"…"}`: invalid value; the link stays usable |
| 401 | `{"error":"signed_out"}` |
| 403 | `{"error":"claim_owner_key","message":"…"}` or `{"error":"csrf"}` |
| 410 | `{"error":"claim_unavailable","message":"…"}`: unknown, used or expired |

`message` is safe to print: it never holds the value, the key or the code.

Field kinds and validation:

| Kind | Rule |
| --- | --- |
| token | one line, ≤ 8 KiB, surrounding whitespace removed |
| id | digits |
| url | public HTTPS URL; the private webhook variant also allows private hosts |
| pem, json | ≤ 64 KiB; PEM is re-wrapped to standard line lengths; JSON must parse |
| webhook secret, webhook key | at least 16 characters |
| approval | no input; the form submits the value `approve` |
| reveal | no input; the page shows a stored value once |

- Names match `[A-Za-z_][A-Za-z0-9_]{0,127}`. The prefix `CRABWIRE_INTERNAL_` is reserved and never readable through normal lookup.
- A grouped link validates every field first, then saves all of them in one transaction.
- Several links for one name can be open. Saving one resolves the older ones.
- A link that replaces a rejected credential is tied to that credential's version, so it cannot overwrite a newer value.
- A stored credential takes precedence over an environment variable of the same name.
- Values are encrypted at rest with an authenticated cipher. The key is in the file `claim-key` (0600) in the data directory. If the key file does not match stored values, report a problem and treat them as missing.
- Audit: `token_claim`, `secret_reveal`.

`/routines/claim/<code>` and `/routines/claim/owner/<32 hex>` are the same flow for a Claude routine token (value starts with `sk-ant-oat01-`). Audit `routine_claim`.
`GET /claim-assets/{name}` and `GET /assets/{name}` serve static files (`Cache-Control: public, max-age=3600`, 404 when unknown).

## 9. Owner sign-in

### 9.1 Sessions

- Cookie `__Host-crabwire_session`: b64url(32), `HttpOnly; Secure; SameSite=Lax; Path=/`. Stored hashed.
- Life 30 days from sign-in, idle limit 7 days. The last-seen time is updated at most every 60 s.
- A new sign-in deletes the session the browser had before.
- Each session records how it began: `link`, `passkey`, `oidc`, `setup`. An Access assertion counts as `access` with no stored session.
- Audit label: `session:<12 hex>`, never the cookie value.

### 9.2 `GET /auth/session`

Public, no-store:

```json
{"signed_in":true,"via":"link","csrf":"<hex>","methods":{"passkeys":1,"oidc":{"name":"Example"},"access":false}}
```

Signed out: `via` and `csrf` are null. `methods.oidc` is null when not configured. `methods.setup` is `true` only while first setup is open. `passkeys` counts the passkeys usable on the current host.

### 9.3 CSRF and origin

- Token: hex HMAC-SHA256 bound to the session (or Access identity).
- Every owner request other than GET and HEAD must send it in `X-CSRF-Token` or, for form bodies, in the field `csrf`.
- If `Origin` is present, each value must equal the origin of the public URL matched for this request. A write through an alias uses the alias origin.
- Check order: wrong `Origin` → 403 `{"error":"csrf"}`; no owner → 401 `{"error":"signed_out"}`; missing or wrong token → 403 `{"error":"csrf"}`.
- Audit `auth_failure` with detail `csrf`; never request values.

### 9.4 One-time login link

- Minted by an unrestricted owner credential (the `login_link` tool, `crabwire login-link`, or first `crabwire up`). URL `<base>/login#t=<b64url(32)>`. The fragment never reaches the server logs.
- TTL 300 s, single use. Exactly one of several concurrent attempts wins.
- `POST /auth/link` with `{"token":"…"}` → 204 and a session cookie. Origin rule applies; CSRF does not.
- Errors: 401 `link_invalid`, `link_used` or `link_expired`. A used link reports `link_used` until its original expiry and `link_expired` after. After 10 failures per IP → 429 for further wrong links; a valid link still works.
- Restricted keys can neither see nor call the minting tool.
- Audit `login_link_minted`, `login_link_used`.

### 9.5 First setup code

- Env `CRABWIRE_SETUP_CODE`: 64 lowercase hex, or 44-character standard Base64 of 32 bytes. Only its hash stays in memory.
- `POST /auth/setup` with `{"code":"…"}` → 204 and a session. `Origin` is required and must match.
- Open only while no owner has ever signed in and neither OIDC nor Access is configured. After the first sign-in of any kind it is closed for good.
- Errors: 404 `setup_closed`, 401 `setup_failed`, 409 `setup_closed` (lost a race), 429. The rate limits apply only to wrong codes, so a correct code always works. Audit `owner_setup`.

### 9.6 Passkeys (WebAuthn)

RP ID: `auth.passkey_rp_id`, else the host of the matched public URL. RP name `crabwire`. User verification and a resident key are required.

| Request | Result |
| --- | --- |
| `POST /auth/passkey/login/options` | `{"publicKey":{…}}`, sets the challenge cookie |
| `POST /auth/passkey/login/verify` `{"credential":{…}}` | 204 and a session |
| `POST /auth/passkey/register/options` (owner + CSRF) | `{"publicKey":{…}}` |
| `POST /auth/passkey/register/verify` `{"credential":{…},"name":"…"}` | 201 `{"id":"…"}` |
| `GET /auth/passkeys` (owner) | JSON array of `{id,name,created_at,last_used_at}` |
| `DELETE /auth/passkeys/{id}` (owner + CSRF) | 204; 404 `not_found`; 409 `last_method` when it is the only passkey and neither OIDC nor Access is configured |

- Challenge cookie `__Host-crabwire_wa`, 120 s, consumed by any verify attempt, and bound to the session for registration.
- The signature counter must increase, except when stored and new counters are both 0.
- Failure → 401 `passkey_failed`. Deleting a passkey ends the sessions it started.
- A passkey saved before RP IDs were recorded counts only for the primary host.

### 9.7 OIDC

Configured with `auth.oidc` (doc 22).

- `GET /auth/oidc/start?next=` → 303 to the provider with PKCE S256, `state` and `nonce`. Flow state is in the signed cookie `__Host-crabwire_oidc` (300 s).
- Discovery: the document's issuer must match exactly and its endpoints must be HTTPS.
- `GET /auth/oidc/callback`: check state, `iss` when present, then exchange the code (Basic client auth preferred, else post).
- ID token: RS256 or ES256, issuer, audience, expiry, nonce, and `azp` when there are several audiences.
- The owner is a `sub` in `owner_subjects`, or a verified email in `auth.owner_emails`.
- Success 303 to `next`. Any failure 303 `/login?error=oidc_failed` with a fixed audit detail; never the code or cookie.

### 9.8 Cloudflare Access

- Read `Cf-Access-Jwt-Assertion`, else the cookie `CF_Authorization`.
- Verify RS256 with keys from `https://<team domain>/cdn-cgi/access/certs`, the audience, the issuer and a required `exp`. The lowercase email must be in `auth.owner_emails`.
- A valid assertion makes the request an owner request on any path, with its own CSRF token.
- A bad assertion writes `auth_failure` with detail `access_assertion_rejected` (deduplicated) and falls back to the session cookie.

### 9.9 Login page and sign-out

- `GET /login?next=&error=`. An owner recognised through Access → 303 `next`.
- `next` must begin with `/`, not `//`, and hold no backslash, control character or space. Anything else becomes `/`. Redirects to `/login` send no-store and `Referrer-Policy: no-referrer`.
- There is no password form. With no other method, the page tells the owner to get a login link.
- `POST /auth/logout` (owner + CSRF) → 204, deletes the session and clears the cookie.
- `/login` and `/auth/*` always send `Cache-Control: no-store`, `Referrer-Policy: same-origin` and at least `Content-Security-Policy: frame-ancestors 'none'`.

## 10. `GET /healthz`

No-store. Any method the router accepts by default is fine.

- Anonymous, or a non-owner credential: `{"status":"ok"|"degraded","version":"…"}` and nothing more.
- Owner session, or `Authorization: Bearer <unrestricted owner key>`: the full status plus `version`.
- While an update blocks traffic: status and the installed version only.

Full status (also returned by the `switchboard_status` tool, trimmed for restricted callers):

| Field | Meaning |
| --- | --- |
| `status` | `degraded` when `problems` is not empty |
| `problems` | list of sentences |
| `owner_delivery` | `{"pending":N}`; owner only |
| `stuck_handles` | count; owner only |
| `next_steps` | list of sentences |
| `address_change` | present after the public address changed: `previous_url`, `current_url` and lists of affected `oauth_clients`, `webhooks`, `routines`, `companions` |
| `mcp_enabled`, `oauth`, `mirror` | booleans |
| `blocks` | name → `{use, kind, level:{out,in}, online, next_step, …}` |
| `block_setup` | name → `{enabled, missing_env:[…]}`; variable names only, never values |
| `origins` | sorted names of inbound blocks |
| `destinations` | name → `{online, …}` for outbound blocks |
| `static_keys` | key names; empty for non-owners |
| `companions` | device list; only in the tool result for an unrestricted owner, not in `/healthz` |
| `turn_cap` | `{per_conversation, paused}` |
| `fire_caps` | list; owner only |

Problem sources: no public URL, no owner sign-in, MCP block off, retired block in config, sealed-key mismatch, undelivered owner messages, rejected credentials, stuck deliveries, active owner notices, and each block's own problems. A default local start with a localhost URL is `ok`.

## 11. Inbox over HTTP

Both endpoints use the bearer gate and act for the caller's own mailbox.
`agent`, when given, must equal the caller → else 403 `forbidden`. A key limited to tools that do not include `inbox` → 403.

Item shape: `cursor` (integer), `message_id` (`msg_<cursor>`), `handle` (`h_` + 16 hex), `owner`, `destination`, `kind`, `at` (ISO 8601 UTC, whole seconds) and fields of the kind: `text`, `subject`, `from`, `trust`, `project`, `in_reply_to`, `final`.
Items outside the caller's scopes are left out. An inbox-only key sees all scopes of its agent.

### 11.1 `GET /inbox/poll`

| Param | Meaning |
| --- | --- |
| `after` | return items with a larger cursor. Falls back to the `Last-Event-ID` header. Missing or invalid → the current end, so only new items count |
| `timeout` | seconds to wait, default 25, clamped to 0–55; not a number → 25 |

200 `{"items":[…],"cursor":N,"timed_out":false}`, up to 100 items. Returns at once when items exist. It does **not** move the agent's read position. It does record that the item reached the agent, so stuck-delivery detection stops. For a cancelled conversation, `items` is empty and `handle_status` is `cancelled`.

### 11.2 `GET /inbox/events` (SSE)

- Headers: `text/event-stream`, `Cache-Control: no-store`, `X-Accel-Buffering: no`.
- First bytes: `retry: 3000`, then `event: ready` with data `{"cursor":N,"agent":"…"}`.
- Items: `id: <cursor>`, `event: item`, data is the item JSON.
- Every 15 s without items: `event: heartbeat`, data `{}`.
- Start position: `after`, else `Last-Event-ID`, else the current end.
- Skips items of kind `watch_digest` and `context`.
- The credential is checked when the stream opens. The original rechecks it later only for the live-session streams described below, which end at the next heartbeat or item after revocation. Rechecking every stream is a safe improvement.
- `channel=claude-code` with `after`, on a paired key of agent `claude-code`, marks a live Claude Code session. This stream only carries the key's project (or general) items. The lease ends with the connection.

## 12. Companion and hook endpoints (summary)

Device pairing and transport for a helper on the owner's computer.

- `POST /pairing/companion`: owner session started with a passkey, else 403. Returns a one-time code.
- `POST /companion/pair`: code → `{companion_id, device_key}`; the key begins with `cwd_`, the id is `cmp_` + 24 hex. Companion errors carry a sentence in `error`, not a code.
- `GET /companion/events` (SSE), `GET /companion/hello` (key check), `POST /companion/hello|results|claims|emit|revoke|update-status|health`: bearer device key.
- Protocol mismatch → 426 with `protocol` and `min_protocol`.
- `GET /hooks/muse/<cwh_ + 43 characters>/state` → `{"pending":N,"cursor":N}` with `ETag: "<cursor>.<pending>"`; 304 on match, 404 `not_found`, 429.
- `POST /hooks/cursor/{block}/{lane}` and the routes of each inbound block (`/hooks/<id>` …) are specified with their blocks.
- `GET /.well-known/crabwire-webhook-keys` → `{"keys":[…]}`, `Cache-Control: public, max-age=300`. Entry: `kty:"OKP"`, `crv:"Ed25519"`, `alg:"EdDSA"`, `use:"sig"`, `kid` (first 16 characters of base64url SHA-256 of the public key), `x`, `whpk` (`whpk_` + standard base64), `status` (`current`|`previous`), `not_after` (epoch or null). Current key first. Rotation keeps the old key for 7 days by default (0 to 30 days).

## 13. File links

Files are stored encrypted, each with its own AES-256-GCM key sealed by the instance key `files-key`. Content is split into 1 MiB parts; each part and the whole file have a SHA-256 that is checked on read.

- File id `f_` + 24 hex. Default limits: 200 MiB per file and per message, 2000 files, 30 days retention, link life 300 s.
- A link is `<base>/files/get|put/<id>?t=<token>`. The token is an HMAC-signed payload with kind, file, recipient, owner flag, expiry and nonce. It works once. Access is checked again on use.

| Request | Success | Errors |
| --- | --- | --- |
| `GET /files/get/{id}?t=` | bytes, `application/octet-stream` | 404 `link_closed`; 409 `integrity_failed` |
| `PUT /files/put/{id}?t=` | 200 `{"file":{…}}` | 404 `link_closed`; 413 or 422 `{"error":"upload_refused","detail":"…"}` (413 for size) |

Download headers: `Content-Length`, `X-crabwire-SHA256`, `Content-Disposition: attachment; filename="…"` (ASCII, quotes and backslashes removed), `Cache-Control: no-store`, `Referrer-Policy: no-referrer`, `X-Content-Type-Options: nosniff`.
Verify the whole file before the first byte leaves.
Stored paths are relative POSIX paths: ≤ 1024 characters, ≤ 32 segments, ≤ 255 bytes per segment, no `..`, no drive letter, no control characters; backslashes become `/`.

## 14. Pages, static files and security headers

**Console shell.** `/` and `agents`, `projects`, `tokens`, `inbox`, `memory`, `audit`, `settings`, `about`, `connections` with subpaths return the single-page app to the owner; others get 303 `/login?next=…`. Hashed files under `/app-assets/assets` are immutable; other app files revalidate. A missing build must not stop login or MCP.

Shell headers:

- `Cache-Control: no-store`, `Referrer-Policy: same-origin`, `X-Content-Type-Options: nosniff`, `X-Frame-Options: DENY`, `X-Robots-Tag: noindex, nofollow`
- CSP: `default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; manifest-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'`

**Server-rendered pages** (login, consent, claim, pairing, errors) send no-store, `X-Frame-Options: DENY`, nosniff, same-origin referrer, a `noindex` robots tag, and a CSP with no `unsafe-inline`: an inline script is allowed by its SHA-256 hash. The consent page's `form-action` must allow `https:` and loopback `http`, because the POST redirects to the client. The claim page's `form-action` is `'self'` only.

**Other routes.**

- `GET /avatars/{name}`: public, `max-age=3600`. Names that start with `slack-profile-` need the owner and are private.
- `POST /slack/requests/{rid}/{approve|reject}`: owner form → 303 `/inbox`.
- Old bookmarks: `/classic*` and `/canvas*` → 308 to the current page.
- An unknown path returns a plain 404. When the browser accepts `text/html` and the path is not under `/api` or `/mcp`, return an HTML 404.

**Locale.** `?lang=<code>` sets a one-year locale cookie. Otherwise cookie, then `Accept-Language`, then English. HTML varies on these.

**Access log.** Drop query strings. Redact the rest of paths under `/claim/`, `/routines/claim/`, `/claims/`, `/hooks/muse/` and `/grant/` as `[redacted]`.

## 15. Setup instructions from `connect`

The `connect` tool (and `crabwire connect`) returns steps, not side effects. Exceptions: `dots`, `cursor` and `grok-bot` save the choices they are given at once (docs 30 and 32). Input: `what`, optional `project`, optional `choose` object. Names are trimmed and lowercased.

Result:

| Field | Meaning |
| --- | --- |
| `what` | the kind, or `unknown` with `kinds` and `guides` lists |
| `complete` | true when every step in `next` is optional |
| `state` | `connected` when complete |
| `guide` | `{prompt, resource}` for the matching guide, e.g. `setup-slack`, `crabwire://setup/slack` |
| `done` | list of sentences |
| `next` | list of steps |
| `modes` | channel-mode summary for chat and GitHub kinds |
| `secrets` | names of secrets that wait for this agent, if any |

Step: `by` (`you` = the agent, `person` = the owner), `do`, and optional `call` (`{tool, arguments}`), `link`, `snippet`, `optional`, `choices`.

Outcomes by kind:

| Kind | Outcome |
| --- | --- |
| `chatgpt`, `claude`, `grok`, `muse` | Needs OAuth and an HTTPS public URL; otherwise one `person` step about a public HTTPS address. Else a step with the app's menu path and the MCP URL. Complete once that agent holds a live OAuth token |
| `mcp-client` | Asks for `choose.agent`, then gives a pairing step. Complete when a key for that agent and project exists |
| `coding-agent` | Asks for `choose.agent` from the supported list, then gives the config file location, a snippet and the sign-in step. Uses OAuth when available and supported by that client, else a pairing code and a bearer header |
| `agent-tool`, `amp`, `conductor`, `openclaw`, `paseo` and similar | Always bearer pairing, plus optional companion steps |
| chat, routine and webhook kinds | An owner approval link to turn the block on, then claim links for its credentials, then a check step |
| `cloudflare` | One step with a guide link |
| anything else | `what: "unknown"` |

- Coding clients covered: claude-code, codex, antigravity-cli (alias gemini-cli), goose, opencode, cline, kiro, qwen-code, amp, droid, other.
- Example, Claude Code with OAuth: `claude mcp add --transport http --scope user crabwire <base>/mcp`. Codex: a `[mcp_servers.crabwire]` table with `url` in `~/.codex/config.toml`.
- Snippets use the placeholder `<key>`; a real key never appears in a tool result.
- Callers who are not an unrestricted owner only get read-only results: "signed in" for themselves, else a `person` step to ask the owner.
- Bad `choose` values are tool errors. Each owner call writes audit `connect_<what>`.

## 16. Audit events

Row: `id`, `at`, `day` (in the configured timezone), `origin`, `source`, `client` (≤ 200), `destination`, `action`, `target`, `ref`, `title`, `excerpt` (≤ 300), `outcome` (`ok`, `refused`, `failed`, `dropped`, and a few action-specific values), `detail`, `conversation`.
Repeated refusals with the same origin, client, destination, action, target and detail are written once per 600 s.

| Area | Actions |
| --- | --- |
| Sign-in | `auth_failure`, `auth_missing`, `oauth_refused`, `rate_limited`, `login_link_minted`, `login_link_used`, `owner_setup` |
| Owner access | `owner_grant_requested`, `owner_grant_approved`, `owner_grant_denied`, `owner_grant_revoked`, `agent_scope_default`, `agent_access_set`, `tool_refused` |
| Pairing | `connect_code`, `connect_redeem`, `connect_register`, `connect_revoke`, `connect_<what>`, `memory_grant_removed`, `memory_grants_migrated`, `agent_rename`, `agent_remove` |
| Credentials | `token_claim`, `secret_claim`, `secret_reveal`, `secret_delivered`, `credential_rejected`, `webhook_keys` |
| Routing | `route_set`, `route_remove`, `auto_route`, `auto_link`, `alias_set`, `alias_remove`, `visibility_set`, `modes.set`, `chat_main_set`, `project_create`, `project_update` |
| Routines | `routine_add`, `routine_register`, `routine_claim`, `routine_remove`, `routine_primary` |
| Messages | `send`, `agent_send`, `send_refused`, `routed`, `delivery_queued`, `delivery_closed`, `turn_cap`, `conversation_resume`, `owner_delivery`, `owner_notice`, `owner_notice_closed`, `agent_notice`, `triage.<action>`, `reply_<how>` |
| Memory | `memory_write`, `memory_edit`, `memory_move`, `memory_promote`, `memory_rename`, `memory_delete`, `memory_restore`, `memory_sync`, `memory_settings`, `memory_level`, `memory_export`, `memory_import`, `memory_backup_configure`, `memory_backup_now`, `memory_backup_restore`, `memory_backup_failed`, `cross_read` |
| Devices and hooks | `companion_pair`, `companion_code`, `companion_refused`, `companion_revoke`, `companion_grant`, `companion_invoke`, `companion_update` and other `companion_*`, `hook_wake`, `muse_hook_setup`, `muse_hook_revoke`, `webhook`, `events_<action>` |
| Files (destination `files`) | `upload`, `unpack`, `attach`, `list`, `download`, `link`, `verify`, `expire`, `delete`, `settings` |
| Instance | `public_url_changed`, `update_check`, `update_attempt`, `bot_identity.set`, `bot_identity.reset` |

## Edge cases worth testing

Client IP and limits
- Untrusted peer that rotates `X-Forwarded-For` still hits one bucket.
- Two `X-Forwarded-For` headers are joined in order; junk between valid entries is skipped.
- A malformed header shares `invalid-forwarded` and does not lock out the proxy address.
- Evicting a key in one bucket leaves other buckets alone; a clock that moves backward does not break expiry.
- Chunked body one byte over the limit; `Content-Length: abc`; exact-limit body passes.

OAuth
- Host with an explicit default port matches the same issuer; an alias host gives alias metadata.
- Registration with a mix of safe and unsafe redirects keeps the safe ones.
- `http://localhost:5000/cb` registered, `http://localhost:6000/cb` accepted, `http://localhost:6000/other` refused, `http://localhost.evil.com` refused.
- Unregistered redirect never causes a redirect; missing PKCE redirects with `invalid_request` and `iss`.
- Empty `state` is not echoed on success but is echoed on an error redirect. A redirect URI that already has `code=` gets it replaced.
- A wrong verifier burns the code.
- Refresh reuse at 59 s and at 61 s; family revocation also kills the newest access token.
- Refresh and bearer use after the primary URL changed; a token with an unrecorded resource is refused.
- Metadata document: redirect response, 64 KiB + 1, mismatched `client_id`, private host (no request is sent).
- Two clients with the same `client_name` get different stable agent names; a client named like a preset does not get the preset name.
- `client_secret_basic` with URL-encoded characters.

Keys and pairing
- `Authorization: <key>` without a scheme works; `Bearer Bearer <key>` fails and the audit detail says so without the key.
- Missing token never locks out. The 21st wrong token gets 429; a valid token from the same address still works.
- `cwd_` key on `/mcp`; inbox-only key on `/mcp`.
- Pairing code entered in lowercase, with spaces, without the dash; second use; concurrent use.
- Poll: approved code is returned once, then `used`; wrong poll token is 404, not 401.

Owner sign-in
- Two concurrent uses of one login link; expired against used against unknown.
- `next=//evil.com`, `next=/\evil.com`, `next=https://…` become `/`.
- CSRF token of another session; missing `Origin` with a valid token passes; wrong `Origin` fails.
- Alias host with the primary's `Origin` fails.
- Deleting the last passkey with and without OIDC; passkey counters 0/0, 5/5, 5/4.
- Access JWT without `exp`; bad Access JWT with a valid session cookie still signs in.
- Setup code after any earlier sign-in returns `setup_closed`.

Inbox and health
- `timeout=-1`, `timeout=999`, `timeout=abc`; `after` past the end.
- Poll twice with the same `after` returns the same items.
- SSE resume with `Last-Event-ID`; key revoked while a live-session stream is open.
- `/healthz` with a restricted key returns only status and version.
- File link used twice; file changed on disk returns 409; upload hash mismatch returns 422.

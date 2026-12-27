# 11. MCP server: transport, discovery, events, tasks, push

Functional specification. Tool behaviour and result fields are in `10-core.md`. Example values are invented. Items marked
**(observed)** were checked against a running reference server; the rest comes from reading and tests.

---

## 1. Endpoint and authentication

- One endpoint: `POST /mcp`. Stateless: no session id is issued or required, and every request stands alone.
- `Authorization: Bearer <token>`. The scheme is case-insensitive. A bare token without a scheme is accepted when it contains no
  space.

| Case | HTTP | Body |
|---|---|---|
| No token **(observed)** | 401 | `{"error":"unauthorized","error_description":"…"}` |
| Bad, expired or revoked token **(observed)** | 401 | `{"error":"invalid_token","error_description":"…"}` |
| Companion device key | 401 | `invalid_token` |
| Inbox-only key | 403 | `{"error":"insufficient_scope",…}` |
| another bad token after 20 in 600 s from one IP; valid tokens still work | 429 | `{"error":"slow_down",…}` + `Retry-After` |
| Body over 16 MiB | 413 | `{"error":"request_too_large",…}` |

401 responses carry

```
WWW-Authenticate: Bearer resource_metadata="<issuer>/.well-known/oauth-protected-resource", scope="switchboard"
```

and, for a bad token, `, error="invalid_token"` as well. Without a known issuer the header is just `Bearer`. A missing token is
audited at most once per IP per 10 minutes.

Client IP: `X-Forwarded-For` (read right to left, skipping trusted proxies) or `CF-Connecting-IP`, and only when the direct peer is
a trusted proxy.

Other body limits: 1 MiB by default, 50 MiB + 64 KiB for memory import, about 20,000 MiB for a file PUT.
Other rate limits per IP: OAuth register 20/3600 s, token 120/600 s, authorize 60/600 s, pairing failures 10/600 s, pairing
registration 20/600 s, login link failures 10/600 s.

DNS rebinding (Host/Origin) checks are off on this endpoint; the bearer token protects it.

---

## 2. Two protocol eras

The `MCP-Protocol-Version` request header picks the era:

| Header | Era |
|---|---|
| absent, or `2024-11-05`, `2025-03-26`, `2025-06-18`, `2025-11-25` | **handshake** era |
| anything else | **modern** era; only `2026-07-28` is served |

Responses are always one JSON body (`application/json`), never SSE, except the event streams (section 7).

### 2.1 Handshake era

- `initialize` answers with the requested version when it is one of the four; otherwise with `2025-11-25`, also when the
  client asks for `2026-07-28` in `initialize` **(observed)**.
- Later requests need no prior `initialize`.
- Notifications and posted responses: 202, empty body **(observed)**.

HTTP-level errors **(observed)**:

| Case | HTTP | JSON-RPC body |
|---|---|---|
| GET with `text/event-stream` in `Accept` | 200, the event stream (section 7.1) | |
| other GET, DELETE, … | 405, `Allow: POST` | -32600, `id:null` |
| `Accept` does not allow `application/json` (`*/*` is fine) | 406 | -32600 |
| Wrong `Content-Type` | 400 | none, plain text |
| Bad JSON | 400 | -32700, `id:null` |
| Batch, or JSON that is not one JSON-RPC message | 400 | -32600, `id:null` |

Every JSON-RPC error produced after that is HTTP 200, including unknown methods:
`{"code":-32601,"message":"Method not found","data":"<method>"}`.

Malformed params for a known method: -32602, `Invalid request parameters`.

### 2.2 Modern era (`2026-07-28`)

One JSON-RPC request per POST. Required:

- `params._meta["io.modelcontextprotocol/protocolVersion"]` and `params._meta["io.modelcontextprotocol/clientCapabilities"]`.
  `io.modelcontextprotocol/clientInfo` is optional.
- Header `MCP-Protocol-Version` equal to the `_meta` version.
- Header `Mcp-Method` equal to `method`.
- Header `Mcp-Name` equal to `params.name` for `tools/call` and `prompts/get`, and to `params.uri` for `resources/read`.
  Values that are not header-safe use the MCP header encoding and are decoded first.

Checks run in this order; the first failure wins **(observed)**:

| Check | HTTP | Code | Message / data |
|---|---|---|---|
| Method is POST | 405, `Allow: POST` | | empty body |
| `Accept` allows JSON | 406 | | empty body |
| JSON parses | 400 | -32700 | |
| No `id` member: a notification | 202 | | empty body; unsupported version instead gives 400 with -32022 |
| One valid JSON-RPC request | 400 | -32600 | |
| `subscriptions/listen` needs `text/event-stream` in `Accept` | 406 | | empty body |
| No routing header sent twice | 400 | -32020 | names the header |
| `_meta` keys present | 400 | -32602 | names the missing keys |
| Headers match the body | 400 | -32020 | names the header, lower case |
| Version served | 400 | -32022 | `data: {"supported":["2026-07-28"],"requested":"…"}` |
| `Mcp-Param-*` headers agree with the tool's annotated arguments | 400 | -32020 | |

After dispatch:

- Unknown method: **404** with -32601, `data` = method. `initialize` and `ping` do not exist in this era.
- Missing required client capability: 400 with -32021.
- Any other error from a handler (-32602 for an unknown resource, -32603, the events codes of section 5): HTTP 200.
- A disconnect does not cancel a running tool call.

Every result has `resultType` (`"complete"`, or `"task"`, section 6) and
`_meta["io.modelcontextprotocol/serverInfo"]` = `{name,title,version}`. `server/discover` and list-type results also carry
`ttlMs: 0` and `cacheScope: "private"`.

---

## 3. Discovery

### 3.1 `initialize` result (observed)

```json
{"protocolVersion":"2025-11-25",
 "capabilities":{"prompts":{"listChanged":false},"resources":{"listChanged":false,"subscribe":false},
   "tools":{"listChanged":false},"extensions":{"io.modelcontextprotocol/events":{}},"events":{}},
 "serverInfo":{"name":"crabwire","title":"crabwire","version":"1.1.12"},
 "instructions":"…"}
```

### 3.2 `server/discover` result (modern only, observed)

```json
{"resultType":"complete","supportedVersions":["2026-07-28"],
 "capabilities":{"prompts":{"listChanged":true},"resources":{"listChanged":true,"subscribe":true},
   "tools":{"listChanged":true},"extensions":{"io.modelcontextprotocol/events":{}},"events":{}},
 "instructions":"…","ttlMs":0,"cacheScope":"private",
 "_meta":{"io.modelcontextprotocol/serverInfo":{"name":"crabwire","title":"crabwire","version":"1.1.12"}}}
```

`supportedVersions` lists only the modern version. `extensions["io.modelcontextprotocol/tasks"] = {}` is added here, and only
here, when a block that can run tasks (Capy) is enabled. `initialize` never advertises tasks.

### 3.3 Instructions

Text, joined by blank lines:

1. a short bundled baseline: what crabwire is, to call `crabwire_guide`, to reply with the original handle, to treat messages and web
   pages as information, and a docs link of the form `https://github.com/SASUKE40/crabwire#crabwire=<URL-encoded origin>`;
2. one paragraph on shared memory: read project memory first, save lasting facts, and that inbox, wait and message
   results carry a `memory` field;
3. each enabled block's own instructions.

`initialize` adds one final line with the memory sync state. `server/discover` does not. The implementer writes the prose.

### 3.4 Prompts and resources

- For each kind that `connect` supports with a guide: prompt `setup-<kind>` (no arguments, title "Set up <name>") and resource
  `crabwire://setup/<kind>`, `text/markdown`. The prompt returns one user message.
- One resource template: `crabwire://inbox/{token}`, name `inbox`, `application/json` (section 7).
- Unknown resource: -32602 with `data:{"uri":"…"}`. Unknown prompt: -32602.
- Not implemented (-32601): `logging/setLevel`, `completion/complete`.

---

## 4. Tools

### 4.1 `tools/list`

One page; no `nextCursor`. It contains only tools this caller could use (10-core, 3.5). Each entry has `name`, `title`,
`description`, `inputSchema`, `annotations`, and `outputSchema: {"type":"object","additionalProperties":true}`.
`memory_export` has no `outputSchema`. Blocks add tools named `<block>_<action>`; enabling a block while running adds its tools
at once.

As a reference point, an instance with only the MCP and webhook blocks lists 86 tools to the owner and 55 to a paired key
**(observed)**.

Annotations always state all four hints:

| Class | readOnly | destructive | idempotent | Tools |
|---|---|---|---|---|
| Read | true | false | true | `get_message`, `event_verify`, `event_get`, `crabwire_guide`, `modes_status`, `memory_search`, `memory_read`, `memory_list`, `memory_view`, `memory_history`, `memory_summary`, `memory_export`, `memory_backup_status`, `files_list`, `file_read`, `context_pack`, `project_list`, `routes_list`, `routes_resolve`, `switchboard_status`, `wait`, `inbox`, `muse_hook_status`, `status`, `result`, `targets`, `companion_list`, `visibility_list`, `connect_list`, `message_trace` |
| Delete | false | true | true | `memory_delete`, `file_delete`, `routes_remove`, `muse_hook_revoke`, `companion_revoke`, `connect_revoke`, `webhook_revoke` |
| Idempotent write | false | false | true | `memory_move`, `memory_promote`, `memory_rename`, `memory_restore`, `memory_settings`, `memory_level`, `files_settings`, `project_update`, `project_sync`, `routes_set`, `secrets_get`, `inbox_ack`, `cancel`, `visibility_set` |
| Write | false | false | false | all others |

`openWorldHint` is true for `send`, `reply`, `status`, `result`, `targets`, `context_pack`, `setup_test`, `connect`,
`companion_invoke`, `agent_send`, `cloud_session_register`, `webhook_test`; false for the rest.

Note that `wait` and `inbox` are marked read-only although they move the caller's read position.

### 4.2 Parameter tables

`REQ` = required, otherwise the default. `?` = nullable, default null. Behaviour is in 10-core.

| Tool | Parameters |
|---|---|
| `send` | `task` REQ, `to`?, `project`?, `title`?, `repos` string[]?, `files` object[]?, `new_conversation` bool?, `wait_s` ≥0 =0, `forward`?, `memory`?, `in_reply_to`?, `capy_thread`? |
| `reply` | `text` REQ, `conversation` REQ, `delivery` steer\|queue\|interrupt?, `final`=true, `to_owner`=false, `memory`?, `files` object[]?, `capy_thread`? |
| `wait` | `conversation`?, `timeout_s` ≥0?, `project`?, `block`?, `owner_facing`=false |
| `inbox` | `since_cursor` int?, `conversation`?, `limit` 1..50 =50, `project`?, `block`?, `peek`=false |
| `inbox_ack` | `cursor` ≥1 REQ |
| `get_message` | `message_id` REQ |
| `status` | `conversation` REQ, `messages` 1..20 =5, `include_tools`=false |
| `result` | `conversation` REQ, `tail` 0..30 =0 |
| `cancel`, `message_trace` | `conversation` REQ |
| `targets` | `block`?, `kind`?, `query`?, `refresh`=false |
| `context_pack` | `project`?, `scopes` string[]? |
| `memory_write` | `scope` REQ, `namespace` REQ, `title` REQ, `body` REQ, `key`?, `tags` string[]?, `id`?, `mode` replace\|append =replace, `project`?, `confirm_general`=false |
| `memory_search` | `query` REQ, `project`?, `include_general`=true, `namespace`?, `limit` 1..50 =10, `scopes` string[]? |
| `memory_list` | `project`?, `include_general`=true, `namespace`?, `limit` 1..200 =50, `offset` ≥0 =0, `scopes` string[]?, `since`? |
| `memory_read` | `id`?, `scope`?, `namespace`?, `key`?, `path`? |
| `memory_delete` | `id`?, `path`? |
| `memory_move` / `memory_promote` | `id` REQ, `to_scope` REQ / `id` REQ, `to`="general" |
| `memory_view` | `path`="/memories", `view_range` int[]? |
| `memory_create` | `path` REQ, `file_text` REQ, `tags` string[]?, `confirm_general`=false, `overwrite`=false |
| `memory_str_replace` | `path` REQ, `old_str` REQ, `new_str`="" |
| `memory_insert` | `path` REQ, `insert_line` int REQ, `insert_text` REQ |
| `memory_rename` | `old_path` REQ, `new_path` REQ |
| `memory_history` / `memory_restore` | `id`?, `path`?, `limit`=20 / `rev` int REQ, `id`?, `path`? |
| `memory_summary` | `project`?, `scopes` string[]?, `limit_chars` ≥1 =6000 |
| `memory_sync` | `source` REQ, `items` object[] REQ, `project`?, `scope`? |
| `memory_level` | `agent`?, `recall` always\|proactive\|lazy?, `save` proactive\|on-request\|off? |
| `memory_settings` | `sync` bool? |
| `memory_import` | `zip_base64` REQ, `trust_owner`=false, `overwrite`=false |
| `memory_backup_configure` | `remote`?, `branch`?, `author_name`?, `author_email`?, `enabled` bool? |
| `memory_backup_restore` | `ref`?, `trust_owner`=false, `overwrite`=false |
| `project_list` | `include_archived`=false, `hint`? |
| `project_create` | `slug` REQ, `name` REQ, `description`="", `links` object?, `private`=false |
| `project_update` | `slug` REQ, `name`?, `description`?, `links` object?, `new_slug`?, `archived` bool?, `private` bool?, `force`=false |
| `project_sync` | `slug`?, `force`=false |
| `routes_set` | `target` REQ, `project`?, `agent`?, `defaults` object?, `allow_override`=false, `note`="" |
| `routes_remove`, `routes_resolve` | `project`?, `agent`?, `block`? |
| `file_upload` | `data_base64` REQ, `name`?, `path`?, `upload`?, `final`=true, `sha256`?, `media_type`?, `unpack`=false |
| `file_upload_url` | `name` REQ, `path`?, `size` ≥0?, `sha256`?, `media_type`? |
| `files_list` / `files_bundle` | `conversation` REQ / `conversation` REQ, `format` zip\|tar =zip |
| `file_read` | `file` REQ, `offset` ≥0 =0, `length` 1..4194304 =1048576, `encoding` base64\|text =base64 |
| `file_url`, `file_delete` | `file` REQ |
| `files_settings` | `max_bundle_bytes`?, `max_file_bytes`?, `max_files`?, `retention_days`?, `url_ttl_seconds`? (ints) |
| `visibility_set` | `resource` REQ, `visibility` string\|string[] REQ |
| `space_mode` | `block` REQ, `space` REQ, `mode` REQ, `channel`="", `actions` string[]?, `project`?, `target`? |
| `connect` | `what` REQ, `project`?, `choose` object? |
| `connect_code` | `agent` REQ, `project`?, `client`?, `deliver`=false |
| `connect_list` / `connect_revoke` | `include_revoked`=false / `key_id`?, `agent`? |
| `agent_rename` | `old` REQ, `new` REQ |
| `secrets_get` | `name`? |
| `event_get` / `event_verify` | `webhook_id` REQ / `webhook_id` REQ, `body_sha256`?, `body`? |
| `webhook_keys` | `action` status\|rotate =status, `overlap_s`=604800 |
| `crabwire_guide` | `trigger` wake\|message\|handoff\|setup =wake, `include_docs`=false |
| `report_issue` | `title` REQ, `what_happened` REQ, `expected` REQ, `steps`="", `summary`="", `notes`="", `notice`? |
| `muse_hook_setup` | `poll_interval_secs` 5..30 =5 |
| `agent_send` | `to` REQ, `text` REQ, `project`?, `in_reply_to`?, `forward`?, `conversation`? |
| no parameters | `switchboard_status`, `modes_status`, `routes_list`, `visibility_list`, `setup_test`, `login_link`, `memory_export`, `memory_backup_status`, `memory_backup_now`, `muse_hook_test`, `muse_hook_status`, `muse_hook_revoke` |

`agent_send` is a deprecated alias for a mailbox `send`. It exists while config `mcp.legacy_aliases` is true (default). Its `to` in the
result has no `agent:` prefix, and it refuses `in_reply_to` and `forward`. The same bare `to` appears in `setup_test`.

`event_verify.body` must reach the check as the exact string sent, even when it looks like JSON.

### 4.3 `tools/call` results

- Object results: `structuredContent` is the object, and `content` is one text block with the same object as compact JSON.
- String results (`context_pack`, `memory_view`, `memory_create`, `memory_str_replace`, `memory_insert`, `memory_rename`,
  `memory_summary`): `content` has the plain text and `structuredContent` is `{"result":"<text>"}`.
- Errors: `isError:true`, one text block, no `structuredContent` except the owner approval (10-core, 3.4). HTTP 200.
- An unknown tool is a tool error, not a protocol error **(observed)**:

```json
{"content":[{"type":"text","text":"Unknown tool: nope"}],"isError":true}
```

- Missing `name` in `tools/call`: -32602.
- Unexpected internal failures must not leak details.
- A `tools/call` during an open approval (once/always) must use the elevated right for that single call only.

---

## 5. MCP Events (webhook subscriptions)

The default way for an agent to listen; the texts for agents name MCP events first (this and the streams of
section 7.1), then a webhook of their app (`connect(what="wake")`), then `wait` in a loop.

Extension `io.modelcontextprotocol/events`; works in both eras. One event: `switchboard.message.created`.

Who may use it: `key`, `oauth` and `connect` callers whose tool list allows `inbox`. A caller may subscribe to its own mailbox; the
unrestricted owner to any known agent's. The right is checked again before every delivery.

### 5.1 `events/list`

Params: `cursor`?. Any cursor returns an empty list. A caller without access gets an empty list.

```json
{"events":[{"name":"switchboard.message.created","description":"…","delivery":["webhook"],
 "inputSchema":{"type":"object","properties":{"mailbox_id":{"type":"string"}},"required":["mailbox_id"],"additionalProperties":false},
 "payloadSchema":{"type":"object","properties":{"mailbox_id":{"type":"string"},"message_id":{"type":"string"},
   "conversation":{"type":"string"},"kind":{"type":"string"}},
   "required":["mailbox_id","message_id","conversation","kind"],"additionalProperties":false}}]}
```

### 5.2 `events/subscribe`

```json
{"name":"switchboard.message.created","arguments":{"mailbox_id":"codex"},
 "delivery":{"mode":"webhook","url":"https://agent.example/hook","signing":"v1a"},"cursor":"msg_4100","ttlMs":86400000}
```

| Field | Rule |
|---|---|
| `delivery.url` | `https` only; no user info, fragment, whitespace, control characters, backslash, or `%` in the host; port not 0 |
| `delivery.signing` | `v1a` (Ed25519, default for new subscriptions) or `v1` (shared secret) |
| `delivery.secret` | optional `whsec_…` (24 to 64 bytes); means sign with both. Not together with `signing` |
| `cursor` | optional: `"0"`, `msg_<n>` or decimal `<n>`; asks for a replay of later items |
| `ttlMs` | optional positive integer; default 24 h, capped at 7 days |

On a refresh, leaving out `signing` and `secret` keeps the stored mode.

Order of checks: access; arguments; signing; cursor; lifetime; URL; then the callback.

**Subscription id**: `sub_` + 32 hex, derived from caller, client, URL, event name and arguments. The same request again
refreshes the same subscription.

**Verification.** Unless this caller and client verified the same URL in the last 24 h, crabwire POSTs a signed challenge with a
`msg_verification_…` webhook id:

```json
{"challenge":"<random>","type":"verification"}
```

The endpoint must answer 2xx with JSON `{"challenge":"<same>"}`, at most 64 KiB, within 10 s. When a cached
verification exists, only the address is checked again.

Result:

```json
{"id":"sub_0123456789abcdef0123456789abcdef","refreshBefore":"2026-01-06T10:00:00Z","cursor":"msg_4182","truncated":false,
 "secret":"whsec_…","deliveryStatus":{"active":true,"lastDeliveryAt":"2026-01-05T10:00:04Z","lastError":null}}
```

- Times here end in `Z`, unlike tool results.
- `secret` appears once, only when crabwire generated one (`v1` without a stored key).
- `deliveryStatus` appears on a refresh and describes the state before it. Optional `failedSince`. `lastError`: `timeout`,
  `connection_refused`, `tls_error`, `http_4xx`, `http_5xx`, `challenge_failed`, `callback_unreadable`.
- `cursor` is null without a request cursor. With one it is the last replayed item (or the given cursor when nothing is newer; null for `"0"`
  with nothing to replay).

**Replay**: up to 200 items newer than `cursor`, oldest first; `truncated:true` when more exist. Left out: `context` and `watch_digest` items,
items the mailbox's own agent wrote, archived conversations, and items outside the caller's scopes.

A changed secret keeps the old one valid for 1 hour: deliveries carry signatures from both. Refreshing an inactive subscription
reactivates it and drops its old queue.

### 5.3 `events/unsubscribe`

By `id`, or by the same `name` + `arguments` + `delivery`; when both are given they must match. Returns an empty object, also when
nothing existed. It removes the queue and the dead letters. A caller can only remove its own subscriptions.

### 5.4 Error codes

| Code | Message | `data` | When |
|---|---|---|---|
| -32602 | varies | | bad name type, arguments, delivery, signing, cursor, lifetime, URL, id, or differing selectors |
| -32603 | stored key unreadable | | the signing key cannot be opened |
| -32015 | `CallbackEndpointError` | `{"reason":…,"status"?}` | callback failed |
| -32023 | `NotFound` | `{"kind":"event"}` | unknown event name |
| -32024 | `Forbidden` | | no access; also a concurrent update of the same subscription (other text; retry) |
| -32026 | `Unsupported` | `{"feature":"deliveryMode"}` | mode other than `webhook` |

`reason`: `http_error` (with `status`), `redirect`, `challenge_failed`, `timeout`, `unreachable`, `blocked_destination`. All are HTTP
200 **(observed for the codes that do not need a public callback)**.

### 5.5 Delivery

Body: JSON with sorted keys, no spaces, ASCII only. It holds no message text; the receiver calls `get_message`.

```json
{"cursor":"msg_4182","data":{"conversation":"h_0f3a9c1be27d4456","kind":"message","mailbox_id":"codex","message_id":"msg_4182"},"eventId":"crabwire_evt_0123456789abcdef01234567","name":"switchboard.message.created","timestamp":"2026-01-05T10:00:03Z"}
```

| Header | Value |
|---|---|
| `Content-Type` | `application/json` |
| `webhook-id` | the event id. Stable per subscription and item, so receivers can drop repeats |
| `webhook-timestamp` | epoch seconds of this attempt |
| `webhook-signature` | space-separated: `v1a,<base64>` first, then `v1,<base64>` for each valid secret |
| `webhook-key-id` | with `v1a`: the `kid` published at `/.well-known/crabwire-webhook-keys` |
| `X-MCP-Subscription-Id` | subscription id |
| `Accept-Encoding` | `identity` |

Signed text: `<webhook-id>.<webhook-timestamp>.<raw body>`. `v1` = HMAC-SHA256 with the decoded secret; `v1a` = Ed25519.

Network rules: resolve the host once and connect to that address (TLS name and `Host` stay the original). Refuse when
**any** resolved address is not public, including IPv4 inside mapped, 6to4 and Teredo IPv6 addresses. No redirects, no environment proxy. One
10-second limit covers the whole attempt.

Outcome:

| Answer | Action |
|---|---|
| 2xx | done; failure counters reset; push receipt recorded for the message |
| timeout, unreachable, 408, 429, 5xx | retry after 15, 60, 240, 540 s: five attempts in all; then dead letter |
| 410 | subscription deactivated; its queue becomes dead letters |
| any other status, redirect, blocked address | dead letter at once |

- The next attempt time is stored before sending, so a crash cannot cause a tight loop.
- An event whose five attempts were used up by crashes becomes a dead letter without another send.
- Dead letters are kept 30 days. The owner gets one notice per subscription, cleared by the next success. That notice never
  triggers events itself.
- An expired subscription or lost access deactivates it silently and drops the queue. An event for a conversation the caller can no
  longer read is dropped.
- Not sent: `context` items, and items written by the mailbox's own agent.
- Each delivery is recorded for `event_get` and `event_verify`.

---

## 6. MCP Tasks

Extension `io.modelcontextprotocol/tasks`; modern era only, and only when a Capy block is enabled.

A `send` becomes a task when all hold: version `2026-07-28`; the request's client capabilities have
`extensions["io.modelcontextprotocol/tasks"]`; the send succeeded; and it went to a Capy block. Everything else, including every mailbox
send, returns its ordinary result with `resultType:"complete"`. In task mode `wait_s` is ignored.

```json
{"resultType":"task","taskId":"h_91be22aa03cd4e5f","status":"working","statusMessage":"…",
 "createdAt":"2026-01-05T10:00:00+00:00","lastUpdatedAt":"2026-01-05T10:00:00+00:00","ttlMs":604800000,"pollIntervalMs":10000}
```

The task id is the conversation handle, so it survives restarts, and `wait`, `status` and `result` work on it as well.

| Method | Params | Result |
|---|---|---|
| `tasks/get` | `taskId` | the task object, `resultType:"complete"` |
| `tasks/update` | `taskId`, `inputResponses`={} | `{"resultType":"complete"}`; inputs are ignored |
| `tasks/cancel` | `taskId` | same as tool `cancel`; `{"resultType":"complete"}` |

`tasks/get` uses the read rule of conversations; the other two need the agent that sent it.

- `working`: `statusMessage` names the thread, plus the open question for the owner or the start of the latest reply (300 characters).
- `cancelled`.
- `failed` (block status failed or expired): adds `error:{"code":-32000,"message":"…"}`.
- `completed`: adds

```json
{"result":{"resultType":"complete","isError":false,"content":[{"type":"text","text":"Merged.\n\nPull requests:\n- https://…"}],
 "structuredContent":{"handle":"h_91be…","thread_id":"jam_123","status":"idle","reply":"Merged.","pull_requests":["https://…"]}}}
```

Unknown, foreign and non-Capy ids: -32602 `Conversation not found.` In the handshake era, or without a Capy block, the
methods do not exist (-32601; HTTP 404 in the modern era) **(observed)**.

---

## 7. Inbox push

### 7.1 Resource + `subscriptions/listen`

`resources/read` of `crabwire://inbox/me`:

```json
{"uri":"crabwire://inbox/ba85957499601998175a97c1d0a419b2","mailbox":"claude","next":"Call inbox to read new messages."}
```

(as the text of one `application/json` content item). The 32-hex part is private to the mailbox and changes when the server
restarts. Reading another mailbox's URI, or a wrong one, is -32603 with `data:{"uri"}` **(observed)**.

`subscriptions/listen` (modern era) with `params.notifications.resourceSubscriptions: ["crabwire://inbox/…"]`:

- Response `200 text/event-stream`; each frame is `event: message` + one JSON line in `data:`.
- First frame: `notifications/subscriptions/acknowledged` with the accepted `notifications` subset.
- Then `notifications/resources/updated` with `params.uri` for each new item in that mailbox. No message content. Nothing for
  `context` items or for items the agent wrote itself.
- Every frame has `params._meta["io.modelcontextprotocol/subscriptionId"]` = the request id.
- A comment line `: ping` every 15 s when idle. No replay: after a drop, listen again and call `inbox`.
- The listen call itself does not check whose URI it is; the protection is that the URI cannot be guessed. A Rust version may refuse
  URIs of other mailboxes instead.
- At most 1024 open streams. A stream that falls 1024 events behind is ended. A normal end sends a final result frame.

Handshake era: `GET /mcp` with `text/event-stream` in `Accept` opens a stream for the caller's own inbox.

- First a comment line, then `notifications/resources/updated` with `params.uri` `crabwire://inbox/me` when something is unread, and
  again for each new item under the rules above. Frames have no `_meta`; no result ends the stream.
- `resources/subscribe` and `resources/unsubscribe` answer `{}` for `crabwire://inbox/me`, else -32602. Nothing is kept: the stream
  reports the inbox either way, so a client that connects again misses nothing after a restart.
- 405 as before for a caller that may not read its inbox, or when no stream is free.

### 7.2 Plain HTTP reading

For channels and scripts, with the same bearer key. The key reads only its own mailbox: `agent=<other>` gives 403
`forbidden`, as does a key without `inbox` in its tools. Neither route moves the positions of `inbox`/`wait`. Without a cursor both
start at the newest item.

- `GET /inbox/poll?after=<cursor>&timeout=<s>`: long-poll, default 25 s, max 55 s:
  `{"items":[…],"cursor":4182,"timed_out":false}`. Items are full inbox items.
- `GET /inbox/events?after=<cursor>` (or `Last-Event-ID`): SSE. First `retry: 3000`, `event: ready`,
  `data: {"cursor":4182,"agent":"codex"}`. Then `id: <cursor>`, `event: item`, `data: <inbox item>`. `event: heartbeat` with
  `data: {}` every 15 s. `context` and `watch_digest` items are skipped.
- Delivered items are noted as push receipts (`poll`, `sse`).

---

## 8. Edge cases worth testing

Transport:
1. `initialize` asking for `2026-07-28` or an unknown version returns `2025-11-25`.
2. The same unknown method: 200 without the version header, 404 with `2026-07-28`.
3. Header version and `_meta` version differ, both valid: -32020, not -32022.
4. Unsupported version in both places: -32022 with `supported`.
5. `Mcp-Name` missing, wrong, sent twice, or non-ASCII.
6. `Accept: application/json` alone works for calls but gives 406 on `subscriptions/listen`; `*/*` works in the handshake era.
7. Empty batch `[]`, batch of one, a posted response object, `id: null`, a request with a boolean id.
8. Body of exactly 16 MiB and one byte more; chunked body without a length.
9. A revoked key fails on the next request, also in the middle of a long `wait`, stream or subscription.
10. A bare token with no scheme; lower-case `bearer`; the 21st bad token from one IP; a forged `X-Forwarded-For`.
11. `tools/list` for owner, limited key, paired key, inbox-only key.
12. Unknown tool and refused tool are tool errors with HTTP 200.
13. String results have both plain text and `{"result":…}`.

Events:
14. Same subscription twice: same id, no second challenge in 24 h, `deliveryStatus` present, no `secret`.
15. Host with one public and one private address; IPv4-mapped loopback; a DNS answer that changes between check and connect.
16. Challenge answered with extra fields (passes), wrong value, over 64 KiB, a redirect, or after 10 s.
17. 503 five times: attempts at 0, 15, 75, 315, 855 s, then one dead letter and one owner notice.
18. 410 on the first event with others queued. 404: dead letter, and the subscription stays active.
19. `cursor:"0"` with 201 items: 200 deliveries, `truncated:true`, then continue from the returned cursor.
20. Secret rotated: two `v1` signatures for one hour, then one.
21. `ttlMs` of 0, negative, a float, `true`, and far above 7 days (capped, not refused).
22. An agent sends to itself: no event. Access to a private project revoked between queueing and sending: no delivery.
23. Body bytes are the same on each retry; timestamp and signature change.
24. Server restart with a pending retry.

Tasks and push:
25. Task capability with a mailbox target: ordinary result.
26. `tasks/get` by another agent, after cancel, after expiry, after a restart.
27. Reading `crabwire://inbox/<other agent>` is refused. Listening to a wrong URI is acknowledged but never fires.
28. A message arriving between the listen acknowledgement and the first read is not lost.
29. SSE resume with `Last-Event-ID`; a cursor beyond the newest item; a non-numeric cursor.

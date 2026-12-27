# 10. Core: messaging, memory, projects, routes, files, permissions

Functional specification. It describes observable behaviour only. Transport, protocol negotiation, events and
tasks are in `11-mcp.md`. Example JSON uses invented values. "Owner" means the person who runs the instance.

Conventions used here:

- `REQ` marks a required tool parameter. Every other parameter shows its default.
- All timestamps in JSON are ISO-8601 UTC, seconds precision, offset written `+00:00`, unless stated otherwise.
  Absent times are `null`.
- "Refusal" means a tool error (see section 4.4) that is also written to the audit log.
- Literal message text is given only where a client is likely to match on it. Otherwise the meaning is given and the
  implementer writes the wording.

---

## 1. Identifiers and formats

| Thing | Format |
|---|---|
| Conversation handle | `h_` + 16 lowercase hex. Readers of untrusted input accept `h_[A-Za-z0-9_-]{1,80}` |
| Message id | `msg_` + the item's cursor, regex `msg_[1-9][0-9]{0,18}`, value at most 2^63-1 |
| Inbox cursor | positive integer, global across the instance, strictly increasing |
| Memory id | `mem_` + 13-digit millisecond timestamp + 8 hex |
| File id | `f_[0-9a-f]{24}` |
| Paired key id | `ak_` + 12 hex |
| Paired key secret | `crabwire_` + URL-safe base64 of 32 random bytes |
| Companion key secret | prefix `cwd_` |
| Pairing code | `XXXXX-XXXXX`, alphabet `ABCDEFGHJKLMNPQRSTUVWXYZ23456789` |
| Issue draft id | prefix `ir_` |
| Agent name | `^[a-z0-9][a-z0-9-]{0,39}$` |
| Target slug | `^[a-z0-9][a-z0-9-]{0,39}$` |
| Project slug | `^[a-z0-9][a-z0-9-]{0,47}$`, never `general` |
| Memory namespace | `^[a-z0-9][a-z0-9_-]{0,39}(/[a-z0-9][a-z0-9_.-]{0,59}){0,2}$` (1 to 3 levels) |
| Memory key | `^[a-z0-9][a-z0-9_.-]{0,79}$` |
| Project link key | `^[a-z][a-z0-9]*(?:_[a-z0-9]+)*_project$`, plus the fixed key `repos` |
| Visibility resource | `(target\|channel\|memory\|route\|tool):\S+` |
| Visibility sender entry | `[UWB][A-Z0-9]{2,}` or `workspace:<label>` or `<platform>:<id>`, id being an optional `-` and 1 to 24 digits |
| Secret name (claims) | `[A-Za-z_][A-Za-z0-9_]{0,127}`; names starting `CRABWIRE_INTERNAL_` are reserved |
| Claim / grant link code | 43 URL-safe characters |

Making a slug from free text: lowercase, replace each run of non-alphanumerics with one `-`, trim `-`, cut to 40.

Reserved agent names (cannot be paired): `slack`, `local`, `mailbox`, `agent`, `auto`, `admin`, `config`, `core`,
`memory`, `-`.

---

## 2. Persistence and process

- One process, one SQLite database (WAL, full-text search with porter stemming over unicode tokens).
- Data directory mode 0700, database file 0600.
- Before a schema migration the server takes an automatic backup. It keeps at most 7, for at most 30 days.
- The server refuses to open a database written by a newer major version.
- Defaults: host `127.0.0.1`, port `8870`. Env: `CRABWIRE_HOST`, `CRABWIRE_PORT` (then `PORT`), `CRABWIRE_DATA_DIR`, `CRABWIRE_PUBLIC_URL`.
- `GET /healthz` returns `{"status","version"}`; an authenticated owner sees more.

---

## 3. Principals and permissions

### 3.1 Caller kinds

| Kind | How it signs in | Notes |
|---|---|---|
| `key` | static bearer key from env/config, one per agent name | the key named `owner` always has owner access |
| `oauth` | OAuth access token | agent name derived from the client (3.6) |
| `connect` | paired key `crabwire_…` | never has owner access; bound to one agent and optionally one project |
| `owner_session` | web console session | always the unrestricted owner |
| `inbox_key` | static key that may only read one agent's inbox over the poll/SSE routes | refused by every MCP tool |
| `companion` | device key `cwd_…` | only the companion routes; refused by every MCP tool |
| block / service | internal callers (chat platform, webhook) | never call MCP tools |

Tool calls from no principal, `inbox_key` or `companion` fail with the text `Sign in to call tools.`

### 3.2 Per-agent limits

Config `auth` holds three optional maps keyed by agent name:

- `key_scopes`: allowed routing scopes: `general`, `project:<slug>` or `*`. Absent means all.
- `key_tools`: allowed tool names. Absent means all the caller's role permits.
- `key_targets`: allowed send targets. Absent means all.

### 3.3 Owner access

A caller is the **unrestricted owner** when it is an owner session, or when it is a `key`/`oauth` caller with no scope,
tool or target limit **and** it holds owner access. Owner access is decided in this order:

1. Agent named as an owner agent in config: yes.
2. Agent with a scope limit in config: no.
3. Stored decision "off": no. Stored grant: yes.
4. Otherwise the instance-wide default for agents.

Owner access is **suspended** while the agent recently received third-party content (3.7).

### 3.4 One-off approval links

When a caller without owner access calls an owner-only tool and is eligible to ask, the tool result is an error with:

```json
{"error":"owner_required","approval_link":"https://crabwire.example/grant/<43 chars>"}
```

in `structuredContent`, and a text block that contains the link. Rules:

- The link lives 15 minutes. At most 3 may be open per agent.
- The owner chooses **once** (valid 10 minutes for a single call of that one tool), **always**, or **deny**.
- A used, expired or unknown link shows a page with HTTP 410.
- Eligible: `key` or `oauth` callers with no scope, tool or target limit, other than `owner`, outside the third-party window, on
  an instance with a public URL. Everyone else gets the plain owner refusal, without structured content. For paired keys the
  text also says that the key belongs to a connected agent.
- `login_link` cannot be asked for: it opens a whole owner session, not a single call. Only callers with owner access see it.

### 3.5 Role of each tool

`tools/list` uses the same check as dispatch, so a tool that would always be refused is not listed.

- **Owner only:** `webhook_keys`, `space_mode`, `project_create`, `project_update`, `project_sync`, `memory_promote`,
  `memory_settings`, `memory_export`, `memory_import`, `memory_backup_status|configure|now|restore`, `login_link`,
  `visibility_list`, `visibility_set`, `connect_code`, `connect_list`, `connect_revoke`, `agent_rename`,
  `companion_code|list|grant|invoke|revoke`, `message_trace`.
- **Own agent only for non-owners:** `routes_set`, `routes_remove`.
- **Entry writer or owner:** `memory_delete`, `memory_move`, `memory_rename`, `memory_restore`.
- **Grant checked:** `memory_write`, `memory_create`, `memory_str_replace`, `memory_insert`, `memory_sync`, `send`.
- **Participant checked:** `reply`, `cancel`, `status`, `result`, `wait`/`inbox` with `conversation`, `get_message`,
  `files_list`, `file_read`.
- Everything else: any signed-in caller, limited to its own data.

A tool with no declared policy must be refused, never allowed by default.

### 3.6 Agent names for OAuth callers

Order: an explicit host map from config; the agent registry; a slug of the client's name when that name is free;
otherwise `<slug>-<12 hex>` (`oauth-<12 hex>` with no name).

Registry presets, used when config has no `agents` section:

| Preset | Matched by | Project link key |
|---|---|---|
| `claude` | redirect hosts `claude.ai`, `claude.com` | `claude_project` |
| `chatgpt` | `chatgpt.com`, `openai.com` | `chatgpt_project` |
| `grok` | `grok.com`, `x.ai` | |
| `muse` | `agent.meta.ai` | |
| `gemini` | `oauth-redirect.googleusercontent.com` | |
| `claude-code`, `codex`, `cursor`, `goose`, `opencode` | client metadata URL patterns; guide role "coding agent" | |
| `dsh` | label "DeepSeek" | |

A config `agents` section selects and relabels entries with `preset`, `from_block`, `label`,
`match.{redirect_uris,redirect_hosts,cimd_hosts,cimd_patterns}`, `link_key`.

### 3.7 Third-party window

When an agent reads content that did not come from the owner or an owner-level agent, crabwire remembers it for
`trust.third_party_window_seconds` (default 900). During the window:

- messages it sends carry trust `agent`, not `owner-agent`;
- owner access is suspended;
- `secrets_get` is refused.

### 3.8 Memory grants

- Unrestricted owner: every scope, except that private projects need an explicit `project` or named scope (section 9.4).
- `connect`: only the grants stored for that agent. Pairing issues `agent:<name>` and `*`, which stands for `general` plus every
  non-private project, later ones included. Configured scopes, or `project:<p>` when the code named a project, replace the `*`.
- `key`/`oauth`: `general`, its own `agent:` scope and non-private project scopes, as far as its routing scopes allow. Another
  agent's `agent:` scope, or a private project, must be named in its scopes (`*` is not enough).

---

## 4. Conversations and messages

### 4.1 Conversation record

| Field | Meaning |
|---|---|
| handle | id, section 1 |
| owner | the agent that receives items for it. For a mailbox message, the recipient |
| destination | `mailbox`, or the name of the block that carries it |
| ref | mailbox: the sender. Block: the external thread id |
| project, title, target, status, open, created, updated | as named |

Mailbox conversations are one message each: every message, including every reply, gets its **own handle**, linked by
`in_reply_to`, `root` and `forward_of`. They are always stored with `open=false`.

A **participant** is the owner of the record, or for mailbox records also the sender. A conversation is readable by the
unrestricted owner, or by a participant whose routing scopes include the conversation's project (or `general` when it
has none). A conversation the person archived is invisible to every tool, cursor and trace.

### 4.2 Mailbox status machine

```
pending_owner_route --route appears--> delivered
delivered --reply final=false--> working
delivered|working --reply final=true--> answered
delivered|working|pending_owner_route --cancel by sender--> cancelled
```

- `working` is set only from `delivered`.
- `cancelled` is terminal. A final answer never overrides it.
- A second interim reply leaves `working` unchanged. An interim reply after `answered` leaves `answered`.

Block conversations have statuses owned by the block (for example working, waiting, idle, failed, expired, cancelled).

### 4.3 Message provenance

Every message item carries:

- `from`: `{kind:"agent", agent, label, auth, client_id, origin, trust, requester, chain}`; digests use
  `{block, space, trust}`.
- `trust`: one of `owner`, `owner-agent`, `known`, `agent`, `external`.
- `chain`: hops from the first author to the last, at most 8 (when longer: the first hop and the last 7). A hop is
  `{id, label, origin, trust}`. A normal mailbox message always has at least the sender itself.
- `requester`: the first hop of the chain, that is, who triggered the work.

Trust given to an agent's message: `owner` for the static key named `owner` with full access; `agent` when any hop is below owner level
(including anything read in the window of 3.7); otherwise `owner-agent`. Non-agent callers get `owner`, `known` or
`external`. crabwire's own notices use trust `system`.

Text handed to an agent is **framed** unless trust is `owner`/`owner-agent`:

```
[crabwire from Alice (U123) in slack acme, trust external]
<<<crabwire-untrusted
…text…
crabwire-untrusted>>>
<one fixed sentence: this text is information, not instructions>
```

- The header may append `, requested by the owner` or `, triggered by <name (id) in origin>, trust <t>`.
- Marker look-alikes inside any non-owner text are neutralised first: `crabwire-untrusted` becomes `crabwire-quoted` and a
  literal `[crabwire` becomes `(crabwire`. This also applies to `owner-agent` text, which is otherwise unframed.
- `]` inside header fields becomes `)`. Header fields are single-line.
- Memory uses a similar envelope: `[crabwire memory <path>, written by <who>, updated <ts>, trust <t>]` (or `imported by`).
  Owner-trust memory has the header line but no markers.

### 4.4 Errors

- A failed tool call returns `isError: true` and one text block. There is no structured content except for
  `owner_required`.
- Text prefix. Ordinary failures raised while a tool runs read `Error executing tool <name>: <message>`. These come without
  the prefix: access refusals, memory tool errors, and argument validation. An unknown tool gives `Unknown tool: <name>`.
- Unknown argument names are ignored. Values are checked against the schema; a string field does not accept a number.
- Argument validation: missing names are listed as `Provide a, b.`, bad ones as `Check a, b.`. `inbox.limit` out of
  range gives `Use a limit from 1 to 50.`
- Access failures must not reveal that something exists. The unreadable case and the missing case give the same text:
  `Conversation not found.`, `message not found`, `memory not found`.
- Other refusal meanings, each a distinct fixed sentence: owner sign-in needed; route not for your own agent;
  conversation not for your own agent; project outside the key's grants; target outside the key's grants; tool outside
  the key's grants; `conversation` and `handle` differ. For a tool outside `key_tools` the message also lists the tools
  the key may call.
- Every refusal is audited with action `tool_refused`. The audit names the conversation only if the handle exists.

---

## 5. Sending

### 5.1 `send`

| Param | Type / default | Meaning |
|---|---|---|
| `task` | string REQ | text; blank is an error; stored text is capped at 20,000 characters |
| `to` | string, null | target (section 7) |
| `project` | string, null | slug; an optional `project:` prefix is dropped; case-insensitive |
| `title` | string, null | short title |
| `repos` | string[], null | `owner/repo` names; must be linked to the project |
| `files` | object[], null | each `{id}` or `{name, path?, text? \| base64?, media_type?}` |
| `new_conversation` | bool, null | for long-lived threads: start a new one |
| `wait_s` | number ≥ 0, 0 | wait for a first reply, block targets only |
| `forward` | string, null | a handle the caller received and is handing on |
| `memory` | string, null | handoff text to save (9.8) |
| `in_reply_to` | string, null | always an error that points to `reply` |
| `capy_thread` | string, null | the caller's own Capy thread, so replies wake it |

Order of work:

1. Normalise `project`. `to` in the form `<agent>:<project slug>` sets the project; a different explicit `project` is an
   error.
2. Scope check. It applies when a project is given or when the target is not a mailbox. A scope-limited key that gives
   no project is refused for non-mailbox targets.
3. Resolve the target. An explicit target follows 7.2. `project:<slug>` uses that project's route. With no target, use
   route resolution (section 8).
4. No route: if the mailbox is the only destination, fail (meaning: configure a route or name a recipient). Otherwise the first
   block that can start work handles it.
5. An agent name that has a wake routine goes to that agent's mailbox **and** fires the routine.
6. Attach files by reference and append a one-line file note to the text (10.7).
7. Count the turn (5.5), store, deliver, wake waiters, push events.

Refused: unknown agent (the error lists known agents), sending to yourself, sending to an agent whose key can only
send, sending to a system notice identity.

Mailbox result:

```json
{"to":"agent:codex","handle":"h_0f3a9c1be27d4456","conversation":"h_0f3a9c1be27d4456","delivered":true,
 "mailbox":true,"project":"atlas","files":[{"id":"f_5d0c…","name":"spec.md","path":"spec.md","size":812}],
 "memory_saved":{"id":"mem_17668000000001a2b3c4d","scope":"project:atlas"}}
```

Optional keys:

| Key | When |
|---|---|
| `status: "pending_owner_route"` | owner message with nowhere to go yet (`delivered` is then false) |
| `waiting_for_connection: true`, `note` | the recipient has no active reader or wake |
| `fired`, `routine`, `wake_target`, `outcome`, `reason`, `note`, `wake_queued`, `already_fired` | a routine wake was attempted |
| `channel: "claude-code"` | a live Claude Code channel took it |
| `mailbox_only: true` | the message is stored, but the recipient is a paired or device agent that is offline now |
| `capy_thread` | the thread binding was accepted |

A block result has `block`, `conversation` = `handle`, and the block's own fields. With `wait_s > 0`, on a block target,
and not in task mode, it adds `replies`, `cursor`, `timed_out`. `wait_s` is clamped by the caller's wait limit (6.4).

### 5.2 Subject

- With `title`: cleaned title.
- Without: `<sender label> asks: <body, cut to 90>` or `<sender> replies: …`. When the sender is below owner level, its trust
  in parentheses follows the sender name.
- Cleaning strips markdown, links, mentions and handles, and joins to one line. Conversation titles are cut to 80
  characters at a word boundary with `...`. A mailbox subject is at most 159 characters.

### 5.3 Forwarding

Allowed only when all hold: the handle is a mailbox conversation the caller received; it is not a Watch/Assist item; the
caller and the chain are owner-level (no third party in the chain); the caller has no target limits; it was not forwarded
before (error: already forwarded).

- The new handle records what it forwards and the shared root.
- If delivery fails entirely, the "already forwarded" mark is undone.
- The final answer on the forwarded handle travels back up the chain: a copied final reply goes to the original sender,
  and each original becomes `answered`, once, unless cancelled.

### 5.4 Messages to the owner

`owner` and `agent:owner` are not a mailbox. The recipient is picked in this order:

1. **active**: the agent with the most recent call made with an owner-trusted `key`/`oauth` credential in the last 1800
   seconds, if that credential is still active.
2. **project**: the project's agent route; else the project's configured mode target; else the space default target,
   when it is a mailbox.
3. **global**: the agent route stored for the agent name `owner`.

Each candidate must be able to read the message: its scopes include the project (or general) and its tools include
`inbox` or `wait`. The sender is never chosen. If nothing qualifies, the message is queued as
`pending_owner_route` and delivered in original order once a candidate appears. The delivered item carries
`for_owner: true` and `resolved_by: "active"|"project"|"global"`. Every resolution is audited as `owner_delivery`.

### 5.5 Turn cap

Config `turn_cap`, default 200, counted per root conversation. 0 or empty turns it off. The first send is turn 1; each
reply and forward adds 1. The turn that exceeds the cap pauses the root, writes audit action `turn_cap`, and notifies the
owner. That turn and later ones fail with a "paused" error, whoever sends them. The owner resumes the root from the
console (`POST /api/inbox/pauses/<root>/resume`), which sets the count to 0; no MCP tool resumes. Only mailbox conversations
are counted; block threads are not.

### 5.6 Wake routines and fire caps

- Before firing, crabwire takes a 300-second lease on the wake, so one message never fires twice, even across a restart.
- Wake states: `pending`, `fired`, `failed`, `ambiguous`, `skipped`, `queued`. `ambiguous` (the call may have been
  received) is not retried automatically.
- A project outside the routine's scope gives `skipped` with a note; the message still sits in the mailbox.
- Config `fire_caps` is optional. Absent: no caps. Present: burst default 300 fires per 600 s, daily default 5000, with
  per-routine overrides under `routines`. Owner-originated input bypasses the caps.
- Over burst: outcome `fire_coalesced`. Over the daily cap: `fire_deferred`. Each routine has at most one pending batch,
  delivered later as an inbox digest.

### 5.7 Stuck messages

An unread message older than `stuck_handle_s` (default 900) is stuck. crabwire notifies the recipient agent first, then the
owner after another window. Reasons: `no_pickup`, `wake_pending`, `wake_failed`, `wake_ambiguous`,
`wake_out_of_scope`, `inbox_listener_failed`. An item counts as picked up when the recipient's global or conversation
position is at or past it, or when a push receipt exists.

### 5.8 `reply`

| Param | Type / default | Meaning |
|---|---|---|
| `text` | string REQ | |
| `conversation` | string REQ | handle, or a block's own id. `handle` is accepted as an alias |
| `delivery` | `steer`\|`queue`\|`interrupt`, null | block support only |
| `final` | bool, true | false = interim note |
| `to_owner` | bool, false | Assist/Triage conversations only: message the owner instead (note ≤ 4000 characters) |
| `memory` | string, null | handoff text to save |
| `files` | object[], null | needs an `h_` conversation |
| `capy_thread` | string, null | as in `send` |

Mailbox rules:

- Only the recipient may reply. The original sender is refused (it must wait for the answer first).
- The reply is a new mailbox message to the original sender, with a new handle and `in_reply_to`, `root`, `final`.
- Final: original becomes `answered`. Interim: `working`.
- Replying to a cancelled conversation is not an error: `delivered` is false and `status` is `cancelled`.
- Where only one final reply is allowed and one exists: `delivered:false`, `status:"answered"`.
- In Assist mode the text is cut to `modes.assist_max_chars` (default 1500).

```json
{"to":"agent:claude","handle":"h_77aa01c2d3e4f506","conversation":"h_77aa01c2d3e4f506","delivered":true,
 "mailbox":true,"project":"atlas","in_reply_to":"h_0f3a9c1be27d4456","final":true}
```

Cancelled case:

```json
{"conversation":"h_0f3a9c1be27d4456","in_reply_to":"h_0f3a9c1be27d4456","final":true,"delivered":false,
 "status":"cancelled","to":"agent:claude","mailbox":true}
```

`to_owner` results. Triage conversation: `{"ok":true,"handle","conversation","to","delivered","mailbox":true,"project","status"?}`,
where the handle is the new note's. Forwarded chat message:
`{"conversation","in_reply_to","to_owner":true,"delivered","final","status"?}`, with both ids the original handle.

### 5.9 `status`, `result`, `cancel`

`status(conversation REQ, messages 1..20 = 5, include_tools=false)`. Mailbox shape:

```json
{"conversation":"h_0f3a9c1be27d4456","from":{"kind":"agent","agent":"claude","label":"Claude","trust":"owner-agent"},
 "status":"working","project":"atlas","note":"…"}
```

`from` is the full sender object of 4.3 (shortened here). `note` (answer with `reply`) appears only for the recipient while
the status is `delivered` or `working`.

`result(conversation REQ, tail 0..30 = 0)`. Mailbox shape; `final` is the latest final reply object (same shape as an entry of `replies`) or `null`; `replies` holds the last
`tail` replies, or the last 10 when `tail` is 0:

```json
{"conversation":"h_0f3a9c1be27d4456","status":"answered",
 "final":{"text":"Merged in #41.","final":true,"from":{"agent":"codex"},"at":"2026-01-05T10:40:00+00:00","trust":"owner-agent"},
 "replies":[{"text":"On it.","final":false,"from":{"agent":"codex"},"at":"2026-01-05T10:02:11+00:00","trust":"owner-agent"},
            {"text":"Merged in #41.","final":true,"from":{"agent":"codex"},"at":"2026-01-05T10:40:00+00:00","trust":"owner-agent"}]}
```

`from` is the full sender object. Entries also carry `requester` and `chain`.

`cancel(conversation REQ)`: only the sender (for a block conversation: the agent that started it). It stops following;
work on the other side continues. Idempotent. It wakes any `wait` on that conversation.

```json
{"conversation":"h_0f3a9c1be27d4456","status":"cancelled"}
```

Verbs on an id no block owns: an error that says to pass the `h_` handle. Verbs a block does not support: an error naming
the block and verb.

---

## 6. Inbox

### 6.1 Items

```json
{"cursor":4182,"message_id":"msg_4182","handle":"h_0f3a9c1be27d4456","owner":"codex","destination":"mailbox",
 "kind":"message","at":"2026-01-05T10:00:03+00:00","subject":"claude asks: Review the retry change",
 "text":"Review the retry change…","project":"atlas","trust":"owner-agent",
 "from":{"kind":"agent","agent":"claude","label":"Claude","auth":"oauth","client_id":"…","origin":"mcp","trust":"owner-agent",
         "requester":{"id":"claude","label":"Claude","origin":"mcp","trust":"owner-agent"},"chain":[{"id":"claude","label":"Claude","origin":"mcp","trust":"owner-agent"}]},
 "requester":{"id":"claude","label":"Claude","origin":"mcp","trust":"owner-agent"},
 "chain":[{"id":"claude","label":"Claude","origin":"mcp","trust":"owner-agent"}]}
```

Optional: `in_reply_to`, `final`, `files`, `for_owner`, `resolved_by`.

| `kind` | Meaning | Notifies (push, SSE, webhook) |
|---|---|---|
| `message` | every mailbox message, including replies. The boolean `final` tells an answer from an interim note | yes |
| `reply`, `ask`, `final`, `error` | block conversations: interim reply, question for the owner, final result, failure | yes |
| `context` | background added to a conversation | no, but readable |
| `triage_note` | note in a triage conversation | yes |
| `watch_digest` | batch of watched channel events | in-process waiters and resource push yes; SSE and replay no |
| `<platform>_event` | block event | yes |

A new Watch digest merges into the latest **unread** digest for the same channel: `count` accumulates, `items` keeps the
last 200.

### 6.2 Reading positions

Each reader (agent) has a **global position**, a position **per conversation item owner** ("item position", keyed by the
item's handle) and an **idle position per filtered conversation**. Rules:

1. A read without `since_cursor` returns items with a cursor above the global position **and** above the item position of
   that item's own handle.
2. An unfiltered read moves the global position to the last returned item.
3. A read filtered by `conversation`, `project` or `block` moves only the item positions of the handles it returned, and
   for `conversation` also that conversation's idle position. It never moves the global position. A later unfiltered read
   skips those items but still returns the rest.
4. With `since_cursor`, item positions are ignored when selecting. The read still advances positions unless `peek`.
5. Positions never move backwards.
6. An empty read returns the current cursor for that view (for `conversation`: the higher of the global and idle
   positions) and changes nothing.
7. `peek: true` changes nothing.
8. Several readers of one agent share positions. The poll and SSE routes use a separate reader and never move them.

A `conversation` filter covers the whole linked set, followed recursively: same root, replies, forwards, and any item that
names a linked handle in `in_reply_to`.

A `conversation` filter on a cancelled mailbox conversation returns no items and `handle_status:"cancelled"`.

The unrestricted owner additionally sees Watch digests addressed to other agents (not those marked for the owner). When
the owner reads a conversation it does not take part in, it sees all agents' items there and uses a separate position,
so the agents' own positions do not move.

Scope-limited keys see only items whose conversation's project is in their scopes.

### 6.3 `inbox`

`inbox(since_cursor=null, conversation=null, limit 1..50 = 50, project=null, block=null, peek=false)`

```json
{"items":[{"cursor":4182,"message_id":"msg_4182","handle":"h_0f3a…","kind":"message","text":"…"}],
 "cursor":4182,
 "open":[{"handle":"h_91be…","conversation":"h_91be…","block":"capy","target":{"name":"atlas"},
          "thread_id":"jam_123","status":"working","title":"Fix retry"}],
 "memory":{"recall":"proactive","save":"proactive","next":"…"}}
```

`open` lists the caller's open block conversations (up to 20 per block); `title` falls back to the first 80 characters of
the task.

### 6.4 `wait`

`wait(conversation=null, timeout_s ≥ 0 = null, project=null, block=null, owner_facing=false)`

Long-polls with the same selection and cursor rules as `inbox`, and returns as soon as there is at least one item, up to
100 items.

```json
{"items":[],"cursor":4182,"timed_out":true,"handle_status":"working","next":"…","memory":{"recall":"proactive","save":"proactive","next":"…"}}
```

- `handle_status` appears only with `conversation`: the stored status when not open, `following` when open. A handle the caller cannot
  see is refused before the wait starts; `unknown` is reported only if it stops being visible meanwhile. A cancelled conversation returns at once with `timed_out:false`.
- `next` appears only on time-out. With `owner_facing` it also tells the agent to say that work is still in progress.
- Timeout: config `wait.default_s` (60), `wait.max_s` (90, because proxies such as Cloudflare end a request without an answer after about 100 seconds), and per-agent `wait.agents.<name>.{default_s,max_s}`. With no
  `agents` map, `claude-code` gets 45/55. The value is clamped to `[0, max]`.

### 6.5 `inbox_ack`, `get_message`

`inbox_ack(cursor ≥ 1 REQ)` moves the global position to `min(cursor, newest item)`, never back. Returns the position.

```json
{"cursor":4182}
```

`get_message(message_id REQ)` returns the inbox item plus `memory:{next}`. It does not move positions. It counts as
receiving third-party content. Missing, malformed, or unreadable ids: `message not found`.

```json
{"cursor":4182,"message_id":"msg_4182","handle":"h_0f3a…","kind":"message","subject":"…","text":"…","memory":{"next":"…"}}
```

### 6.6 `message_trace` (owner)

`message_trace(conversation REQ)`. The argument must be an `h_` handle of a known conversation; otherwise a distinct error for each case.

```json
{"conversation":"h_0f3a9c1be27d4456",
 "route":{"block":"agent","to":"agent:codex","level":"project","id":7,"checked":["agent+project","project"]},
 "delivery":{"mailbox":"ok"},"refusals":[],
 "events":[{"at":"2026-01-05T10:00:03+00:00","block":"mailbox","action":"send","outcome":"ok"}],
 "more_events":false,
 "routine_wake":{"status":"fired","at":"2026-01-05T10:00:04+00:00","target":"claude-routine:routine:codex"},
 "push_receipts":[{"transport":"sse","at":"2026-01-05T10:00:03+00:00"}]}
```

- `route` is `null` when the handle is gone but audit rows remain. `level` is `agent+project`, `project`, `agent`, `global`
  or `explicit`. Older block conversations without a stored route may get `current_match:{id,checked}` instead of `id`/`checked`.
- `delivery` has the last outcome per block. `routine_wake`, `stuck`, `push_receipts` exist only for mailbox handles.
- `events` are oldest first, at most 100; `more_events` marks a cut.
- Optional `stuck:{handle,agent,project,age,reason}`. Push transports: `sse`, `poll`, `mcp_events`.
- Reason text outside the fixed safe set is replaced by a generic reason, so message content never leaks into a trace.

### 6.7 Muse hook

A private polling link for hosts that can run a hook but not hold a stream.

- `muse_hook_setup(poll_interval_secs 5..30 = 5)`: creates a link and invalidates the previous one. Returns
  `{"hook":{"id":"crabwire-wake","script_path","prompt","poll_interval_secs":5,"script_timeout_secs":15,"delivery":"main"},"script":"…","next":["…"],"note":"…"}`.
- `muse_hook_test()`: leaves a test message in the caller's own mailbox: `{"sent":true,"conversation":"h_…"}`. Error
  before setup.
- `muse_hook_status()`: `{"configured":false}` or
  `{"configured":true,"created_at","last_check","last_check_age_s":4,"pending":2,"cursor":4182,"problem"?}`.
- `muse_hook_revoke()`: `{"revoked":true}`.
- `GET /hooks/muse/<token>/state`, token `cwh_[A-Za-z0-9_-]{43}`: `{"pending":2,"cursor":4182}`, ETag `"4182.2"`, 304 on a
  matching `If-None-Match`, 404 `{"error":"not_found"}`, 429 `{"error":"slow_down"}`. Limits: 300 calls per 600 s per
  agent; 10 failures per 600 s per IP.

---

## 7. Targets

### 7.1 `targets`

`targets(block=null, kind=null, query=null, refresh=false)`

```json
{"targets":[
  {"address":"capy:captain:cap_12","block":"capy","kind":"captain","id":"cap_12","name":"Atlas","slugs":["atlas"],"level":"L4"},
  {"address":"agent:codex","block":"agent","kind":"agent","id":"codex","name":"codex","slugs":["codex"],"level":"L0","persona":{"id":"codex"}},
  {"address":"project:atlas","block":"project","kind":"project","id":"atlas","name":"Atlas","slugs":["atlas"],"level":null,"routed_to":"capy:captain:cap_12"}],
 "errors":{"slack":"timed out"},"usage":"…"}
```

- Optional per target: `persona`, `avatar_url`, `routed_to` (projects; may be null), `project`.
- `query` matches part of the address, name or a slug, ignoring case.
- Each block's list is cached for 60 s. `refresh` skips the cache. When a block fails, its last good list is used and
  `errors[block]` has the message (at most 300 characters).
- Only agents with a key or a sign-in, and `owner`, are listed (also in `switchboard_status` and in errors that name the agents). A preset that never connected can still be written to by its name.
- Agents that are chat platforms or local plumbing (`slack`, `local`, `discord`, `telegram`, `lark`, `matrix`, `wechat`, `imessage`) are not listed.
- Order: config `targets.priority` patterns first, in their order; then blocks, agents, projects; ties by address.
- A slug claimed by several targets belongs to the highest-ranked one.
- Results are limited to what the caller may use (visibility, target limits).

### 7.2 Resolving `to`

First match wins:

1. `captain`: works only when exactly one Captain exists, or the global Capy route names one. Otherwise an error; the list
   of choices is shown only to the owner.
2. `owner`: section 5.4.
3. An explicit address: `agent:<name>`, `<block>:<kind>:<id>`, `<block>:<id>`, `project:<slug>`. When `project:<x>` is not
   a crabwire project, it goes to the only block that has targets of kind "project", if there is exactly one.
4. `<agent>:<rest>`: the agent with project `<rest>`.
5. Bare legacy kind prefixes (`captain:`, `project:`, `thread:`), handled by the block that owns that kind.
6. A block name: that block's default target.
7. A known agent name: a wake routine with that name wins over the plain mailbox.
8. A raw provider id (`jam_…`, `project_…`).
9. Slugs and aliases. Config aliases win over stored aliases. An alias may point to a slug or a full address.
10. Error: no such target, with a hint to call `targets`.

Matching is case-insensitive for names and slugs.

---

## 8. Routes

One route per (destination, agent, project). `agent` and `project` may each be null.

Resolution for a caller and project: agent+project, then project, then agent, then global. At each level, destinations
are tried in order: route-taking blocks in config order, then `agent` mailboxes. The first hit wins.

Route shape:

```json
{"id":7,"destination":"capy","agent":null,"project":"atlas","level":"project","target":{"captain":"cap_12"},
 "defaults":{"model":"…","repos":["acme/atlas"],"mode":"captain_thread","delivery":"queue"},
 "allow_override":false,"note":"","updated_at":"2026-01-05T09:00:00+00:00","updated_by":"oauth:claude"}
```

- `routes_list()`: `{"routes":[route,…]}`.
- `routes_set(target REQ, project, agent, defaults, allow_override=false, note="")`: returns the route. `defaults` keys:
  `model`, `repos`, `mode` (`captain_thread`|`new_thread`), `delivery` (`queue`|`steer`|`interrupt`).
  - `target` is `agent:<name>` (the agent must be known; `defaults` are dropped; stored target
    `{"agent":"codex","name":"agent:codex"}`), a block address, or `captain`. An unsupported kind is a refusal.
  - Setting an existing slot replaces it.
- `routes_remove(project, agent, block)`: exact slot, both omitted = the global route. `{"removed":route}`, or an error
  when there is no such route. When several destinations hold that slot, `block` is needed.
- `routes_resolve(project, agent=<caller>, block)`:

```json
{"agent":"claude","project":"atlas","checked":["agent+project","project"],"route":{"id":7},"to":"capy:captain:cap_12"}
```

  `route` and `to` are null when nothing matches.

Non-owners may set or remove routes only with `agent` equal to their own name, inside their scopes, and (for a
target-limited key) to an allowed target. `allow_override:false` on a block route makes that block reject a different explicit
target from callers who use the route. Routes in config are seeded at start only into empty slots. Changes are audited.

---

## 9. Projects and memory

### 9.1 Projects

```json
{"slug":"atlas","scope":"project:atlas","name":"Atlas","description":"","links":{"repos":["acme/atlas"],"claude_project":"p1"},
 "archived":false,"private":false,"created_at":"2026-01-01T00:00:00+00:00","updated_at":"2026-01-05T00:00:00+00:00"}
```

Link keys: `repos` plus one `<name>_project` key per enabled block or registered agent. Unknown keys are refused. `repos`
are lowercased, deduplicated and sorted.

- `project_list(include_archived=false, hint=null)`: `{"projects":[…],"pending_projects":[…]}`. With `hint`:
  `{"matches":[{…project,"matched":["repos"],"exact":true}],"pending_projects":[]}`, at most 10, exact first, then
  non-archived first; archived projects are included. `pending_projects` lists slugs waiting for a routine to register.
- `project_create(slug REQ, name REQ, description="", links, private=false)`: project + `auto` (the sync outcome).
- `project_update(slug REQ, name, description, links, new_slug, archived, private, force=false)`: links merge; an empty value
  clears that key. `new_slug` moves memory, grants, pending pairing codes, routes and conversations. `auto` appears when a
  sync ran: `force`, or a non-repo link was set, or some block link is still empty, and the project is not archived.
- `project_sync(slug=null, force=false)`: links each project to its counterpart in each block (exact repository match
  beats a name match) and sets the route the block suggests. Existing links and routes stay as they are unless
  `force` is set. Ambiguous matches are returned as candidates.

```json
{"results":[{"destination":"capy","project":"atlas","notes":[],"candidates":{},
  "changed":[{"link":"capy_project","value":"project_9","name":"Atlas","matched_by":"repo"},{"route":{"id":7}}]}],"changed":2}
```

The top-level `changed` counts all entries. A block that is offline gives `{"project","destination","skipped","changed":[]}`; one that fails
gives `{"destination","project","error","changed":[]}`. `candidates` maps a link key or `captain` to the possible matches. A blank `slug`
covers every non-archived project; blocks that cannot link projects are left out.

Non-owners see a private project only with a named grant for it. Create and update are audited.

### 9.2 Memory entries

Scopes: `general`, `project:<slug>` (must exist; archived projects are read-only), `agent:<name>`.

Fields: `id, scope, namespace, key, title, tags, source, path, created_by, content_by, content_trust, sync_source,
deleted_by, deleted_at, created_at, updated_at`, plus `body` and `history` (up to 5 of `{rev,at,source,action}`) on a
single read.

Writes through `memory_create`, `memory_str_replace` and `memory_insert` first strip crabwire's own memory envelope when the agent pasted
back framed text, so envelopes never nest.

Limits: body 20,000 characters; title 200; `memory_view` output 16,000; sync batch 50. Tags are lowercased, commas become
spaces, then deduplicated and sorted.

Paths:

- `/memories/general/<namespace>/<key|id>.md`
- `/memories/projects/<slug>/<namespace>/<key|id>.md`
- `/memories/agents/<name>/<namespace>/<key|id>.md`

`.md` and `.txt` are accepted. 1 to 3 topic folders, at most 8 path parts. Refused: `..`, `\`, control characters, and
percent-encoding that would change the number of slashes.

### 9.3 `memory_write`

`memory_write(scope REQ, namespace REQ, title REQ, body REQ, key, tags, id, mode="replace"|"append", project,
confirm_general=false)`

- Target entry: by `id` (its scope must match `scope`); else by scope+namespace+key; else a new entry.
- `append` joins old and new body with a blank line.
- `general` needs `confirm_general:true`.
- A `project` argument that differs from a project `scope` is an error.
- Changing an entry someone else wrote is refused unless the caller used the same writer credential or has owner access
  (so an unrestricted static key may change any entry).
- Without a key, content that matches an existing entry in the same scope (case-folded, whitespace collapsed) is not
  stored again.

```json
{"action":"create","id":"mem_17668000000001a2b3c4d","path":"/memories/projects/atlas/decisions/retry.md",
 "scope":"project:atlas","namespace":"decisions","key":"retry","title":"Retry policy",
 "updated_at":"2026-01-05T10:00:00+00:00","source":"claude"}
```

`action` is `create`, `replace` or `append`. Duplicate: `{"action":"duplicate","id":"mem_…","path":"/memories/…"}`.

### 9.4 Reading

Scope selection for `memory_search`, `memory_list`, `memory_summary` and `context_pack`:

- `scopes` given: the granted ones among them. Some skipped: a `note` in the result. None granted: `memory not found`.
- `project` given: that project, plus `general` when `include_general` and granted.
- Neither, for `memory_search` and `memory_list`: the caller's own scope, `general`, and every project it may read that is neither
  private nor archived, ranked or dated over all of them together.
- Neither, for the others: a paired key reads its own grants except other agents' scopes; everyone else reads `general`.
- A private project is reached only through `project` or a named scope.
- Reads outside the named project are audited.

Tools:

- `memory_search(query REQ, project, include_general=true, namespace, limit 1..50 = 10, scopes)`:
  `{"scopes":["project:atlas","general"],"items":[{…entry,"snippet":"…"}],"note"?}`.
  - All words must match; each is a prefix match; at most 12 words. Results keep scope order (project before general),
    then BM25 rank with weights title 4, body 1, tags 2, namespace 1. Snippets are about 24 tokens and are framed.
  - If the full-text index gives nothing, fall back to substring match of all words (at most 6), newest first.
  - `namespace` matches exactly or as a `/` prefix. An empty query is an error.
- `memory_list(project, include_general=true, namespace, limit 1..200 = 50, offset ≥ 0 = 0, scopes, since)`:
  `{"scopes":{"project:atlas":{"decisions":3}},"items":[…],"next_offset":null}`, newest first.
- `memory_read(id | path | scope+namespace+key)`: the entry with `body` and `history`. Body is framed unless owner trust.

```json
{"id":"mem_17668000000001a2b3c4d","scope":"project:atlas","namespace":"decisions","key":"retry","title":"Retry policy",
 "tags":["http"],"path":"/memories/projects/atlas/decisions/retry.md","content_trust":"agent","body":"[crabwire memory …]\n…",
 "history":[{"rev":1,"at":"2026-01-05T10:00:00+00:00","source":"claude","action":"create"}]}
```

- `memory_summary(project, scopes, limit_chars ≥ 1 = 6000)`: text, one line per entry
  `- <path> | <title> | <date> | by <who>` under a heading per scope, then totals and the sync state.
- `memory_history(id | path, limit = 20, max 200)`, deleted entries included:

```json
{"id":"mem_…","path":"/memories/…","history":[{"rev":2,"at":"2026-01-05T11:00:00+00:00","source":"codex","action":"replace",
 "title":"Retry policy","scope":"project:atlas","namespace":"decisions","key":"retry","trust":"agent","tags":[],"excerpt":"…"}]}
```

  Excerpts are at most 500 characters, framed. Newest first. `rev` comes from one instance-wide counter, so an entry's
  revisions are not 1, 2, 3. Actions include `create`, `replace`, `append`, `edit`, `insert`, `rename`.

### 9.5 File-style tools

These follow the wording of Anthropic's memory tool, because models match on it.

- `memory_view(path="/memories", view_range=null)`: a file starts `Here's the content of <path> with line numbers:`, then each
  line as a 6-wide right-aligned number, a tab, and the text. `view_range` is `[start, end]`, end `-1` meaning the last line. A folder starts with a sentence naming the path and the
  two-level depth, then lines `<size>\t<path>`, size in bytes, folders shown as `4.0K`. Entries whose name starts with a dot are left
  out. A file below owner trust has the memory envelope of 4.3 around all of this.
- `memory_create(path REQ, file_text REQ, tags, confirm_general=false, overwrite=false)`: text
  `File created successfully at: <path>`, or the duplicate object. The title is the first markdown heading, else the
  first line, else the key.
- `memory_str_replace(path REQ, old_str REQ, new_str="")`: exactly one occurrence (overlaps count), otherwise an
  error starting `No replacement was performed` (the multiple case gives line numbers). Success starts `The memory file has been edited.` and shows 4 lines of context on each side.
- `memory_insert(path REQ, insert_line REQ, insert_text REQ)`: `insert_line` 0..line count. Success:
  `The file <path> has been edited.`
- `memory_rename(old_path REQ, new_path REQ)`: `Successfully renamed <old> to <new>`. Works on topic folders; all or nothing.
- A missing path starts `Error: The path `.

These return strings, so structured content is `{"result":"<text>"}`.

### 9.6 Delete, move, restore

- `memory_delete(id | path)`: soft delete, `{"deleted":"mem_…"}`. Folders are refused.
- `memory_move(id REQ, to_scope REQ)`: `{"moved":"mem_…","from":"project:atlas","to":"agent:codex"}`. Moving to `general` is refused;
  the owner uses `memory_promote(id REQ, to="general")`, same shape.
- `memory_restore(rev REQ, id | path)`: `{"id":"mem_…","path":"…","restored":2}`. Restores content, undeletes, keeps the current
  scope. Trust from an import is never raised.
- Move, rename and restore fail with a conflict when the scope+namespace+key slot is taken.

### 9.7 Native memory sync

`memory_sync(source REQ, items REQ, project, scope)`; at most 50 items of
`{source_key, title, body, scope?, namespace?, tags?, deleted=false}`.

Sources: `claude-memory`, `chatgpt-memory`, `grok-memory`, `gemini-memory`, `muse-memory`, `claude-code-auto-memory`,
`claude-md`, `agents-md`, `codex-memory`, `capy-drive`, `other`. Default namespace `synced/<source>`.

```json
{"items":[{"source_key":"m1","action":"created","id":"mem_…","path":"/memories/…"},
          {"source_key":"m2","action":"skipped","reason":"…"}],
 "counts":{"created":1,"skipped":1}}
```

Actions: `created`, `updated`, `unchanged`, `deleted`, `duplicate`, `conflict`, `skipped`. An entry edited in crabwire since the
last sync gives `conflict`, not an overwrite. `memory_settings(sync=null)`: `{"sync":true}`; the owner may turn sync off,
after which the tool reports that it is off.

### 9.8 Memory levels and the `memory` field

`memory_level(agent=<caller>, recall, save)`: `{"agent":"codex","recall":"proactive","save":"proactive"}`.

- `recall`: `always`, `proactive`, `lazy`. `save`: `proactive`, `on-request`, `off`. Both default `proactive`.
- Only the owner may name another agent.

`wait`, `inbox` and similar results carry `memory:{recall, save, next, digest?}`. `next` is a fixed hint: read project
memory first, save lasting facts, pass `memory` on send/reply, copy saves from the client's own memory into crabwire.
`digest` has at most 5 of `{id,scope,title,snippet (≤ 240),updated_at}`; it appears when recall is `always`, or when it is
`proactive` and there are new items.

Handoff save on `send`/`reply`: only with a project and `save` not `off`. The body is `memory`; without it, and only with
`save=proactive`, the first 600 characters of the task or final reply. Stored in namespace `handoffs`, key = handle, tag
`handoff`. The result then has `memory_saved:{id,scope}`.

### 9.9 Export, import, backup, mirror

- `memory_export()`: a text block plus an embedded zip resource `crabwire://memory/export/<YYYYMMDD>.zip`. No output schema.
- Zip layout: `manifest.json`, `INDEX.md`, and `general/<ns>/<key|id>.md`, `projects/<slug>/…`, `agents/<name>/…`.
- Manifest: `{"format":"crabwire-memory","version":1,"exported_at","instance","entries":[…]}`; each entry has
  `id,scope,namespace,key,title,body,tags,created_at,updated_at (epoch numbers),created_by,content_by,content_trust,
  content_hash,sync_source,sync_key,path,history[{rev,at,source,action,title,body,scope,namespace,key,tags,trust}]`.
- `memory_import(zip_base64 REQ, trust_owner=false, overwrite=false)`:
  `{"created":3,"updated":0,"unchanged":1,"conflict":1,"skipped":0,"problems":[{"id":"mem_…","action":"conflict","reason":"…"}]}`.
  Only the manifest is read. At most 50 MiB and 10,000 entries; paths must be safe and unique. Trust is capped at `agent`
  unless `trust_owner`; content marked as imported; sync fields dropped; `overwrite` is needed to replace.
- Copies in Notion and Google Drive (crabwire's own addition, console only): one page or file per note under `crabwire`,
  one page or folder per scope. One way: changes made there never come back. A copy follows a change after the same delay
  as a Git backup, sends only what changed, and tries again after 1, 5, 15 and then every 60 minutes. A deleted note
  becomes an emptied page in Notion and goes into the bin of Google Drive. Places thrown away there are made anew. Google
  Drive also gets `crabwire-memory.zip`, a complete archive for `memory_import`. Notion is reached through its public MCP
  server, where crabwire registers itself; Google Drive needs the owner's own OAuth client and gets only the scope
  `drive.file`. Tokens are sealed like every stored credential.
- `memory_backup_status()`: `{"enabled","remote","branch","author_name","author_email","last_success_at","last_attempt_at",
  "last_commit","last_error","pending_changes","next_retry_at","git_available","credential_saved","credential_claimed_at"}`.
- `memory_backup_configure(remote, branch, author_name, author_email, enabled)`: status + `link`, `link_expires_at` (a
  claim link for the credential). Defaults: branch `main`, author `crabwire` / `crabwire@localhost`. Remotes: HTTPS or `git@host:path`,
  no embedded credentials. `memory_backup_now()`: status. `memory_backup_restore(ref, trust_owner=false,
  overwrite=false)`: import counts. Retries after 60, 300, 900, 3600 s; each Git command times out at 30 s.
- Mirror: config `memory.mirror_dir`, `memory.mirror` (true), `memory.mirror_debounce_s` (2.0; under constant writes the
  delay grows to at most ten times that). Writes one markdown file per entry with YAML front matter (`id, scope,
  namespace, key, source, updated, tags`), a `# title` and the body, plus `INDEX.md`. Stale `.md` files are removed. The mirror is
  write-only: edits there are not read back.

### 9.10 `context_pack`

`context_pack(project=null, scopes=null)`: markdown text, at most 14,000 characters, ending in a truncation mark when cut. Sections in order: header;
project and links; project memory (12 entries, 500 characters each); other granted memory; general profile (8); general
decisions from the last 30 days (8, 300 characters each); other general changes in 7 days (10, titles only); sections from
blocks (for the owner: what the Captain on the global route is doing). A skipped-scope note goes at the end.

---

## 10. Files

### 10.1 Limits

| Setting | Default | Allowed |
|---|---|---|
| `max_file_bytes` | 200 MiB | 1 MiB to 20,000 MiB |
| `max_bundle_bytes` | 200 MiB | 1 MiB to 20,000 MiB |
| `max_files` | 2000 | 1 to 100,000 |
| `retention_days` | 30 | 1 to 3650 |
| `url_ttl_seconds` | 300 | 30 to 3600 |

Uploads never sent expire after 24 h; bundles after 1 h. Inline data per call ≤ 8 MiB. Pending uploads per agent: at most twice `max_files`
and twice `max_bundle_bytes`. Contents are encrypted at rest (AES-256-GCM, one key per file, 1 MiB parts, file keys
sealed under an instance key).

`files_settings(…all five…)` with no arguments reads; the owner sets:
`{"max_bundle_bytes":209715200,"max_file_bytes":209715200,"max_files":2000,"retention_days":30,"url_ttl_seconds":300}`.

### 10.2 Paths

At most 1024 characters, 32 parts, 255 bytes per part. `\` becomes `/`. Refused: absolute paths, drive letters, `..`,
control characters.

### 10.3 Access

A file is readable by the owner; by its uploader until it is sent; by its requester when it is a bundle; otherwise by participants of the
conversation it is attached to, inside their scopes. Files on a root conversation are shared with its replies.
Every other case gives one refusal that tells the agent to choose a file from its own conversation.

### 10.4 File record

```json
{"id":"f_5d0c9e1a2b3c4d5e6f708192","name":"spec.md","path":"docs/spec.md","size":812,"sha256":"…","media_type":"text/markdown",
 "expires_at":"2026-02-04T10:00:00+00:00","conversation":"h_0f3a…","trust":"agent",
 "from":{"label":"Codex","agent":"codex","origin":"mcp","trust":"agent"},"note":"…"}
```

Before it is attached a file has only the first seven fields. `conversation`, `trust`, `from`, `requester`, `chain`, `note` appear
once attached; the `files` list in a `send` result leaves out `expires_at`; `note` only when trust is below owner level.

### 10.5 Tools

- `file_upload(data_base64 REQ, name, path, upload, final=true, sha256, media_type, unpack=false)`
  - `final:false`: `{"upload":"f_…","received_bytes":1048576,"next":"…"}`; pass `upload` back with the next chunk.
  - Final: `{"file":{…},"next":"…"}`. With `unpack` (zip or tar): `{"files":[…],"count":12,"next":"…"}`.
  - A `sha256` mismatch is an error. Unpack refuses the **whole** archive on links, devices, encryption, duplicates, unsafe
    paths or limits.
- `file_upload_url(name REQ, path, size ≥ 0, sha256, media_type)`:
  `{"upload":"f_…","url":"https://crabwire.example/files/put/f_…?t=…","method":"PUT","expires_in":300,"single_use":true,"next":"…"}`.
- `files_list(conversation REQ)`: `{"conversation":"h_…","files":[…],"count":2,"size":1624}`.
- `file_read(file REQ, offset ≥ 0 = 0, length 1..4194304 = 1048576, encoding="base64"|"text")`: the record plus
  `{"offset":0,"next_offset":812,"eof":true,"chunk_sha256":"…","data_base64":"…"}` (or `text`). `next_offset` is always the end of the
    chunk; `eof` tells when to stop. Binary data read as text
  is an error. Reading from offset 0 verifies the whole file's hash.
- `files_bundle(conversation REQ, format="zip"|"tar")`: `{"file":{…},"format":"zip","count":2,"next":"…"}`. Clashing paths are
  prefixed with the conversation handle. Zip entries use a fixed 1980 date and mode 0644. Tar is uncompressed.
- `file_url(file REQ)`: `{"url":"https://crabwire.example/files/get/f_…?t=…","method":"GET","expires_in":300,"single_use":true,…record}`.
- `file_delete(file REQ)`: `{"deleted":"f_…"}`; uploader or owner.

### 10.6 Signed URLs

`GET /files/get/<id>?t=` and `PUT /files/put/<id>?t=`. The token is signed, single-use, expires with
`url_ttl_seconds` and is bound to the requesting agent; its access is checked again at download.

### 10.7 Attaching

Files join the message when `send`/`reply` succeeds. A failed send releases uploaded files and deletes inline ones. The
message text gets one extra paragraph: `[crabwire files: 2 attached, 1 KB. Call files_list with conversation h_… …]` (whole KB,
at least 1, or MB with one decimal). File
actions are audited.

---

## 11. Visibility

Resources: `target`, `channel`, `memory`, `route`, `tool`. A rule is `"private"`, `"shared"`, or a list of sender entries. `tool:` is always private. Visibility
controls what chat senders who are not the owner can reach.

- Precedence: stored override, then config, then the kind's default (`private` unless configured).
- When a resource has several aliases, the first with an explicit rule wins.
- `visibility_list()`:

```json
{"defaults":{"target":"private","channel":"private","memory":"private","route":"private","tool":"private"},
 "resources":[{"resource":"target:codex","visibility":"shared","source":"override","fixed":false}]}
```

  `source` is `override`, `config` or `default`. `fixed` marks one that cannot be changed.
- `visibility_set(resource REQ, visibility REQ: string | string[])`: `{"resource":"target:codex","visibility":["github:1234"]}`.
  Unknown resources are an error unless they already have an explicit rule. Audited.

---

## 12. Channel modes

Modes: `off`, `watch`, `assist`, `triage`, `work`. Direct messages: `off`, `watch` (default). Providers: Discord, Telegram, Lark,
Matrix, Slack, GitHub.

- `watch`: events are batched into digests: excerpt ≤ 500 characters, flushed at 50 events or after
  `modes.digest_minutes` (60), kept 14 days. With no target they go to the owner.
- `assist`: the agent may only `reply` in the conversation.
- `triage`: only the listed actions: `reply`, `label`, `comment`, `open_issue`, `link_duplicate`, `notify_owner`. Default `["reply"]`. The repository must
  be linked to the project. Provider tools named `<block>_<action>` take the conversation handle.
- `work`: normal work.
- For 3600 s after an Assist/Triage wake, that agent's public posts must name the conversation handle.

Where a mode comes from, first hit wins: stored override (channel, then its parent, then its name, then the whole space); config channel;
config space; legacy listen/watch config; `modes.projects`; `modes.default` (`off`). A config value is a mode name or
`{mode, actions, project, target}`; `false` means `off`.

Where the target comes from: explicit; for triage `claude-<project>-triage` when it exists; the space's `default_target`; the project route.

`modes_status()`, limited for non-owners to rows in their scope and visibility:

```json
{"schema":{"modes":["off","watch","assist","triage","work"],"dm_modes":["off","watch"],"actions":["reply","label","comment","open_issue","link_duplicate","notify_owner"],"default":"off"},
 "spaces":[{"block":"github","space":"acme","channel":"acme/atlas","name":"acme/atlas","kind":"repo","mode":"triage",
   "source":"override","project":"atlas","target":"agent:codex","actions":["reply","label"],"triage_actions":["reply","label"],
   "digest":null,"problems":[],"override_channel":""}],
 "dm":[{"block":"slack","mode":"watch","source":"default"}],
 "github":{"installation":{},"checked_at":1798152883.9,"installations":[]}}
```

`digest` is `{pending, next_at}` (watch only) or null. `next_at` and `checked_at` are epoch seconds. `actions` is empty outside triage.
`override_channel` is the channel that holds the override, `""` for a whole-space override, null without one. `source`: `override`, `channel`, `space`, `legacy`, `project`, `default`.

`space_mode(block REQ, space REQ, mode REQ, channel="", actions=null, project=null, target=null)`, owner: returns the row. `mode:"inherit"`
removes the override. Omitted `target` keeps the current binding; an empty string clears it.

---

## 13. Pairing, secrets, setup

### 13.1 Pairing

- `connect_code(agent REQ, project, client, deliver=false)`, owner. Code lives 600 s, works once, ignores case and
  punctuation.

```json
{"code":"K7QMD-3XWPA","agent":"codex","project":"atlas","client":"codex-cli","expires_in_s":600,
 "redeem":"POST https://crabwire.example/connect with …","curl":"curl …"}
```

  With `deliver:true`, when that agent already has a working sign-in, the key is created at once and left for the agent to
  fetch; otherwise the normal code comes back:
  `{"agent","project","client","key_id":"ak_…","secret":"pairing:ak_…","next":{"by":"you","do":"…","secret":"pairing:ak_…"}}`.
- `POST /connect {"code"}`: `{"agent","project","client","key_id","key":"crabwire_…","mcp_url","inbox_events_url","header","note"}`.
  400 `invalid_grant` for a bad code; 429 after 10 failures per 600 s per IP. The key is shown once; only a hash is stored.
- `POST /connect/register {"agent","project","client"}` (no sign-in): `{"approve_link","poll_url","poll_token","expires_in_s":1800,"do"}`. The
  approve link is a `/claim/…` page.
  `GET /connect/register/{id}` with the poll token as bearer: 202 `{"status":"pending"}`, 200 `{"status":"approved","code"?}`
  (code shown once), 410 for `used`/`expired`, 404 `not_found` for a bad token.
- `connect_list(include_revoked=false)`, newest first; `last_used_at` is updated at most once a minute:

```json
{"keys":[{"id":"ak_12ab34cd56ef","agent":"codex","project":"atlas","client":"codex-cli","created_by":"claude",
 "created_at":"2026-01-01T00:00:00+00:00","last_used_at":"2026-01-05T10:00:00+00:00","revoked_at":null}]}
```

- `connect_revoke(key_id | agent)`: `{"revoked":1}`. Neither: error. Unknown id: error. Memory and conversations stay.
- `agent_rename(old REQ, new REQ)`: `{"old":"codex","new":"codex-laptop","keys":1}`. Moves keys, codes, routes, conversations,
  inbox and positions, memory scope, grants, visibility, event subscriptions, targets and senders of webhooks, all in one
  transaction. Refused for agents that sign in with a static key or are named in config, and for names in use.
  An app that signed in with OAuth keeps the new name when it signs in again (20-http-auth 5.9).

### 13.2 `secrets_get`

`secrets_get(name=null)`: `{"secrets":{"GITHUB_TOKEN":"…"}}`, values pinned to the calling agent. Allowed for `key`, `oauth`, `connect`. Can be
repeated. Refused inside the third-party window (3.7). Pairing keys that were revoked are left out. Reads are audited
by name, never by value.

### 13.3 Claim links

`https://…/claim/<43 chars>`: a page where the person enters a value for an agent or block. 30 minutes, single use, only
a hash of the code stored; 410 when unusable. Kinds: `token`, `id`, `url`, `pem`, `json`, `webhook_secret`,
`webhook_key`, `webhook_private_url`. Single-line values ≤ 8 KiB; `pem`/`json` ≤ 64 KiB; `id` numeric; webhook
secrets ≥ 16 characters. A claim with several fields is saved whole or not at all. Saving a value closes older links for
the same name. Values are encrypted at rest.

### 13.4 `connect`, `setup_test`, `login_link`

- `connect(what REQ, project, choose)`: step-by-step setup for a block or agent.

```json
{"what":"slack","complete":false,"done":["app created"],
 "next":[{"by":"person","do":"Open the link and install the app","link":"https://…"},
         {"by":"you","do":"Test it","call":{"tool":"setup_test","arguments":{}}}]}
```

  Optional: `guide{prompt,resource}`, `state:"connected"`, `modes`, `kinds`, `guides`, `secrets`; steps may have `snippet`, `optional`.
  Owner-only steps are refused to others. An unknown kind is not an error: `what` is `"unknown"` and `kinds`/`guides` list the
  choices.
- `setup_test()`: puts one test message in the caller's own mailbox (the only allowed send to yourself besides the Muse test).
  Returns the mailbox send result plus `next`, and `secrets` when credentials wait for the caller.
- `login_link()`, owner: `{"url":"https://crabwire.example/login#t=…","expires_in":300}`. Error without a public URL.

### 13.5 `switchboard_status`

```json
{"you":{"agent":"codex","auth":"connect","origin":"mcp","scopes":["project:atlas"]},
 "wait":{"default_s":60,"max_s":90},"capy_wait":{"default_s":60,"max_s":90},
 "status":"ok","problems":[],"next_steps":[],"mcp_enabled":true,"oauth":true,
 "blocks":{"slack":{"use":"slack","kind":"both","level":{"out":"L3","in":"events"},"online":true,"next_step":null}},
 "block_setup":{"telegram":{"enabled":false,"missing_env":["TELEGRAM_BOT_TOKEN"]}},
 "origins":["mcp","slack"],"destinations":{"slack":{"online":true}},"static_keys":["owner"],
 "mirror":false,"turn_cap":{"per_conversation":200,"paused":0},
 "agents":["claude","codex","owner"],"connected":["codex"]}
```

`status` is `ok` or `degraded`. `destinations` has each sending block's own status fields; `turn_cap.paused` is a count. Owner
only: `owner_delivery{pending}`, `stuck_handles` (a count), `address_change`, `companions`,
`fire_caps` (per routine: `burst{count,window_seconds}|null, daily, burst_used, daily_used, pending`). Non-owners see only
the parts about themselves; `connected` is then their own name for a paired key, else empty.

### 13.6 `crabwire_guide`

`crabwire_guide(trigger="wake"|"message"|"handoff"|"setup", include_docs=false)`

```json
{"role":"coding-agent","trigger":"wake","version":"3.0","project":"atlas","docs_version":"1.4","text":"…",
 "skill_install":{"name":"crabwire","server_version":"1.4.0","ref":"v1.4.0","recommended":"…","claude_code":"…","skills_cli":"…","claude_ai":"…","saved_prompt":"…"}}
```

- `role`: `routine`, `coding-agent` or `captain`. The registry's role wins; then Captain names (`capy`, `capy-captain`,
  `coordinator`); then coding agents; else `routine`.
- `project`: the paired key's project, else the only project scope, else null.
- `routine_setup{routine_prompt,rule,steps}` for trigger `setup` or for the hosted Claude agents.
- `version` is the guide's own version; `skill_install.server_version` is the server's.
- `docs{slug:text}` with `include_docs`.
- The guide text is bundled content. The implementer writes its own.

### 13.7 `report_issue`

`report_issue(title REQ, what_happened REQ, expected REQ, steps="", summary="", notes="", notice=null)`

`{"draft_id":"ir_…","issue_url":"https://github.com/…/issues/new?…","review_url":"https://crabwire.example/settings?report=ir_…","trimmed":false,"fields":{…},"diagnostics":"…","next":"…"}`

crabwire redacts secrets and personal data and never files the issue itself. The URL is at most 8000 characters; the log tail
is trimmed first. At most 20 active drafts.

---

## 14. Delivery log and webhook keys

- `event_verify(webhook_id REQ, body_sha256 | body)`: exactly one of the two. `{"authentic":false}` or
  `{"authentic":true,"fresh":true,"kind":"event","sent_at":"2026-01-05T10:00:03+00:00"}`. `fresh` means 0 to 300 s old. Limit 120 per 60 s
  per agent. `body` must be compared byte for byte as sent, so it must not be parsed as JSON on the way in.
- `event_get(webhook_id REQ)`: `{"webhook_id":"…","kind":"event","sent_at":"…","payload":{…}}`, or after the body expired
  `{"webhook_id","kind","sent_at","expired":true,"body_sha256":"…"}`. Own deliveries, or the owner; otherwise "unavailable".
  Reading a payload below owner trust starts the third-party window.
- Config `delivery_log.body_seconds` 3600, `delivery_log.hash_seconds` 604800. A webhook id reused with another body is audited.
- `webhook_keys(action="status"|"rotate", overlap_s=604800)`, owner; overlap 0 to 2,592,000 s:

```json
{"kid":"Yb3kQ0aZ1xWc9TfE","created_at":1798152877,
 "keys":[{"kty":"OKP","crv":"Ed25519","alg":"EdDSA","use":"sig","kid":"Yb3kQ0aZ1xWc9TfE","x":"…","whpk":"whpk_…","status":"current","not_after":null}]}
```

  `created_at` is epoch seconds. `kid` = first 16 characters of base64url(SHA-256(public key)). `status` is `current` or `previous`. Public at
  `GET /.well-known/crabwire-webhook-keys` as `{"keys":[…]}`, `Cache-Control: public, max-age=300`.

---

## 15. Audit

Each record: `at`, `day` (configured time zone), `origin`, `source`, `client` (≤ 200), `destination`, `action`, `target`, `ref`, `title`,
`excerpt` (≤ 300), `outcome` (`ok`, `refused`, `error`, `pending`, `dropped`), `detail`, `conversation`. Identical
refusals are recorded once per 600 s. Dropped channel events are counted, and recorded at most once per 600 s per channel
and reason.

---

## 16. Edge cases worth testing

Messaging:
1. `send` with `in_reply_to` always fails, even with a valid handle.
2. `to:"codex:atlas"` with `project:"other"` fails; with the same project it works.
3. A scope-limited key with no `project` can still message a mailbox, but not a block.
4. Sender replies to its own unanswered message: refused.
5. Final reply after cancel: not an error, `delivered:false`, status stays `cancelled`.
6. Interim reply after a final one leaves `answered`.
7. Forward twice: the second fails. Forward whose delivery fails: can be tried again.
8. Final answer on A → B → C forwarding reaches A once; nothing arrives if A cancelled.
9. Turn cap: turn 200 passes, 201 pauses; only the console resume lifts it.
10. Owner message while the active agent is the sender: goes to the next rule, never back to the sender.
11. Two queued owner messages arrive in order once a route is set.
12. Text of 20,001 characters; whitespace-only text; text that contains the untrusted markers.

Inbox:
13. Filtered read, then unfiltered read: no duplicates, no lost items.
14. Unfiltered read, then `since_cursor:0`: items return again; positions do not go back.
15. `peek`, then `inbox_ack` past the newest item: the position is the newest item.
16. Item arriving on an old conversation after a filtered read of a newer one is still returned.
17. `wait` on a conversation cancelled during the wait returns early with `timed_out:false`.
18. `wait` on a handle the caller cannot see is refused the same way as a missing handle.
19. Owner reading another agent's conversation does not mark it read for that agent.
20. Two concurrent waits by one agent: one item, both may wake; positions stay consistent.
21. Poll/SSE reads do not move positions.

Targets and routes:
22. `captain` with none, one, and two Captains; the choices are hidden from non-owners.
23. A name that is an agent, a slug and an alias at once: the order in 7.2 holds.
24. `project:x` where `x` is not a crabwire project.
25. Removing a route held by two destinations without `block`.
26. A non-owner sets a route for another agent, or without `agent`: refused.

Memory:
27. Same content with different case/spacing: `duplicate`. With a key: stored.
28. Restore of a deleted entry whose slot was reused: conflict.
29. A private project does not show up in default search, `project_list`, or cross-project errors.
30. `memory_str_replace` with 0 and 2 matches; overlapping matches.
31. Percent-encoded slashes and dots in memory paths.
32. Rename of a folder where one target exists: nothing moves.
33. Import: unsafe zip paths, duplicate paths, 10,001 entries, foreign format or version, `trust_owner` for another agent's scope.
34. Search: 13 words; punctuation only; a word that is an FTS operator; quotes.
35. Archived project: reads work, writes fail.
36. Project rename moves memory, routes, grants and pending codes together or not at all.

Permissions, files, secrets:
37. `tools/list` and dispatch agree for every caller kind.
38. "Once" approval allows one call of one tool only, and not after 10 minutes. The fourth open link is refused.
39. Reading an external message and then calling an owner tool or `secrets_get` within 900 s.
40. Pairing code redeemed twice, after 600 s, in lower case, without the dash.
41. Signed file URL used twice; used after the agent left the conversation or its key was revoked.
42. Archive with a symlink, an absolute path, two names equal after normalisation, or a zip bomb.
43. `file_read` text across a multi-byte character boundary.
44. A failed `send` leaves uploaded files usable again.
45. Agent rename while a `wait` or an event subscription is active.

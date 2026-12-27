# 21 Owner console JSON API

All paths here are under `/api`. Authentication, CSRF and origin rules are in doc 20, section 9.

## 1. Conventions

- **Owner only.** Every endpoint, reads included. No owner → 401 `{"error":"signed_out"}`. A write without valid CSRF → 403 `{"error":"csrf"}`. The check runs before routing, so an anonymous caller cannot learn which paths exist.
- Bearer keys do not work here, not even the owner key.
- Every response carries `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`, errors included.
- Every response carries `x-crabwire-pages`: a digest of the pages this program serves. An open page from another digest loads itself again
  at its next change of page, or at once when nothing was typed or pressed on it.
- Error body: `{"error":"<code>"}`, sometimes with `"detail":"<sentence>"`.
- Generic errors: 404 `not_found`, 405 `method_not_allowed`, 413 `request_too_large`, any other HTTP error `request_failed`.
- **Writes** need `Content-Type: application/json` (parameters allowed). The body is validated strictly: no type coercion, unknown fields refused. Failure → 400 `invalid_request`, unless stated otherwise.
- **Read parameters** that are invalid give 400 with a short text code such as `invalid limit`.
- Integers in query strings are 1 to 19 decimal digits inside the stated range. No sign, no spaces.
- Times are ISO 8601 UTC strings or null.
- A trailing slash is not normalised.
- **Translatable text.** Any display field `x` can come with `x_key` (message id) and `x_args` (object). `x` always holds the English text. A new implementation can leave the extra fields out.
- **Provider errors** are never shown raw. They can contain URLs or tokens. Show which block needs attention.

### 1.1 Shared shapes

**Registrant** (who created something), or null:

| Field | Meaning |
| --- | --- |
| `kind` | `owner`, `delegate`, `agent`, `person` or `service` |
| `name`, `name_key` | display name, when known |
| `mark` | icon id, when known |

**Address**: `<block>:<kind>:<id>`, `agent:<name>` or `project:<slug>`.

**Slugs**: project `^[a-z0-9][a-z0-9-]{0,47}$`; agent and alias `^[a-z0-9][a-z0-9-]{0,39}$`.

**Memory scope**: `general`, `project:<slug>` or `agent:<name>`.

**Conversation handle**: `h_` + 16 hex.

## 2. Status and instance

### `GET /health`

`{status, mirror, static_keys, turn_cap, mcp_enabled, owner_delivery, fire_caps, commit?, blocks, problems}`

- `blocks`: name → `{use, kind, level, online}`.
- `commit`: only when `CRABWIRE_REVISION` is a 40-digit hex value, in lowercase.
- `problems`: config problems, the owner-delivery problem, and `<name>: check block status` for each block with a problem.

### `GET /settings`

| Field | Value |
| --- | --- |
| `version` | release label or package version |
| `mcp_url` | full MCP URL; `/mcp` with no valid public URL; null with no MCP block |
| `deploy_platform` | `fly`, `render`, `railway`, `compose`, `local` or null |
| `public_url` | origin of the public URL or null |
| `data_dir` | absolute path |
| `owner_key_masked` | the literal `••••••••` when an unrestricted `owner` key exists, else null |
| `host`, `uptime_seconds` | host name, whole seconds |

`POST /settings/locale` `{"locale":"…"}` → 204. Unknown locale → `invalid_request`.

### `GET /about`

`{version, commit, build_date, blocks:[{name, id, version}]}`. `commit` is hex or `unknown`. `build_date` is an ISO date or date-time from `BUILD_DATE`, or `unknown`.

### `GET /update`, `POST /update`

`{current, available, action, action_key, action_args, reason, can_apply, started, help_url}`

- `POST` checks for a release now, and starts the installation when `can_apply` is true. Same response shape.
- `reason`: null, or `apply_failed`, `apply_stalled`, `rolled_back`, `disabled`, `major`, `manual`, `channel`, `python`, `verification_failed`, `check_failed`, `idle`.

### `GET /platforms`

`{platforms:[{name, use, title, kind, config_keys, status, online}]}`, sorted by name. Holds configured blocks and every available type that is not configured. `status`: `unconfigured`, `offline`, `degraded`, `online`.

### `GET /prompts`, `GET /prompts/{name}`

`{"prompts":["coordinator","setup-…"]}`, sorted, and the prompt as `text/markdown`. `coordinator` is a prompt to paste into the agent that hands out work; it names this server's `/mcp` address. Unknown name → 404 `prompt not found`. Unreadable files → 503 `prompts unavailable` or `prompt unavailable`.

## 3. Board (project overview)

### `GET /board`

```json
{"runtime":{"mcp_url":"https://hub.example.com/mcp","online":true,"host":"box","version":"1.2.0","uptime_seconds":60},
 "projects":[{"slug":"web","name":"Web","scope":"project:web","archived":false,"created_at":"…","turn_cap":200,
              "memory_count":3,"open_count":1,"sources":[],"agents":[]}],
 "unassigned":[]}
```

- Active projects only. `open_count` counts open conversations of the project. `memory_count` counts live entries in its scope.
- `sources`: items that bring messages in (Slack channels, GitHub repositories). `agents`: items that receive work.
- `unassigned`: sources and agents that belong to no project.

**Item:**

| Field | Meaning |
| --- | --- |
| `id` | stable id, see below |
| `label` | display name |
| `kind` | agent or platform id; clients choose an icon from it |
| `short_label`, `detail` | text or null |
| `avatar_url` | optional: a picture the owner put there. The drawings that come with crabwire are left out here and in every other answer; the console shows logos instead |
| `role` | agents only: `captain`, `dot`, `project`, `thread`, `session`, `agent`, `channel`, `out`, `destination`, `MCP client`, `active` |
| `state` | agents only: `on`, `off`, `fault` or null |
| `by` | who placed it: an item plus `identity` (registrant), or null |
| `at` | when it was placed, or null |
| `session` | session items only: `{harness, detail}` |

Ids:

- `agent:<name>`; a target address such as `capy:captain:jam_1`
- `<block>:<workspace>:<channel>` and `<block>:<workspace>:dm` for Slack
- `<block>` for a project's GitHub repositories (label "N repos", detail lists them); `<block>:<owner/repo>` for unassigned ones
- `config`, `owner`, `any-agent`

State rules:

| Item | State |
| --- | --- |
| agent that is only woken by a webhook | `on` after a successful test, `fault` after a failed one, else `off` |
| target of a project route | `off` when the block is missing or offline; `on` when the target is known; null when it is not known |
| route to an agent mailbox | `on` when the agent is known, else `off` |
| paired key | null, role `MCP client` |

An item appears once per project. Routines win over routes, routes over paired keys, those over role `active`: known agents (never the owner) that wrote a live memory entry of the project, or sent or got a mailbox message in it. Captains, dots and sessions with no route appear in `unassigned`.

### `GET /projects/{slug}` and `GET /board/projects/{slug}`

Same response. Unknown or malformed slug → 404 `project not found`. Archived projects are readable.

| Field | Shape |
| --- | --- |
| `project` | the project fields of `/board` without `sources` and `agents` |
| `agents` | the project's `agents` as in `/board` |
| `claude_project` | name of the linked Claude project or null (null when over 120 characters or with control characters) |
| `routes` | `[{id, from, to, direction, by, at, state, delivery}]`; `direction` is `route` or `reply`; `from` and `to` are items; no agent → `any-agent` |
| `conversations` | up to 5 open ones, latest first: `{handle, endpoint, title, at}` |
| `history` | up to 5 audit entries: `{id, at, action, by, destination, outcome}`: route changes, events in the project's conversations, and key redemptions for the project |
| `memory` | up to 4 entries: `{id, key, title, updated_at, by}` |

Derived Slack routes have ids `listen:<source>:<target>` and `reply:<target>:<source>`.

### `GET /projects`

`{projects:[…], systems:[{slug, systems:{…}}]}`, archived ones included.

- Project: `slug, scope, name, description, archived, private, created_at, updated_at, links`.
- `links` holds only safe reference values (no `://`, no line breaks) and `repos` as `owner/name` strings.
- `systems` maps a system name to its reference for that project; `repos` and `slack channels` are comma-separated.

### `DELETE /projects/{slug}`

`{deleted: slug}`; unknown → 404 `project not found`. Its notes are deleted (the history keeps them), as are its routes, aliases,
rules and open codes. Messages, keys, webhooks and routines stay without a project. No tool does this.

### `POST /projects`

`{name}` → `{slug}`. The slug comes from the ASCII letters and digits of the name (`Trip to Porto!` → `trip-to-porto`, at most 48 characters); a name that gives no valid slug gets `project-<n>`. A name that is empty or whose slug is taken → 400 `project_not_created` + `detail`.

## 4. Messages

### `GET /inbox`

Lists conversations (thread roots only), latest activity first.

| Param | Rule |
| --- | --- |
| `project` | slug, else `invalid project` |
| `limit` | 1–100, default 20 |
| `cursor` | `<timestamp>:<handle>` from `next_cursor`, else `invalid cursor` |
| `sender`, `recipient`, `channel`, `block`, `kind`, `status` | up to 200 characters |
| `q` | text search, up to 500 characters |
| `unread` | `0` or `1` |
| `sort` | `newest` (default) or `oldest` |

- `sender`, `recipient`, `channel` and `q` match a case-insensitive substring; the wildcard characters of the database have no special meaning.
- Too long, or with a NUL character → `invalid <name>`.

Response:

| Field | Meaning |
| --- | --- |
| `conversations` | array, below |
| `next_cursor` | string or null |
| `turn_cap` | number or null |
| `pauses` | first page only: `{root, turns, paused_at, conversation}`, latest first |
| `pending_writes` | first page only: Slack writes that wait for the owner |

On later pages `pauses` and `pending_writes` are empty arrays.
The owner's own mailbox and conversations the owner archived are left out.

**Conversation:**

| Field | Meaning |
| --- | --- |
| `handle`, `owner`, `destination`, `ref`, `target` | identity; `owner` is the sending agent |
| `open`, `status` | boolean and status text |
| `project`, `kind` | project slug or null; kind of the first item or null |
| `title` | never empty: subject, else a preview of the text, else a generic title |
| `created_at`, `updated_at` | |
| `first_sender` | sender object, below |
| `first_target`, `target_kind`, `target_avatar_url?` | display name and kind of the recipient |
| `destination_kind` | block type |
| `source_block?`, `source_kind?`, `space?`, `channel?`, `channel_label?` | where a chat or GitHub message came from |
| `for_owner?`, `resolved_by?` | set when a message was for the owner; `active`, `project` or `global` says how the receiving agent was chosen |
| `unread` | boolean: some message of the thread was read neither by its agent nor by the owner; the owner's own messages do not count |

**Sender:** `kind`, `name` and, when known, `label, agent, auth, origin, trust, workspace, channel, channel_name, user, user_name, thread_id, thread_ts, ts, message_id, author, title, dot, block, space, repo, topic, topic_name, root, message, avatar_url`. Copy scalars only.

**Pending write:** `platform` (`slack`), `id, workspace, identity, action, key_id`, `channel?, thread_ts?, ts?, timestamp?, text?, name?`, `persona`, `sender`, `created_at`, `expires_at`.

### `GET /inbox/count`

`{"unread":2,"waiting":1}`: conversations that are unread, and pauses plus Slack writes that wait for the owner.

### `GET /conversations/{handle}`

Params `cursor` (≥ 0, default 0: items after this one) and `limit` (1–200, default 100). A handle inside a thread resolves to its root. Unknown or hidden → 404 `conversation not found`. Reading does not change the read state.

`{conversation, items:[…], cursor, partners:[{agent, name}]}`. `partners` are the agents of the thread that can read what the owner writes, the one that spoke last first; empty for work of a block. Item: `cursor, handle, kind, at, text, status, final, in_reply_to, trust, project, target, target_kind, event_id, slack_kind, count, from`; absent fields are left out.

### `POST /conversations/{handle}/messages`

`{"text":"…","to":"claude"}` → the fields of `POST /send`. The owner writes to an agent of the thread (`to`, else the first partner). The message joins the thread, wakes the agent, and its answer comes back to the owner. It is a reply (`in_reply_to`) to what the agent last told the owner; otherwise the item has `follows` with a handle of the thread that the agent knows, so that no other agent takes it for an answer. It does not count towards the turn cap.

Errors: 400 `invalid_request` for a blank text; 400 `send_refused` when the agent is not part of the thread; 404 `conversation not found`.

### `POST /send`

`{"task":"…","to":null,"project":null,"title":null,"dry_run":false}`. Only `task` is required and it must not be blank.

- `to`: an address, slug or alias. Without it the route table decides.
- `dry_run: true` resolves the target and sends nothing.
- Success returns the fields that apply: `dry_run, to, block, project, route, mode, status, handle, conversation, thread_id, delivered, mailbox, fired, routine, note, wake_target, outcome, reason, already_fired, woken_without_text`.
- Errors: 400 `invalid_request`; 400 `send_refused` (no route, unknown target, provider refused); 400 `captain_target` with `detail` when a named captain is ambiguous or missing.

### `POST /inbox/actions`

`{"action":"read","handles":["h_…"],"cursor":null,"count":null}` → `{"updated":["h_…"]}`

- `action` is only `read`. 1–50 handles, each 1–256 characters. Duplicates are merged.
- With `cursor` (≥ 1): exactly one handle; marks read up to that item. `count` (≥ 0) needs `cursor` and applies to digest items.
- Without `cursor`: marks up to the latest item of each handle.
- The answers of a conversation are marked with it.
- `updated` lists only the handles that changed. Unknown handles are skipped.
- This marks items as read in the console only. The position of the agent that owns the mailbox does not move, so it still gets them. Only the owner's own mailbox moves for real.

### `POST /inbox/pauses/{root}/resume`

→ `{"root":"h_…","resumed":true}`; 404 `pause_not_found`. Audit `conversation_resume`.

### `POST /slack/requests/{rid}/{approve|reject}`

→ `{id, status}`. 409 `decision_refused` when it was decided or expired. 404 `not_found` for another verb or with no Slack block.

## 5. Tokens and pairing

### `GET /tokens`

Metadata only. This endpoint never decrypts a value and never returns one.

`{"waiting":[…],"stored":[…]}`

| Waiting field | Meaning |
| --- | --- |
| `id`, `name`, `label`, `kind` | id, human name, short label, platform for the icon (`generic` when none) |
| `used_by` | names of blocks, workspaces or projects |
| `asked_by`, `registrant` | who asked |
| `requested_at`, `expires_at` | newest request first; expired requests are left out |

| Stored field | Meaning |
| --- | --- |
| `id` | `credential:<ENV_NAME>`, `routine:<name>`, `ak_…` or `hook:<agent>`; two blocks can have a routine of the same name, so tell those rows apart with `routine_block` |
| `name`, `label`, `kind`, `used_by` | as above |
| `added_by`, `registrant`, `added_at` | null for values that come from the environment |
| `revoke_id` | id for the revoke call, or null when it cannot be revoked here |
| `memory_scopes` | paired keys only |
| `routine_block` | routine tokens only |

- `asked_by` and `added_by` are the literal `you` for the owner, an agent name, or null.
- A paired key has name `Agent access key`, its agent as `label` and its project in `used_by`.
- Names that are not simple labels (`[A-Za-z0-9][A-Za-z0-9._-]{0,63}`) are shown as null.

### Pairing

| Request | Success | Errors |
| --- | --- | --- |
| `POST /pairing/codes` `{agent, project?, client?, deliver?}` | `{code, agent, project, client, expires_in_s}`, or, when the key was delivered directly, `{agent, project, client, key_id, secret}` where `secret` is a **name** | 400 `invalid_body`; 400 `code_not_created` + `detail` |
| `POST /pairing/keys/{kid}/revoke` | `{id, revoked:true}` | 404 `key_not_found` |
| `POST /pairing/keys/{kid}/memory/remove` `{scope}` | `{id, scopes, removed}`; `removed` is false when the key did not have the scope | 400 `invalid_request`; 404 `key_not_found` |

- `kid` can be `hook:<agent>` for a hook key.
- `deliver` defaults to false.
- Memory grants can only be removed here, never added.

## 6. Agents and targets

### `GET /agents`

| Field | Row |
| --- | --- |
| `routines` | `block, name, kind, agent, project, routine_id, claude_project, slugs, source, status, primary, visibility, visibility_resource, address, aliases, created_by, created_at, last_seen_at, registrant` |
| `keys` | `id, agent, project, client, created_by, created_at, last_used_at, registrant, aliases, access:{scopes,tools,targets}` (each null or a list) |
| `clients` | `agent, client, created_at, last_used_at`: apps that signed in through the browser and still hold a live grant |
| `pending_claims` | `name, routine_id, project, claude_project, primary, created_by, claim_url, created_at, expires_at, new_project, registrant` |
| `captains`, `dots` | `id, name, kind, block, address, slugs, level, project, created_at, created_by, registrant, avatar_url?, projects, source, last_seen_at, online, visibility, visibility_resource?, aliases` |
| `static_keys` | names |

`claim_url` is `/routines/claim/owner/<32 hex>` and needs an owner session.

### `GET /agents/detail`, `GET /agents/{agent}`

- `detail` needs `id` and `kind` = `routine`, `captain`, `dot`, `key` or `mailbox`. `block` narrows the search.
- The path form also matches a name, a routine id or a slug, with `kind` optional.
- Response: `{kind, agent, routines, keys, memory:{recall,save}, routes, audit, fire_caps?}`, `audit` with the newest 200 rows. `agent` is the matching row; the lists hold only related rows. `mailbox` stands for an agent that has only keys or a browser sign-in; with a sign-in its row also has `client`, `created_at` and `last_used_at`.
- Errors: 400 `invalid_agent` (bad kind, no id, id over 200 characters), 404 `agent_not_found`, 409 `ambiguous_agent`.

### `GET /agents/setup`

`{public_origin, docs_version, prompts:{name:text}, local_drivers:[…], chatgpt:{connector_url, plugins_url, instruction}, any:{prompt}, coding_agents:[{id, where, snippet, instruction, auth}]}`

With no public URL, snippets use the local URL or the placeholder `<public_url>/mcp`. `connector_url` is null.

### Agent settings

| Request | Success | Errors |
| --- | --- | --- |
| `POST /agents/{agent}/rename` `{name}` (≤ 100) | rename result | 400 `agent_not_renamed` + `detail` |
| `POST /agents/{agent}/remove` | `{agent, removed:true}`: ends its keys, browser sign-ins and codes, and drops its routes and aliases; messages, notes and limits stay | 404 `agent_not_found`; 409 `agent_from_config` for a static key |
| `PATCH /agents/memory` `{agent, recall?, save?}` | `{agent, recall, save}` | 400 `invalid_request` |
| `PUT /agents/{agent}/fire-caps?block=` `{burst_count, daily}` | `{burst:{count,window_seconds}\|null, daily, burst_used, daily_used, pending}` | 404 `agent_not_found`; 409 `ambiguous_agent` |
| `POST /routines/{name}/remove?block=` | `{name, removed:true}` | 400 `routine_not_removed`; 404 `routine_not_found` |
| `POST /routines/{name}/primary?block=` | `{name, primary:true}` | 400 `routine_not_saved`; 404 `routine_not_found` |
| `POST /grok-routines/{name}/remove?block=` | `{name, removed:true}` | the same codes |
| `POST /grok-routines/{name}/webhook?block=` | `{link}`, a path: the private page for the address and secret that the webhook lacks | 404 `routine_not_found`; 409 `webhook_complete` |

- `recall`: `always`, `proactive`, `lazy`. `save`: `proactive`, `on-request`, `off`. Both default to `proactive`. An omitted field keeps its value.
- `burst_count` and `daily` are both required; each is null (no limit) or 1 to 2,147,483,647.

### `GET /agents/{agent}/access`, `PUT /agents/{agent}/access`

Response:

| Field | Meaning |
| --- | --- |
| `agent`, `scopes`, `tools`, `targets` | limits; null means no limit |
| `source` | per limit: `config`, `stored` or null |
| `tool_choices` | sorted names of all tools |
| `owner_access`, `owner_access_source`, `owner_access_applies` | see doc 20, section 6.3 |

`PUT` takes any of `scopes` (1–64 items), `tools` (1–256), `targets` (1–64), `owner_access` (boolean). At least one is required. Null removes a stored limit; an omitted field is not changed; duplicates are removed.

- Scope: `*`, `general`, `agent:<valid name>` or `project:<existing slug>`. Tool: `^[a-z0-9_]+$`. Target: `^[A-Za-z0-9][A-Za-z0-9:_./@#+-]{0,199}$`.
- Errors: `invalid_agent` (bad name, `owner`, reserved names), `invalid_request`, `invalid_access` with `detail` = the field, `access_from_config` with `detail` = the field that the config file fixes.
- An owner-access conflict is refused before anything is written, so a mixed request changes nothing.
- Takes effect on the next request. Audit `agent_access_set`.

### Aliases

| Request | Success | Errors |
| --- | --- | --- |
| `GET /aliases` | `{aliases:[{alias, target, set_by, set_at}]}` | |
| `POST /aliases` `{alias, target}` | the row | 400 `invalid_alias`; 400 `target_not_found`; 409 `alias_taken` |
| `DELETE /aliases/{alias}` | `{alias, removed:true}` | 404 `alias_not_found` |

The alias is trimmed and lowercased. `target` must be a full address that exists now. An alias is taken when it equals an existing slug, a config alias, a stored alias (even for the same target) or the reserved word `captain`. Delete first to change one.

### `GET /targets`

`{targets:[…]}`. Row: `address, block, kind, id, name, slugs, level, persona?, avatar_url?, routed_to?` and `console_avatar_url` (null or a local URL). Targets of blocks that are not set up are left out.
Slug collisions: first by `targets.priority` in the config, then blocks before agents before projects. The loser stays reachable by address.

## 7. Routing, visibility and modes

### Routes

`GET /routes` → `{routes:[{id, destination, agent, project, level, allow_override, note, updated_by, updated_at, target:{destination,kind,id,name}, defaults}]}`. `defaults` holds `model`, `mode`, `delivery`, `repos` when set.

`POST /routes`:

```json
{"destination":"capy","target":{"captain":"jam_1"},"agent":null,"project":"web",
 "defaults":{"model":"…"},"allow_override":false,"note":""}
```

- `destination` and `target` are required; `target` maps a kind to an id (string values).
- One route exists per destination, agent and project; a second write replaces it.
- → `{"id":…}`. Errors: `invalid_request`, `captain_target` + `detail`, `route_not_saved`.

`DELETE /routes/{id}` → `{id, removed:true}`; 404 `route_not_found`.

### Visibility

`GET /visibility` → `{resources:[{resource, visibility, source, fixed}], defaults:{target, channel, memory, route, tool}}`. `source`: `override`, `config`, `default`.

`POST /visibility` `{resource, visibility}` → the same two fields. Error `visibility_not_saved`.

- `resource`: `<target|channel|memory|route|tool>:<name>`, no whitespace.
- `visibility`: `private`, `shared`, or a list of people: a Slack id (`[UWB][A-Z0-9]{2,}`), `workspace:<label>` or `<platform>:<number>`.
- Default is `private`. Tools are always private (`fixed`).

### Channel modes

`GET /modes` → `{schema:{modes, dm_modes, actions, default}, spaces:[row], dm:[{block, mode, source}], github:{installation, checked_at, installations}}`

Row: `block, space, channel, name, kind, mode, source, project, target, actions, triage_actions, digest:{pending,next_at}|null, problems, override_channel`.

`POST /modes` `{block, space, channel:"", mode, actions?, project?, target?}` → `{space: row}`

- Modes: `off`, `watch`, `assist`, `triage`, `work`; `inherit` deletes the stored override. Direct messages: `off` or `watch`.
- Actions: `reply`, `label`, `comment`, `open_issue`, `link_duplicate`, `notify_owner`.
- An omitted `actions` or `project` keeps the stored value; an explicit null clears it.
- `source`: `override`, `channel`, `space`, `legacy`, `project`, `default`, in that order of precedence.
- Errors: `invalid_request`, `mode_not_saved`, `captain_target` + `detail`.

### Chat main agents

`GET /chat-routing` → `{blocks:[{block, title, caps, spaces:[{space, main, chats:[{chat, name, dm, use, main}]}]}], targets}`. `main` is `{target, name, level}` or null.

`PUT /chat-routing` `{block, space, chat, target}` → the changed entry. All four are required strings; an empty `chat` means the space, an empty `target` clears the setting. Error `chat_main_not_saved`. Audit `chat_main_set`.

## 8. Memory

### `GET /memory`

**List:** params `scope`, `namespace`, `limit` (1–200, default 50), `offset` (default 0), `q` (≤ 500 characters).

`{scopes:{scope:{namespace:count}}, items:[…], next_offset, mirror}`

- Every known scope is listed, empty ones with `{}`.
- Item: `id, scope, namespace, key, title, tags, source, created_at, updated_at, path, created_by, content_by, content_trust, sync_source, summary, writer, snippet?` (`snippet` with `q`). No body.
- With `q` there is no paging: `next_offset` is null.

**One entry:** `id`, or `scope` + `namespace` + `key` → `{"entry":{…, body, summary, writer, history}}`.

Errors: `invalid namespace`, 404 `scope not found`, 404 `memory not found` (also when `id` is in another scope than `scope`), `provide id or scope, namespace and key`, `invalid search query`, `query has no searchable words`.

### Memory writes

| Request | Body | Result |
| --- | --- | --- |
| `POST /memory/{id}/edit` | `{title, body, tags?}` | entry fields |
| `POST /memory/{id}/move` | `{to_scope}` | entry fields |
| `POST /memory/{id}/promote` | none | moved to `general` |
| `POST /memory/{id}/rename` | `{path}` | `{renamed, message}` |
| `POST /memory/{id}/restore` | `{rev}` | `{id, path, restored}` |
| `DELETE /memory/{id}` | none | deletion result; a deleted entry can be restored |

Errors: `invalid_request`; 404 `memory_not_found`; 400 `memory_not_changed`; 404 `not_found` for another verb.

`GET /memory/settings`, `POST /memory/settings` `{sync: bool}` → `{sync}`.

### Archive and Git backup

| Request | Result |
| --- | --- |
| `GET /memory/export` | ZIP attachment `crabwire-memory-<date>.zip` |
| `POST /memory/import?trust_owner=&overwrite=` | multipart field `file`, or a raw ZIP body; flags are exactly `true` or `false`; → import counts; 413 `request_too_large` |
| `GET /memory/backup` | `{enabled, remote, branch, author_name, author_email, last_success_at, last_attempt_at, last_commit, last_error, pending_changes, next_retry_at, git_available, credential_saved, credential_claimed_at}` |
| `POST /memory/backup` | any of `remote, branch, author_name, author_email, enabled, credential, claim` → status; with `claim: true` also `link` and `link_expires_at` for entering the credential |
| `POST /memory/backup/now` | status |
| `POST /memory/backup/restore` | optional body `{ref?, trust_owner?, overwrite?}` → import counts |
| `GET /memory/cloud` | `{services:[{service, connected, ready, busy, url, notes, last_success_at, last_error}], redirect_uri}`; `service` is `notion` or `drive`; `ready` is false while Google Drive has no client yet |
| `POST /memory/cloud/{service}/connect` | `{client_id?, client_secret?}` (for Google Drive, kept after the first time) → `{url}` where the owner signs in |
| `GET /memory/cloud/callback` | the service sends the browser here; goes on to `/memory?view=backup&cloud=<service>` or `&cloud=refused` |
| `POST /memory/cloud/{service}/copy` | `{started:true}`; the copy goes on after the answer |
| `POST /memory/cloud/{service}/disconnect` | `{connected:false}`; forgets the sign-in, the copies stay |

`remote` is returned without credentials. Failures of these endpoints put a readable sentence in `error`. Without `trust_owner`, no imported entry gets owner trust.

## 9. Audit

### `GET /audit`

| Param | Rule |
| --- | --- |
| `limit` | 1–200, default 50 |
| `cursor` | ≥ 1; rows older than this id |
| `action`, `actions` | comma-separated, merged; ≤ 50 names of ≤ 100 characters, else `invalid actions`; `send` also matches `agent_send` |
| `origin`, `outcome` | exact match |
| `conversation` | a handle; otherwise 400 with a sentence |
| `q` | ≤ 200 characters, ≤ 10 words; every word is in the shown texts of a row, case ignored, `_` as a space |
| `named` | per word of `q`, parted by `;`: actions, parted by `,`, that also match it, for how the console words them |

`{items:[…], next_cursor}`, newest first. Item: `id, at, origin, source, client, destination, action, outcome, target, ref, project, metadata, detail, excerpt`.

- `excerpt` is `""` when the row has none and null when it has one that is not shown.
- `detail` is null unless the stored text is a known safe value.
- For `auth_failure`, `auth_missing`, `oauth_refused` and `rate_limited`: `target` is null unless it is a known sign-in path, `ref` is null, and `client` is null unless it is a valid IP address.
- `metadata` holds display extras such as `target_label`, `agent`, `target_name`, `repo_count`, `from_scope`, `to_scope`, `turn_cap`. It can be empty.

## 10. Files

| Request | Result |
| --- | --- |
| `GET /files?conversation=` | `{files:[…]}`, newest first, at most 500, only ready or attached files |
| `GET /files/{id}/content` | bytes with the headers of doc 20, section 13; 404 `not_found`; 409 `integrity_failed` |
| `DELETE /files/{id}` | 204; 404 `not_found` |
| `GET /settings/files` | `{max_bundle_bytes, max_file_bytes, max_files, retention_days, url_ttl_seconds}` |
| `POST /settings/files` | any subset of those → all five; out of range → `invalid_request` |

| Setting | Default | Range |
| --- | --- | --- |
| `max_bundle_bytes`, `max_file_bytes` | 200 MiB | 1 MiB – 20,000 MiB |
| `max_files` | 2000 | 1 – 100,000 |
| `retention_days` | 30 | 1 – 3650 |
| `url_ttl_seconds` | 300 | 30 – 3600 |

File row: `id, name, path, size, sha256, media_type, expires_at, conversation, trust, uploader, status, created_at, from, note`.

## 11. Connections, devices and identity (summary)

| Request | Result |
| --- | --- |
| `GET /connections/{platform}` | `{platform, block, state, details}`; `state`: `not_configured`, `connected`, `disconnected` or a platform value |
| `GET /connections/{platform}/avatar` | image or 404 |
| `POST /connections/lark/credentials` | saves the app id and secret, starts the block |
| `GET /connections/wechat/qr`, `POST /connections/wechat/login`, `POST /connections/wechat/login/pin` | QR sign-in steps |
| `PATCH /connections/imessage/handles` | allowed contacts |
| `GET /companions` | `{companions:[{id, name, platform, online, last_seen, capabilities, problems?, pending_capabilities?}]}` |
| `POST /companions/{id}/revoke` | `{ok:true}` |
| `GET`, `POST /bot-identities/{block}` | bot name and icon; 404 `identity_unavailable`, 400 `invalid_identity` or `invalid_icon`, 403 `missing_permission`, 502 `identity_not_saved` |

## 12. Issue report (summary)

- `GET /issue-report?notice=` → `{repo_url, diagnostics:{text, fields}, drafts}`.
- `POST /issue-report/url` with `title`, `summary`, `what_happened`, `expected`, `steps`, `notes`, `notice`, `draft_id` (all optional; an unknown draft is 404) → `{url, trimmed, diagnostics, fields}`. The URL opens a prefilled GitHub issue form. crabwire never files an issue itself.
- `POST /issue-report/drafts/{id}/close` → 204; 404 when unknown.
- URL ≤ 8000 characters: shorten the log first, then the longest text. A field ≤ 4000 characters, 40 log lines, 20 open drafts. Redact secrets, emails, phone numbers and home directories.

## Edge cases worth testing

Conventions
- Anonymous request to an unknown `/api` path is 401, not 404; owner request is 404 JSON.
- Owner bearer key on `/api/settings` is 401.
- `Content-Type: text/plain` with valid JSON; an extra field; `"dry_run":"true"` (string): all `invalid_request`.
- `limit=0`, `limit=201`, `limit=+5`, `limit=` with 20 digits.
- Error responses carry no-store.

Messages
- `cursor=nan:h_x`, `cursor=inf:h_x`, `cursor=1.5:` are `invalid cursor`.
- `q=%` and `q=_` match literally.
- Two conversations with the same timestamp across a page break: none lost, none repeated, in both sort orders.
- A child handle opens the root thread. The owner's own mailbox is not reachable by handle.
- `inbox/actions`: `cursor` with two handles; `count` without `cursor`; 51 handles; an unknown handle is absent from `updated`.
- Mark read with an old cursor while a newer item arrives: the conversation stays unread.
- `send` with a blank task; dry run writes nothing.

Tokens and pairing
- No value, hash or ciphertext in `/tokens`, also when the key file is missing.
- A credential in both the environment and storage appears once, with `added_by` and `added_at` null.
- Revoke twice: the first call is 200, the second 404 `key_not_found`.
- `deliver:true` returns a secret name and no key or code.

Access
- `scopes: []` is refused; `scopes: null` removes the limit; a missing key changes nothing.
- `{scopes:["general"], owner_access:true}` for an agent whose owner access is fixed in config changes nothing.
- Unknown project scope; target with a space; agent `owner`.

Board and agents
- An agent that is a route target and a paired key in one project appears once. What wakes an agent (a Claude or Grok routine) is
  part of the agent: the board, `GET /targets` and the pages list the agent only.
- Archived project: absent from `/board`, readable by slug.
- Offline block gives state `off`; a removed target gives null, not `on`.
- Two routines with one name in two blocks: `ambiguous_agent` until `block` is given.

Modes, memory, audit
- YAML-style `mode:false` is refused by the API; only strings are valid.
- `inherit` on a channel with no override.
- `memory?id=` with an empty value and no key returns the "provide id…" error.
- Memory search of punctuation only.
- Audit row for a wrong token shows no part of the token and no unknown path.

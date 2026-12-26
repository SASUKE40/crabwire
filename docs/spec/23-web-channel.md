# 23 - Owner web console, Claude Code channel shim, OpenClaw integration

Behavioural specification. It describes what an observer outside the program sees. Three independent parts:

- Part A: the owner web console (served pages, API use, actions, refresh, localisation).
- Part B: the Claude Code channel shim, a stdio MCP server that turns the crabwire inbox stream into channel notifications.
- Part C: the OpenClaw integration (native channel plugin, MCP registration, MCP Events alternative).

Server API semantics (validation, storage) belong to other spec files. The API facts here are the contract the clients rely on.
"Handle" means `h_` + 16 lowercase hex. "Cursor" means a non-negative 63-bit integer id of an inbox item.

---

# Part A. Owner web console

## A1. Page routes and gating

The console is a single-page application: one HTML shell, client-side routing, all data from JSON endpoints on the same origin.

| Path | Section | Notes |
| - | - | - |
| `/` | Overview | `#projects` scrolls to the project list |
| `/projects/<slug>` | Project | `?tab=modes` selects the channel-mode tab |
| `/agents`, `/agents/<id>` | Agents | see A8 for id formats |
| `/tokens` | Tokens | |
| `/inbox`, `/inbox/<handle>` | Inbox | filters live in the query string |
| `/memory` | Memory | `scope`, `view=backup`, `id` |
| `/audit` | Audit | tab filters are local state, not in the URL |
| `/settings` | Settings | `report=<draft id>` opens an issue draft |
| `/connections/<platform>` | Connection detail | platforms in A14 |
| `/about` | About | |
| `/login` | Sign-in | public; `next`, `error`, fragment `#t=` |

Gating:

- `/`, `/agents`, `/tokens`, `/inbox`, `/memory`, `/audit`, `/settings`, `/about`, `/connections`, each with any subpath, plus `/projects/<anything>`, serve the shell only to a signed-in owner. Unknown subpaths still return the shell; the client shows an empty "not found" state.
- Signed out: `303` to `/login?next=<url-encoded path and query>`, `Cache-Control: no-store`, `Referrer-Policy: no-referrer`.
- An agent bearer key never opens a console page.
- `next` sanitising (server): must start with `/`, must not start with `//`, no backslash, no character code <= 32 or 127. Anything else becomes `/`. The client additionally requires same origin after URL resolution and refuses `/login` itself as a target.
- `/login` when the request is already authenticated by Cloudflare Access: `303` to the sanitised `next`. Otherwise the shell is served.
- Owner session: cookie `__Host-crabwire_session`, lifetime 30 days, idle limit 7 days. One-time sign-in links live 300 s; WebAuthn challenges 120 s (cookie `__Host-crabwire_wa`).

## A2. Response headers for the shell

- `Cache-Control: no-store`
- `Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self' 'unsafe-inline'; font-src 'self' data:; img-src 'self' data:; manifest-src 'self'; connect-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'`
- `Referrer-Policy: same-origin`
- `X-Content-Type-Options: nosniff`
- `X-Frame-Options: DENY`
- `X-Robots-Tag: noindex, nofollow`
- `Vary: Cookie, Accept-Language`
- The document's `lang` attribute is set to the negotiated locale (A5).

If the console bundle is not present, shell routes return `503` HTML telling the operator to build the console (the page names the build command). Everything else keeps working: `/login` falls back to a minimal server-rendered sign-in page, `/healthz` is `200`, `/mcp` still answers `401` unauthenticated, inbox feeds work.

The fallback sign-in page offers the same methods (setup code form, passkey button, OIDC link, `#t=` exchange) and passkey requests time out after 15 s with a retry possible.

## A3. Static assets and redirects

| Path | Behaviour |
| - | - |
| `/app-assets/assets/*` | hashed bundle files, `Cache-Control: public, max-age=31536000, immutable`, `nosniff`, ETag; a `304` repeats the cache header |
| `/app-assets/assets/theme.js` | same directory but `Cache-Control: no-cache` |
| `/app-assets/index.html` | `404` (the shell is reachable only through gated routes) |
| `/app-assets/` path traversal | `404` |
| `/assets/<name>` | fixed allowlist (server-page CSS, theme script, icons, fonts, favicon set: `favicon.ico`, `apple-touch-icon.png`, `site.webmanifest`, `crabwire.svg`, `crabwire-512.png`), `Cache-Control: public, max-age=3600`; other names `404` |

Favicon links carry a version query of 16 hex characters derived from a SHA-256 over the icon files, so an icon change busts caches.

Legacy paths, `308`, no authentication, GET and HEAD, empty body:

| From | To |
| - | - |
| `/classic` | `/` |
| `/classic/{tokens,pairing,keys}...` | `/tokens` |
| `/classic/{inbox,requests,approvals}...` | `/inbox` |
| `/classic/{agents,avatars,personas}...` | `/agents` |
| `/classic/<other>` | `/` |
| `/canvas...`, `/projects`, `/projects/` | `/` |

On `/classic` only, `?notice=` with `approved`, `rejected`, `send-failed` or `decide-refused` goes to `/inbox?notice=<value>`; `avatar-saved` or `avatar-refused` goes to `/agents?notice=<value>`. All other query parameters are dropped. `/provision*` and unknown top-level paths are `404`.

## A4. Client request conventions

- Same origin only, cookies included, HTTP redirects treated as errors, no HTTP caching. `Accept: application/json`, except `text/markdown` for prompts and `application/zip` for the memory archive.
- Write = any method other than GET/HEAD. Writes send `X-CSRF-Token: <csrf>` where `csrf` comes from `GET /auth/session` (64 hex characters, bound to the session). Writes before sign-in (`/auth/link`, `/auth/setup`, `/auth/passkey/login/options`, `/auth/passkey/login/verify`) have no token and rely on the Origin check.
- The server checks, before routing: every `Origin` header present must equal the configured public origin (missing is accepted; `null`, a mismatch, or duplicates containing a mismatch are refused), then the CSRF token. HTML form posts may carry the token in a `csrf` field instead of the header. The header is exactly `X-CSRF-Token`; `X-crabwire-CSRF` is not accepted.
- `/api/*` error envelope: `{"error":"<code>"}`. Transport-level codes: `401 signed_out`, `403 csrf`, `404 not_found`, `405 method_not_allowed`, `413 request_too_large`, otherwise `request_failed`. Every `/api/*` response, success or failure, has `Cache-Control: no-store` and `X-Content-Type-Options: nosniff`.
- `204` is an empty success.
- The client validates the shape of each response. A field of the wrong type gives the page's error state with a Retry action; it never renders partial data silently.
- `401` with `signed_out` from any call marks the local session signed out and navigates to `/login?next=<current path and query>`. Link-specific errors on `/auth/link` do not trigger that.
- Failed reads are retried once automatically. No retry for signed-out errors, the session, a project board, a conversation, or bot identities.

`GET /auth/session` (public) returns:

```
{ signed_in: bool,
  via: "passkey"|"link"|"oidc"|"access"|"setup"|null,
  csrf: string|null,
  methods: { passkeys: int >= 0, oidc: {name}|null, access: bool, setup?: true } }
```

The client caches it for 60 s. There is no `/api/session`.

### Live update

The console uses polling only; no SSE or WebSocket. Intervals run while the relevant view is mounted; other data loads on mount and again on window focus when stale.

| Data | Interval |
| - | - |
| Inbox list | 30 s (stopped while a conversation is open) |
| Tokens | 30 s |
| Companions | 15 s |
| iMessage connection | 15 s |
| Lark connection | 3 s |
| WeChat login | 1.5 s, also in a background tab |
| Memory backup status | 3 s once a remote is configured |
| Update status | 5 s only while an update is `started` |

Staleness for focus refetch: 15 s for boards, modes, chat routing; 60 s for targets; About data is not refetched. After a successful write the affected lists are invalidated and reloaded.

### Common shell

- Primary navigation: Overview, Agents, Tokens, Inbox, Memory, Audit. Secondary: Settings, About. On narrow screens Overview, Agents, Tokens, Inbox stay visible and the rest move to a "More" sheet, which also links to `/#projects` when at least one project exists. The sheet closes on selection, outside tap, Escape, or a downward swipe.
- Command menu on Cmd+K / Ctrl+K: lists all sections and the projects from `GET /api/projects` (`{projects:[{slug,name,...}]}`, loaded when opened); selection navigates to `/projects/<slug>`.
- Document title is "<section heading> | crabwire". A skip-to-content link exists.
- Theme: `light`, `dark` or `system` in localStorage key `crabwire-theme`. Older preferences are read once from cookies `crabwireAppearance` / `siteAppearance` or localStorage `theme` and left unchanged. Invalid values mean `system`. The choice applies before first paint, follows OS changes in `system`, syncs between tabs, and also applies to the server-rendered claim and sign-in pages. Works when storage is unavailable.
- Every destructive action asks for confirmation. Every copy button reports success or failure.

### Issue report dialog

Opened from Settings, About, error states, system-notice conversations, and `/settings?report=<draft id>`.

1. `GET /api/issue-report[?notice=<text>]` returns `{repo_url, diagnostics:{text,fields}, drafts:[{id,agent,created_at,notice,title,summary,what_happened,expected,steps,notes}]}`; `created_at` is epoch seconds. `notice` is redacted and cut to 200 characters by the server.
2. The dialog preselects the requested draft, else the draft whose `notice` matches, else the first; the owner can start blank or dismiss a draft.
3. `POST /api/issue-report/url` with the strings `title, summary, what_happened, expected, steps, notes`, plus optional `notice`, `draft_id`. Response `{url, trimmed, diagnostics, fields}`. Unknown draft: `404 not_found`. Bad body: `invalid_request`. The client requires the URL to start with `https://github.com/` and a title of 1-200 characters.
4. The URL opens in a new tab. The tab must be opened synchronously by the click and closed if the request fails (popup blockers).
5. A used or dismissed draft is closed with `POST /api/issue-report/drafts/{id}/close` (`204`, `404` if unknown). When `trimmed` is true the dialog stays open and offers the full diagnostics to copy.

## A5. Localisation

- Locales: `en` (default), `zh-Hans`, `zh-Hant`, `ja`, `ko`, `es`, `pt`, `fr`, `de`, `it`, `nl`, `pl`, `ru`, `uk`, `tr`, `ar` (right to left), `hi`, `id`, `vi`, `th`. Cookie `crabwire-locale`; `Path=/; Max-Age=31536000; SameSite=Lax`, `Secure` on HTTPS.
- Tag matching: lowercase; must match `[a-z]{2,8}(?:-[a-z0-9]{1,8})*`. For `zh`, second subtag `hant`, `tw`, `hk` or `mo` gives `zh-Hant`, any other `zh` gives `zh-Hans`. Other tags match by primary subtag.
- Server priority: valid `?lang=` > cookie > `Accept-Language` > `en`. `Accept-Language` picks the highest q with 0 < q <= 1 among supported tags, first wins on ties. A valid `?lang=` sets the cookie on whatever response is returned.
- Client priority: `?lang=` (then removed from the address bar, cookie written) > cookie > browser language list > `en`. The chosen catalog loads before first render; a load failure falls back to English. A missing message falls back to English.
- Language picker: writes the cookie, updates the document language without a reload and, when signed in, sends `POST /api/settings/locale {"locale":"<tag>"}` (`204`; `400 invalid_request` for an unknown tag). The server stores this as the owner's locale for notices sent to chat; a `locale` in server configuration overrides it.
- Plurals have the forms CLDR gives the language (`one` and `other` in English; only `other` in zh, ja, ko, id, vi, th).
- Server-side number grouping: `.` for de and es, U+202F for fr, `,` otherwise; es leaves numbers below 10,000 ungrouped.
- Structured server messages: where the server sends an English string field `X`, it may add `X_key` and `X_args`. The client translates only if the key is known and every `{placeholder}` of the message is supplied as string or number; otherwise it shows `X` verbatim. Text authored by users or agents is never translated, even when it equals a catalog string.
- Relative times: under 1 minute "now", under 1 hour minutes, under 24 hours hours, otherwise (and for future times) month and day; the full date is available on hover.

## A6. Sign-in page

Shows the host and the methods from `/auth/session`:

| Method | Calls |
| - | - |
| One-time link | URL fragment `#t=<token>`, token `[A-Za-z0-9_-]{43}`. The fragment is removed from history before any request, then `POST /auth/link {"token"}` once, `204`. Errors `link_invalid`, `link_used`, `link_expired`; used/expired ask for a new link. |
| Setup code | shown when `methods.setup`. `POST /auth/setup {"code"}`; input 44-64 characters, trimmed; the server accepts only 44 (standard Base64) or 64 (hex) character forms of 32 bytes. `429`: try later. `404`/`409`: refresh the session because the method is gone. |
| Passkey | `POST /auth/passkey/login/options` -> `{publicKey}`, browser ceremony, `POST /auth/passkey/login/verify {"credential"}` -> `204` |
| OIDC | navigation to `/auth/oidc/start?next=<path>`; failure returns to `/login?error=oidc_failed` |

With no method available the page tells the owner to create a sign-in link. After sign-in with zero registered passkeys, and not through Access, the page offers to add one: `POST /auth/passkey/register/options`, then `/auth/passkey/register/verify {"credential","name"}` -> `{id}`. That step can be skipped. Then the browser goes to `next`.

Server-rendered owner pages (claim, authorise, pairing code, grant) are outside the single-page app and are specified elsewhere. The authorise page has two keyboard decisions; Enter without modifiers while focus is on the document body approves.

## A7. Overview and Project

**Overview**: `GET /api/board` ->

```
{ runtime: {mcp_url, online, host, version, uptime_seconds},
  projects: [{slug, scope, name, archived, created_at, turn_cap|null, memory_count, open_count,
              sources:[endpoint], agents:[endpoint + {role, state:"on"|"off"|"fault"|null, by, at}]}],
  unassigned: [endpoint] }
endpoint = {id, label, kind, short_label, detail, avatar_url?, identity?, session?:{harness, detail}}
```

Shows: runtime online flag, uptime, MCP URL with copy; one card per project with turn cap (or "off"), note count, open conversations, inbound sources, connected agents with a status lamp; endpoints without a route in a separate list. Cards link to the project. Labels and details use structured messages (A5).

**Project**: `GET /api/board/projects/{slug}` ->

```
{ project,                      // as in the board, single object
  claude_project,
  routes: [{id, from, to, direction:"route"|"reply", by, at, state, delivery}],
  conversations: [{handle, endpoint, title, at}],
  history: [{id, at, action, by, destination, outcome}],
  memory: [{id, key, title, updated_at, by}] }
```

- Shows facts (turn cap, note count, created date, archived flag), the route map from sources to agents, recent conversations (link `/inbox/{handle}`), recent history (link `/audit?project=<slug>`), and notes (link `/memory?scope=project:<slug>&id=<id>`).
- Copy action for the coordinator prompt: `GET /api/prompts/coordinator` (`text/markdown`), already pinned to this server's address.
- Modes tab: the mode table of A15 filtered to rows whose `project` equals the slug.
- An unknown slug shows a not-found state.

## A8. Agents

**List**: `GET /api/agents` -> `{keys, routines, captains, dots, pending_claims}`

- key: `{id, agent, client, project, created_by, created_at, last_used_at, aliases?, registrant?}`
- routine: `{name, agent, block, project, claude_project, routine_id, slugs, visibility, visibility_resource, address, aliases, primary, status, source, created_at, last_seen_at}`
- captain / dot: `{id, name, block, online, project(s), address, slugs, visibility, visibility_resource, avatar_url}`
- pending claim: `{name, project, created_by, created_at, claim_url}`

Columns: name, kind, projects, registrant, last seen. The registrant column appears only when some row was registered by someone other than the owner or the owner's delegate. Keys of the same agent merge into one row: union of projects, most recent use. State: a routine is on when `status` starts with `tested`, off when `untested`, otherwise fault; a client is on once a key has been used; captains and dots follow `online`. A pending row offers a claim link only if `claim_url` matches `^/routines/claim/owner/[a-f0-9]{32}$`.

**Detail ids** in the page URL: `routine:<block>:<name>`, `captain:<block>:<id>`, `dot:<block>:<id>`, `key:<id or agent>`, `pending:<name>`, or a bare agent name.

- An id with a colon loads `GET /api/agents/detail?kind=<routine|captain|dot|key|mailbox>&id=&block=`; a bare name loads `GET /api/agents/{agent}`. `404` shows "unknown agent". A bare name works even for a mailbox missing from the list.
- Response: `{kind, agent, keys, routines, audit, routes, memory:{recall, save}, fire_caps:{burst:{count, window_seconds}|null, daily|null}}`. The last 20 audit entries are shown.

**Actions**

| Action | Request |
| - | - |
| Change visibility | `POST /api/visibility {"resource","visibility":"private"\|"shared"}`; a custom project list is shown read-only |
| Make routine primary | `POST /api/routines/{name}/primary?block=`; only stored routines that are not Grok; one way |
| Fire caps | `PUT /api/agents/{name}/fire-caps?block= {"burst_count","daily"}`; each 1-2147483647 or `null` for unlimited |
| Memory levels | `PATCH /api/agents/memory {"agent","recall"?:"always"\|"proactive"\|"lazy","save"?:"proactive"\|"on-request"\|"off"}` |
| Rename | `POST /api/agents/{agent}/rename {"name"}` |
| Add / remove alias | `POST /api/aliases {"alias","target"}` (alias lowercased) / `DELETE /api/aliases/{alias}` |
| Access policy | `GET` / `PUT /api/agents/{agent}/access` |
| Add / remove route | `POST /api/routes {"destination","agent","project":<slug>\|null,"target":{"<kind>":"<id>"}}` / `DELETE /api/routes/{id}`; choices from `GET /api/targets` and `GET /api/projects` |
| Change a key's access | `POST /api/pairing/codes {"agent","project":<slug>\|null,"client":null}` -> `{code}` or `{secret}` shown once, then an offer to revoke the old key |
| Revoke key | `POST /api/pairing/keys/{id}/revoke` |
| Remove routine | `POST /api/routines/{name}/remove?block=`, or `/api/grok-routines/{name}/remove?block=` |
| Unroute a captain | deletes all of its routes, one request each |

Access policy body: `{scopes, tools, targets, source, owner_access, owner_access_source, owner_access_applies}`; the lists are string arrays or `null` (no restriction). `source` marks each field's origin; a field from server configuration is read-only. Lists are edited as comma or whitespace separated text. The owner-access switch is saved on its own with `PUT {"owner_access":bool}` and is hidden when `owner_access_applies` is false.

**Setup section**: `GET /api/agents/setup` -> `{public_origin|null, docs_version:"N.N", prompts:{<name>:<text>}, local_drivers:[...], chatgpt:{connector_url, plugins_url, instruction}, any:{prompt}, coding_agents:[...]}`; `503` when the prompt files are missing. Apps are shown in three groups: first-party agent apps, third-party agents, chat platforms and event sources. Selecting an app copies its setup prompt with the example address replaced by this instance's origin. Apps already registered are ticked. Each has a guide link `https://github.com/SASUKE40/crabwire[/<locale>]/docs/v<docs_version>/setup/<name>#crabwire=<origin>`.

## A9. Tokens

`GET /api/tokens` ->

```
{ waiting: [{id, name, label, kind, used_by[], asked_by, requested_at, expires_at, registrant}],
  stored:  [{id, name, label, kind, used_by[], added_by, added_at, revoke_id|null,
             routine_block?, memory_scopes?[]}] }
```

Secret values are never present in the response or shown. A waiting row says to open the private claim link; the console does not display the link itself.

| Action | Request | Result |
| - | - | - |
| Revoke key | `POST /api/pairing/keys/{revoke_id}/revoke` | `{revoked:true}` |
| Remove one memory scope | `POST /api/pairing/keys/{revoke_id}/memory/remove {"scope"}` | `{removed:bool}` |
| Remove routine token | `POST /api/routines/{label}/remove?block=` | `{removed:true}` |
| New pairing code | HTML form `POST /pairing/code`, fields `csrf`, `agent`, `project` | server-rendered page with the code |

The agent field matches `[a-z0-9][a-z0-9-]{0,39}`. Rows with `revoke_id: null` have no revoke action.

## A10. Inbox

**List**: `GET /api/inbox`. Parameters, mirrored in the page URL:

| Param | Values |
| - | - |
| `q` | text, up to 500 characters |
| `sort` | `oldest`; default newest first |
| `sender`, `recipient`, `block`, `channel` | up to 200 characters each |
| `project` | slug, up to 48 characters |
| `kind` | `message, reply, final, watch_digest, triage_note, slack_event, telegram_event, discord_event, wechat_event, context, conversation` |
| `status` | `sent, delivered, answered, completed, cancelled` |
| `unread` | `1` or `0` |
| `limit` | 1-100, default 20 |
| `cursor` | `next_cursor` of the previous page, format `<updated timestamp>:<handle>`; malformed gives "invalid cursor" |

Response: `{pending_writes[], turn_cap|null, pauses[], conversations[], next_cursor|null}`. `pending_writes` and `pauses` are filled only on the first page.

- pending write: `{id, workspace, identity, action, key_id, sender, created_at, expires_at, channel, channel_name, persona, text, name, thread_ts}`
- pause: `{root, turns, paused_at, conversation}`
- conversation: `{handle, owner, destination, destination_kind, source_kind, ref, project, title, target, status, open, created_at, updated_at, first_sender, first_target, target_kind, target_avatar_url, unread, for_owner, notice}`

**Actions**

- Approve or reject a queued Slack write: `POST /api/slack/requests/{id}/approve` or `/reject` -> `{id, status}`. `status:"failed"` after approve means approved but not delivered, and is reported as such.
- Resume a conversation paused by the turn cap: `POST /api/inbox/pauses/{root}/resume` -> `{root, resumed:true}`.
- Mark read: `POST /api/inbox/actions {"action":"read","handles":[1..50],"cursor"?,"count"?}` -> `{updated:[handles]}`. It never takes an item away from its agent. From the list, the request is held for 6 s with an Undo option. Multi-select covers unread rows only, maximum 50.
- `?notice=` with `approved`, `rejected`, `send-failed` or `decide-refused` shows a matching result message.
- Back navigation restores loaded pages and scroll position. On wide screens the list stays beside the conversation. Filters survive opening a conversation.

**Conversation**: `GET /api/conversations/{handle}?cursor=<after>&limit=100` -> `{conversation, items[], cursor}`. The client asks for another page only if exactly 100 items came back and the cursor advanced.

- item: `{cursor, handle, kind, at, text, status, final, in_reply_to, trust, project, target, event_id, slack_kind, count, from:{kind, name, label, agent, auth, trust, workspace, channel, channel_name, user, user_name, thread_id, thread_ts, ts, message_id, ...}}`
- Each message has a provenance line: sender kind, workspace, channel, trust, thread, message id, and a link to the item it answers.
- Opening an unread conversation sends the read action automatically, with `cursor` = cursor of the last item whose `handle` is the conversation root, plus `count` if that item is a `watch_digest` (digests grow in place, so the count guards against marking unseen events).
- The console cannot compose or reply to messages.
- Owner, agent and external senders are visually and textually distinct.

## A11. Memory

- Scope counts: `GET /api/memory?limit=1` -> `{scopes:{<scope>:{<namespace>:<count>}}, items, next_offset}`. Scopes are grouped as general, `project:*`, `agent:*`.
- Notes of a scope: `GET /api/memory?scope=&limit=50&offset=&q=`, paged by `next_offset`.
- One note: `GET /api/memory?id=` -> `{entry:{id, scope, namespace, key, title, summary, writer, updated_at, path, created_by, content_by, sync_source, body, tags, history:[{rev, at, source, action}]}}`.

| Action | Request | Result |
| - | - | - |
| Edit | `POST /api/memory/{id}/edit {"title"<=200,"body"<=20000,"tags":[]}` | `{id}` |
| Rename | `POST /api/memory/{id}/rename {"path"<=250}`; the path stays under the note's current root (`/memories/general/`, `/memories/projects/<slug>/`, `/memories/agents/<name>/`) | `{renamed}` |
| Move | `POST /api/memory/{id}/move {"to_scope"}`; only unarchived projects are offered | `{moved, to}` |
| Promote to general | `POST /api/memory/{id}/promote` | `{moved, to:"general"}` |
| Restore revision | `POST /api/memory/{id}/restore {"rev"}` | `{id, restored}` |
| Delete | `DELETE /api/memory/{id}` | `{deleted}` |
| Agent sync switch | `GET` / `POST /api/memory/settings {"sync":bool}` | `{sync}` |

**Backup view** (`view=backup`):

- `GET` / `POST /api/memory/backup` with `{remote, branch, author_name, author_email, enabled, credential_saved, credential_claimed_at, last_attempt_at, last_success_at, last_commit, last_error, git_available}`.
- `POST` with `"claim":true` adds `link` and `link_expires_at`: a private page where the owner stores the Git credential. The client opens it only if it is HTTPS (or HTTP on loopback) and its path starts with `/claim/` or `/routines/claim/`; it shows a countdown.
- `POST /api/memory/backup/now` starts a backup. `POST /api/memory/backup/restore` restores from the remote after confirmation and reports counts.
- `last_error` is shown as one of four hints: credential problem, remote branch changed, repository not found, connection problem.
- Archive: `GET /api/memory/export` -> zip named `crabwire-memory-YYYYMMDD.zip`; `POST /api/memory/import`, body `application/zip` -> `{created, updated, unchanged, conflict, skipped}`.

## A12. Audit

`GET /api/audit?limit=50&actions=<comma list>&cursor=<int>` -> `{items:[{id, at, origin, source, destination, action, outcome, target, ref, detail, project, metadata}], next_cursor}`.

Server parameters: `limit` 1-200 (default 50); `actions` or `action`, comma lists, together at most 50 names of at most 100 characters (`invalid actions` otherwise); `origin`; `outcome`; `conversation` (a handle); integer `cursor` (`invalid cursor` otherwise). There is no project filter: the project page links to `/audit?project=<slug>`, but the reference console ignores that parameter and shows the full log.

| Tab | `actions` |
| - | - |
| All | omitted |
| Routes | `route_set, route_remove, auto_link, auto_route, visibility_set` |
| Tokens | `token_claim, routine_claim, connect_code, connect_redeem, connect_revoke, register, routine_register, routine_add, routine_remove, add, remove` |
| Memory | `memory_write, memory_delete, memory_move, memory_promote, cross_read` |
| Messages | `agent_send, send, delegate, fire, reply, post, react, request_write, listen_note, turn_cap, conversation_resume, cancel, webhook, chat_event, send_refused, send_key_fallback, owner_delivery` |

Columns: when, project, who, what, detail, via. Each known action/outcome pair is rendered as a localised sentence from the structured fields; `refused`, `error`/`failed`, `duplicate`, `dropped` and `queued` change the sentence. An unknown action is shown as its name with underscores replaced by spaces, plus target and outcome. Structured `metadata` is preferred; older rows fall back to the full `detail` text. Reasons for dropped webhooks and chat events are shown as plain text. The console has no write action here.

## A13. Settings and About

**Settings**

- Theme and language; copyable commands `crabwire up`, `crabwire status`, `crabwire log`.
- `GET /api/settings` -> `{version, mcp_url, deploy_platform:"fly"|"render"|"railway"|"compose"|"local"|null, public_url, data_dir, owner_key_masked, host, uptime_seconds}`. `owner_key_masked` is a constant row of eight bullets or `null`; it carries no part of the key. The platform selects the deployment guide link; unknown gives the general guide.
- Companions: `POST /pairing/companion` -> `{code, expires_in_s}`, hidden when it expires; `GET /api/companions` -> `{companions:[{id, name, platform, online, capabilities[]}]}`; `POST /api/companions/{id}/revoke` -> `{ok:true}`.
- Connection list: the state of every platform in A14, each linking to its page.
- Passkeys: `GET /auth/passkeys` -> `[{id, name, created_at, last_used_at}]` (`404`/`405` = feature absent), add as in A6, `DELETE /auth/passkeys/{id}`; error `last_method` explains that the last sign-in method cannot be removed.
- Sign out: `POST /auth/logout` (`204`); for Access sessions a link to `/cdn-cgi/access/logout`.
- File limits: `GET` / `POST /api/settings/files`, `{max_bundle_bytes, max_file_bytes, max_files, retention_days, url_ttl_seconds}`; POST may be partial. Sizes are edited in MiB (1,048,576 bytes).

**About**

- `GET /api/about` -> `{version, commit, build_date, blocks:[{name, id, version}]}`; missing values are `"unknown"`; a commit is 7-64 hex characters.
- `GET /api/update` -> `{current, available, action, reason, can_apply, started, help_url}`. `POST /api/update` has no body, needs CSRF, returns the same shape. Reasons with their own message: `check_failed, verification_failed, rolled_back, apply_failed, apply_stalled, idle` (`idle` = queued until idle). With `can_apply:false` the manual `action` is shown as text with a link to official documentation only.
- `GET /api/health` -> `{status:"ok"|"degraded", problems[], commit?}` is available to the client.

## A14. Connections

Platforms: `slack, discord, telegram, lark, matrix, wechat, imessage, github, webhook`.

`GET /api/connections/{platform}` -> `{platform, state, block|null, details|null}`; `state` is `connected`, `disconnected`, `not_configured`, or (Telegram only) `in_use_elsewhere`. A platform that is not configured shows its setup prompt (A8).

| Platform | `details` |
| - | - |
| slack | `{workspaces:[{name, intake:"socket"\|"poll"\|"none", connected}]}` |
| discord | `{bot_name, owner_ids, avatar:{file, state:"applied"\|"failed"\|"pending"\|"not_configured", url}, invite_url, guilds:[{id, name, owner_id, space, channels:[{id, name, project, listening}]}]}` |
| telegram | bot fields as Discord, `chats:[{id, title, type, space, listen:"direct"\|"listening"\|"unlisted"}]`, `receiver_issue?` |
| lark | `{domain:"feishu"\|"lark", request_url, credentials_saved, request_verified, bot_name, owner_ids, seen_chats}` |
| matrix | `{homeserver, bot_user_id}` |
| wechat | `{owner_id, login:{state, generation, has_qr, can_start}}` |
| imessage | `{companion_name, handles, last_message_at}` (epoch) |
| github | `{repositories, credential:"app"\|"pat"\|null, dropped, refused}` |
| webhook | `{webhooks:[{id, name, verify, events, refused, last_event_at, secret:"set"\|"waiting", direction}]}`; inbound rows add `to`, `url`; outbound rows add `address`. An outbound target URL is never returned |

Platform actions:

- Lark: `POST /api/connections/lark/credentials[?block=] {"app_id","app_secret","verification_token","encrypt_key"}`, each at most 512 characters -> `{ok:true}`. The form is cleared before the request is sent. The request URL is copyable, and polling shows when Lark has verified it.
- WeChat: `POST /api/connections/wechat/login {}` starts; login states `idle, waiting, scanned, pin_required, confirmed, refresh_failed, reconnect, error`. QR image `GET /api/connections/wechat/qr?generation=<n>`, reloaded when `generation` changes. PIN `POST /api/connections/wechat/login/pin {"pin":"^[0-9]{1,12}$","generation":n}`. Never starts without an owner action; `can_start` controls the button.
- iMessage: `PATCH /api/connections/imessage/handles {"handles":[...]}`; `400` for an invalid handle.
- Avatar image: `GET /api/connections/{platform}/avatar`.

**Bot identity** (discord, slack, telegram): `GET` / `POST /api/bot-identities/{block}` -> `{block, platform, identity, spaces:[{id, name, identity}]}` with `identity = {name, icon_url, can_edit, can_edit_icon?, permissions_url, overridden, post_every_agent?}`.

- POST body: `{"space"?, "name"?, "icon"?:<base64>, "post_every_agent"?}` or `{"space"?, "reset":true}`. Without `space` it changes the bot itself.
- Icon: PNG, JPEG or WebP, at most 2 MiB and 2048 px per side; checked in the browser before upload.
- Name maximum: Discord 32 (minimum 2 at bot level), Telegram 64, Slack 80.
- Errors: `invalid_identity, invalid_icon, request_too_large, missing_permission` (links `permissions_url`), `csrf, identity_unavailable`.
- `icon_url` must match `^/avatars/(?:crabwire|bot-[0-9a-f]{48})\.png$`.
- Edits are local until Save and are kept per scope.

## A15. Channel modes and chat routing

**Modes**: `GET /api/modes` ->

```
{ schema: {modes:[off,watch,assist,triage,work], dm_modes:[off,watch],
           actions:[reply,label,comment,open_issue,link_duplicate,notify_owner], default},
  spaces: [{block, space, channel, name, kind, mode, source, project, target, override_channel,
            actions, triage_actions, digest:{pending, next_at}|null, problems[]}],
  dm: [{block, mode, source}],
  github: {installation, checked_at,
           installations:[{block, permissions, repositories, permissions_url}]} | null }
```

`kind`: `channel, thread, forum, group, topic, repo, dm`. `source`: `override, channel, space, project, default, legacy`.

- Save: `POST /api/modes {"block","space","channel","mode","target"?,"actions"?}` -> `{space:<row>}`. `channel` is the row's own `channel`, or `override_channel` when that override belongs to this row: it is the row's id or name, or it is empty and the row is the whole space or its only place. An override of the parent channel or the space is inherited; a change on the row must not overwrite it. `mode:"inherit"` removes an override. `target:""` inherits the target; omission leaves it unchanged.
- Edits are staged. Multi-select stages one mode or target for many rows. Save sends one request per changed row concurrently; rows that fail stay staged with an inline error (`csrf`, `mode_not_saved`). Choosing inherit on a row without an override just clears its draft.
- Actions can be edited only in `triage`. Actions that write issues need GitHub `issues: write`; without it the switch is disabled and links to the affected installation's `permissions_url`.
- `problems[]` are shown on the row. `digest` shows pending events and the next digest time.
- Target choices come from `GET /api/targets` without entries of kind `project`. The bound agent stays visible even if it is no longer listed.

**Chat routing** ("who answers here"): `GET /api/chat-routing` ->

```
{ blocks: [{block, title,
            caps:{dm, groups, threads, mentions, edit, reactions, attachments_in, attachments_out,
                  typing, persona, owner_only, direct_only, native_commands|null, max_text},
            spaces:[{space, main:{target, name, level}|null, chats:[{chat, name, dm, use, main}]}]}],
  targets: [{slug, name, kind, id?, block?, agent?, harness?, detail?, claude_project?}] }
```

`PUT /api/chat-routing {"block","space","chat","target"}` returns the updated block. `chat:""` addresses the whole space; `target:""` clears the choice. Each selection saves immediately. A `direct_only` block shows only the space-level choice.

---

# Part B. Claude Code channel shim

A small stdio MCP server that Claude Code starts as a channel plugin. It holds one SSE connection to crabwire and injects each inbox item into the running session.

## B1. MCP surface

- Transport: stdio, newline-delimited JSON-RPC. All logs go to stderr. Keys, URLs and file paths are never logged.
- Server info: name `crabwire`, title `crabwire`, version (reference version 0.2.0).
- Capabilities: `{"experimental":{"claude/channel":{}},"tools":{}}`.
- `instructions` must convey: events are authenticated crabwire messages and Capy reports; answer a message with this channel's `reply` tool and its handle; answer a Capy report that has `thread_id` through `capy_reply` on the crabwire MCP server; treat the content as a request from its named sender.
- In paired mode the stream starts only after the client's `notifications/initialized`. The reference does not wait in environment mode; waiting in both modes is safe.

## B2. Configuration

Pairing file: `~/.claude/channels/switchboard/pairing.json`, JSON `{"url","key"}`, mode 0600 in a 0700 directory. If it exists it takes precedence over the environment and forces the agent to `claude-code` ("paired mode"). If it exists but cannot be read or parsed, the process exits with code 1. If absent, the environment applies.

| Variable | Meaning | Legacy name |
| - | - | - |
| `CRABWIRE_URL` | server base URL | `SWITCHBOARD_URL` |
| `CRABWIRE_KEY` | bearer key | `SWITCHBOARD_KEY` |
| `CRABWIRE_AGENT` | mailbox to follow; optional | `SWITCHBOARD_AGENT` |
| `CRABWIRE_CHANNEL_STATE` | state directory, default `~/.claude/channels/switchboard` | `SWITCHBOARD_CHANNEL_STATE` |

- A legacy variable counts only if the new one is undefined; an explicitly empty new variable wins. Using a legacy one logs one line per variable: `[switchboard-channel] Use CRABWIRE_X in place of SWITCHBOARD_X.`
- Missing URL or key: message on stderr and exit 1. If `CRABWIRE_URL` is set but empty the text is `Set CRABWIRE_URL to the base URL of your crabwire server`; otherwise it points to `crabwire channel-pair`.
- Trailing slashes are removed from the URL.

Plugin packaging: marketplace `crabwire`, plugin `crabwire`, install `/plugin install crabwire@crabwire`, start with `claude --dangerously-load-development-channels plugin:crabwire@crabwire`. The plugin's user settings are `url` and `key` (sensitive), mapped to `CRABWIRE_URL` and `CRABWIRE_KEY`; `CRABWIRE_CHANNEL_STATE` is `${CLAUDE_PLUGIN_DATA}`.

## B3. Pairing command

`crabwire channel-pair --url <https URL> [--project <slug>]`

1. `POST <url>/connect/register {"agent":"claude-code","client":"crabwire Claude Code channel","project":<slug>|null}` -> `{poll_url, approve_link, poll_token, expires_in_s}`.
2. `poll_url` must be exactly `<url>/connect/register/<[A-F0-9]+>`, otherwise abort.
3. Print the approval link for the owner. Print no secret.
4. `GET poll_url` with `Authorization: Bearer <poll_token>` every 2 s while the answer is `202`, for at most min(900, `expires_in_s`) seconds.
5. `410` means refused or expired, `404` an unknown request or wrong poll token; both stop the command. `200 {"code"}` -> `POST <url>/connect {"code"}` -> `{agent, key}`; `agent` must be `claude-code`.
6. Write the pairing file atomically.

Requests use a 15 s timeout, follow no redirects and ignore proxy environment variables.

## B4. Inbox stream contract (server side)

`GET /inbox/events`, `Authorization: Bearer <key>`.

| Input | Meaning |
| - | - |
| `agent` query | optional; if present and non-empty it must equal the key's own agent |
| `after` query | start after this cursor; wins over the header; a non-integer is ignored |
| `Last-Event-ID` header | same as `after` |
| `channel=claude-code` query | request the channel lease |

- `401` without a valid key. `403` with `error: "forbidden"` if the key's tool list excludes `inbox` or `agent` names another mailbox.
- Without a start cursor the stream begins at the current head: only new items.
- Headers: `Content-Type: text/event-stream`, `Cache-Control: no-store`, `X-Accel-Buffering: no`.

Frames:

```
retry: 3000
event: ready
data: {"cursor":<start or head>,"agent":"<agent>"}

id: <cursor>
event: item
data: <item JSON>

event: heartbeat
data: {}
```

- Heartbeat after 15 s without other traffic. Items of kind `watch_digest` and `context` are not sent. Streaming does not advance the mailbox's read cursor.
- Item JSON: `cursor, handle, owner, destination, kind, at` (ISO 8601), `message_id`, plus the stored fields (`text, status, from, in_reply_to, conversation, project, event_id, addressed_to_us, targeted_elsewhere, pull_requests, thread_id, ...`).
- Channel lease: granted only if agent is `claude-code`, the key came from pairing, a start cursor is given and `channel=claude-code`. The stream is then limited to the key's project scope (or `general`), and while it is open a message to `claude-code` in that scope counts as woken through the channel (wake result `{"channel":"claude-code"}`) in place of firing a routine. Revoking the key ends the stream. The lease ends with the connection.

Related long poll: `GET /inbox/poll?after=&timeout=&agent=` -> `{items, cursor, timed_out}`; `timeout` defaults to 25 and is clamped to 0-55 s. The shim does not use it.

## B5. Shim connection behaviour

Request: `GET <url>/inbox/events?agent=<agent>&after=<cursor>`, plus `&channel=claude-code` in paired mode. Headers `Authorization: Bearer <key>`, `Accept: text/event-stream`, `User-Agent: crabwire/<version> (channel)`. Redirects are refused, so the key is not forwarded.

**Bootstrap**, when there is no cursor or the agent is not configured: connect without `after`. The first frame must be `ready` with a valid cursor and a non-empty agent equal to the configured one, if any. The start position is `unread_cursor` from that frame if present, valid and not above `cursor`; otherwise `cursor`. Save it, then connect again with `after`. The reference server does not send `unread_cursor`; clients accept it.

**SSE parser**: LF and CRLF line ends, frames split at any byte including inside UTF-8 characters, `:` comment lines ignored, multiple `data:` lines joined with a newline, no dispatch without data, `id` does not carry over to the next frame.

**Items**:

1. The id must be a valid cursor string and the item's owner must equal the agent; otherwise fail the connection and reconnect.
2. An id <= the current cursor is skipped (duplicate).
3. Send the notification, then store the cursor. Delivery is therefore at least once.

**Reconnect**: delay 1 s, doubling to 60 s at most; reset by a heartbeat or a processed item. `401` logs that the key was rejected; the shim keeps retrying. Closing stdin ends the process and aborts the stream.

## B6. Cursor storage

- Cursor string: `^(0|[1-9]\d{0,18})$` and <= 9223372036854775807. Compare as 64-bit integers, not floating point. In JSON a cursor may arrive as a number or a string; accept both.
- File: `<state>/cursor-<h>`, `<h>` = lowercase hex SHA-256 of the compact JSON array `[<normalised url without trailing slashes>,"<agent>"]`. Content: cursor and a newline. A different server or agent uses a different file.
- Write a temporary file in the same directory, then rename. File mode 0600, directory 0700.
- On read, use the file's value if it is larger than the one in memory (another process may have advanced it).
- Corrupt file: rename to `<file>.corrupt-<uuid>`, warn once, start from the server head and ignore `unread_cursor`. If found corrupt while streaming, reconnect.
- Save failure: warn once, keep the position in memory and continue.
- Migration: with no `cursor-*` file present, read the older `<state>/cursor`. If the state directory is the plugin data directory and its last component is `crabwire-crabwire`, also look in the sibling `switchboard-switchboard/cursor`. After migration rename the old file with the suffix `.migrated`.

## B7. Notification payload

Method `notifications/claude/channel`, params `{"content": <string>, "meta": {<string>: <string>}}`.

`content`:

1. The item's `text`; if empty and there is a `status`, `Thread status: <status>`; else empty.
2. If `pull_requests` is non-empty, append a blank line, `Pull requests:` and one `- <url>` line each.
3. In paired mode and for a replyable item, append `\n\n---\n` and a short hint: answer with this channel's `reply` tool and the given handle; use `memory_search` and `memory_write` for shared memory.

`meta`: values are always strings, keys contain only letters, digits and underscores (Claude Code turns them into tag attributes).

| Key | Value |
| - | - |
| `kind` | item kind |
| `handle` | item handle |
| `agent` | mailbox owner |
| `cursor` | decimal cursor |
| `event_id` | `<h>:<cursor>` with `<h>` from B6; stable across redelivery |
| `thread_id` | only when the item has one |
| `status` | only when the item has one |

Example:

```
{"jsonrpc":"2.0","method":"notifications/claude/channel",
 "params":{"content":"Please check the build.",
  "meta":{"kind":"message","handle":"h_0123456789abcdef","agent":"claude-code",
          "cursor":"42","event_id":"<64 hex>:42"}}}
```

## B8. Reply tool

Listed only in paired mode. Name `reply`; input `{"handle": string, "text": string}`, both required, no others.

- An item is replyable if it has a handle, has no `in_reply_to`, is not `targeted_elsewhere`, and is either of kind `message` or of a kind ending in `_event` with `addressed_to_us` true.
- Only handles received as replyable in this process are accepted; the newest 1024 are kept.
- `text` must be non-blank and at most 20,000 characters. Only one reply at a time per handle.
- Effect: MCP over `POST <url>/mcp` with the bearer key, tool `reply` with `{"conversation":<handle>,"text":<text>,"final":true}`, then close the MCP session.
- Success: the handle is forgotten and the result is `Reply sent to crabwire.` A failure is an `isError` result that distinguishes invalid arguments, refusal by crabwire, and an unconfirmed outcome (transport failure after sending). After a failure the handle remains usable.

## B9. Session state hooks and skills

The plugin also registers hooks that report session state to a local crabwire companion: `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse` (matcher `Write|Edit|MultiEdit`, asynchronous), `PermissionRequest`, `Notification` (matcher `permission_prompt|elicitation_dialog|agent_needs_input|idle_prompt`), `Stop`, `StopFailure`, `SessionEnd`. Each passes the hook JSON on stdin to `crabwire hook claude-code`, only if `${CRABWIRE_COMPANION_HOME:-$HOME/.config/crabwire}/hooks.sock` is a socket. They always exit 0 and time out after 1 s, so a missing companion never affects the session. The hook client also requires the socket (0600) and its directory (0700) to belong to the current user.

Three skills are bundled, `crabwire-captain`, `crabwire-coding-agent` and `crabwire-routine`: short role guides that tell the agent to call `crabwire_guide` first and prefer its answer when versions differ. Write new text for them.

---

# Part C. OpenClaw integration

## C1. Packaging and configuration

- Plugin id `crabwire`, package `@crabwire-one/openclaw` 0.1.0, OpenClaw >= 2026.11.11, Node >= 24. The plugin runs in OpenClaw's Node process, so this part stays JavaScript/TypeScript in any rewrite.
- `crabwire hook openclaw --install-plugin` copies the bundled plugin to `${XDG_CONFIG_HOME:-~/.config}/crabwire/plugins/openclaw` (replacing an older copy), runs `npm ci --omit=dev --prefix <dir>`, then `openclaw plugins install --link --force --accept-capabilities <dir>`. A missing program or a failing step stops with an instruction to fix it and run again.

Configuration under `channels.crabwire`; unknown properties are rejected:

| Key | Type |
| - | - |
| `enabled` | bool |
| `url` | string |
| `key` | string, or secret reference `{source:"env"\|"file"\|"exec", provider, id}` |
| `dmPolicy` | `allowlist`, `open`, `disabled` |
| `allowFrom` | string array |
| `defaultAccount` | account id |
| `accounts` | map from `^[a-z0-9][a-z0-9_-]{0,63}$` to `{enabled, url, key, dmPolicy, allowFrom}` |

- The default account exists when there are no named accounts or a top-level key is set. Its key falls back to environment variable `CRABWIRE_KEY`. Named accounts inherit `url` and policy, never the key.
- Policy: neither `dmPolicy` nor `allowFrom` -> open to all; `allowFrom` alone -> allowlist; an account's own `allowFrom` without its own `dmPolicy` -> allowlist. Entries are trimmed and lowercased. `*` has no effect in an allowlist.
- URL: HTTPS to any host; HTTP only to `localhost`, `[::1]`, 127.0.0.0/8, 10.0.0.0/8, 172.16.0.0/12, 192.168.0.0/16, 100.64.0.0/10. No user info, query or fragment. Trailing slashes removed. An invalid URL means the account is not configured.

## C2. Inbox loop

- `GET <url>/inbox/events` with no query. Headers: `Authorization: Bearer <key>`, `Accept: text/event-stream`, `User-Agent: crabwire-OpenClaw/0.1.0`, `Last-Event-ID: <cursor>` once a cursor is known.
- Requires `200` and `text/event-stream`; redirects refused. 45 s without a frame aborts and reconnects. Backoff 1 s doubling to 60 s, reset after a processed item. The parser accepts LF, CRLF and bare CR, including a CRLF split across chunks.
- The first `ready` without stored state stores its agent and cursor. A `ready` naming a different agent discards the state and reconnects.
- State file: `<openclaw state dir>/plugins/crabwire/<sha256 hex of JSON [accountId,url]>.json`, written atomically (0600, directory 0700): `{agent, cursor, handled, pending:{cursor, failures, text?}, roots}`. `roots` maps handles to their conversation root; newest 1000 kept.

Per item:

1. The cursor in the data must equal the frame id. An id at or below the stored cursor is skipped.
2. It becomes a message if it has a valid handle, a sender agent name and non-blank text. A `message` item that lacks these counts as a failure; other kinds are acknowledged without a turn.
3. Conversation = the item's `conversation`; else the known root of `in_reply_to`, or `in_reply_to` itself; else its own handle. Message id = `message_id`, or `crabwire-<cursor>`. Timestamp from `at`.
4. The sender must pass the policy; otherwise acknowledge without a turn.
5. Run one agent turn in a session keyed by account and conversation (direct chat). Only the final text is used.
6. Persist the reply text, then call MCP `reply {"conversation":<item handle>,"text"}`. After a restart a persisted text is sent without running the turn again.
7. Call `inbox_ack {"cursor"}`, then store the cursor.
8. At most 5 attempts per item, counted across turn, reply and ack and persisted over restarts. Then log, acknowledge and move on.

## C3. MCP calls and outbound sends

- `POST <url>/mcp`, streamable HTTP, client name `crabwire OpenClaw channel`, 15 s timeout, redirects refused. The result is `structuredContent`, or JSON in the first text block. `isError` or `delivered:false` is a failure. The handle is `handle`, else `conversation`.
- Targets, each with an optional `crabwire:` prefix: a handle; `agent:<name>` or a bare name matching `[a-z0-9][a-z0-9-]{0,39}` (lowercased); `<block>:<kind>:<id>` (case kept).
- A handle target, or a send with a reply reference: `reply {"conversation","text"}`. Otherwise `send {"to","task"}`.

## C4. Tool access and MCP Events alternative

- Tools: `openclaw mcp set crabwire '{"transport":"streamable-http","url":"<base>/mcp","headers":{"Authorization":"Bearer ${CRABWIRE_KEY}"}}'`. The crabwire tool `connect(what="openclaw")` returns a pairing code, these steps and an optional configuration snippet.
- MCP Events, for hosted gateways: OpenClaw's own events plugin subscribes to crabwire. It needs a public HTTPS callback origin and only the path `/plugins/mcp-events/callback/` exposed. Discover with `events/list`; subscribe with `events/subscribe` to `switchboard.message.created`, argument `mailbox_id: "openclaw"`.
- The webhook is only a wake signal. The agent calls `event_get` with the `webhook-id`, then `get_message` with the event's `message_id`, and answers with `reply`. `event_verify` checks a signature; receivers that verify themselves use `/.well-known/crabwire-webhook-keys`.
- Use one delivery method per mailbox. Turn the channel off before switching to events, otherwise each message is handled twice.

---

# Edge cases worth testing

Console serving and security
1. Signed-out deep link with query round-trips through `next`; `//evil`, `/\evil`, encoded control characters and `/login` fall back to `/`.
2. Bearer agent key on a page route redirects to `/login`; the same key on `/api/*` gives `401 signed_out`.
3. Missing bundle: shell `503`, while `/login`, `/healthz`, `/mcp` and the inbox feeds still respond.
4. `304` for a hashed asset keeps the immutable header; `theme.js` is `no-cache`; `/app-assets/index.html` and traversal are `404`.
5. Writes with `Origin: null`, duplicate mismatching origins, a wrong token or the wrong header name give `403 csrf`, also on unknown API paths.
6. `/classic/inbox/x?notice=approved&foo=1` keeps only the notice; HEAD on legacy redirects has an empty body.

Localisation
7. `zh-TW`, `zh-Hant-HK`, `zh-SG`, `pt-BR`; q values of 0, above 1 and ties; an invalid `?lang=` does not set a cookie.
8. A structured message with an unknown key, or a missing argument, shows the raw English text.
9. French plural with 0; Spanish grouping at 9,999 and 10,000.

Console behaviour
10. Expired or used link shows its own message, not a signed-out redirect; the fragment disappears before the request; the token is posted once.
11. A conversation with exactly 100 items; a growing digest is marked read with its `count`; Undo within 6 s sends nothing.
12. Approving a Slack write whose delivery fails reports failure although it was approved.
13. Bulk mode save with one failing row keeps only that row staged.
14. Trimmed issue report; popup closed on error; unknown `draft_id`.
15. Rename of a note to another scope's root is refused; import reports conflicts separately.
16. WeChat QR changes with `generation`; a PIN for an old generation is refused.
17. Outbound webhook URLs and all token values are absent from every response.

Channel shim
18. Unreadable pairing file exits 1; a missing one falls back to the environment; empty `CRABWIRE_URL` with a legacy variable set does not use the legacy value.
19. First start without a cursor delivers no history; restart resumes after the saved cursor.
20. Crash between notification and cursor save redelivers with the same `event_id`.
21. Cursors above 2^53 compare correctly; `007`, `-1` and 9223372036854775808 are invalid.
22. Corrupt cursor file is renamed and the stream starts at head; a read-only state directory still delivers.
23. SSE frames split in the middle of a UTF-8 character or between CR and LF; comment-only frames; `ready` for another agent.
24. A redirect from the server never receives the key.
25. `reply` for an unknown handle, one already answered, blank text, 20,001 characters, or two concurrent calls.
26. In environment mode `tools/list` is empty and no hint is appended to the content.
27. A paired stream suppresses the routine wake for its own project only; key revocation ends the stream.
28. Item without text but with status; item with `pull_requests`; numeric `thread_id` is sent as a string.

OpenClaw
29. Restart after the reply text was persisted sends the reply without a second model turn.
30. Five failures split across turn, reply and ack, including a restart, drop the item exactly once and acknowledge it.
31. Denied sender is acknowledged with no turn; `*` in an allowlist admits nobody.
32. Named account without a key stays unconfigured even when `CRABWIRE_KEY` is set.
33. Follow-up chains map to one session through `roots`; entry 1001 evicts the oldest.
34. HTTP URL with a public host is refused; 100.64.0.1 is accepted.
35. A stalled connection with no heartbeat for 45 s reconnects with `Last-Event-ID`.

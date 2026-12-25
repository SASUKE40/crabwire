# 33. Chat integrations other than Slack
Scope: Discord, Telegram, Matrix, Lark/Feishu, WeChat and iMessage.

The platform-neutral chat layer (routing choice, mailboxes, modes, visibility) is only summarised here, to the depth needed to connect a platform to it. Discord and Telegram are specified most precisely.

Conventions in this file:
- "Block" means one configured integration instance. Its name (`discord`, `telegram`, or an operator-chosen name) prefixes its tools and appears in routes.
- "Space" means an operator-labelled grouping inside a block: a Discord server, a set of Telegram chats, and so on.
- "Root" means the message id that identifies a conversation thread.
- "Target" means the agent (or other destination) that receives a routed message.
- Literal strings are given in quotes only where a client or test can match on them.

## 1. Shared conventions
### 1.1 Capability matrix
| | Discord | Telegram | Matrix | Lark | WeChat | iMessage |
|---|---|---|---|---|---|---|
| Direct messages | yes | yes | yes | yes | yes | yes |
| Groups | yes | yes | yes | yes | no | no |
| Threads | yes | yes | yes | yes | no | no |
| Mentions | yes | yes | yes | yes | no | no |
| Native command menu | `discord` | `telegram` | none | none | none | none |
| Edit own message | yes | yes | yes | yes | no | no |
| Reactions | yes | yes | yes | yes | no | no |
| Attachments | none | none | none | none | none | none |
| Typing indicator, resend period | 8 s | 4.5 s | 25 s | none | none | none |
| Native per-agent persona | yes (webhook) | no (bold prefix) | no | no | no | no |
| Owner only | no | no | no | no | yes | yes |
| Max text per message | 2000 | 4096 | 16000 | 4000 | 4096 | 8000 |

### 1.2 Common block configuration
| Key | Type | Default | Meaning |
|---|---|---|---|
| `use` | string | block name | Platform id |
| `enabled` | bool | platform dependent | Setting `DISCORD_BOT_TOKEN` or `TELEGRAM_BOT_TOKEN` in the environment enables that block without config |
| `connect` | bool | `true` | `false` keeps the block loaded but opens no provider connection |
| `spaces` | map | platform dependent | label to space settings |
| `agents` | map | empty | agent to a list of space labels, or `"*"` |
| `avatar` | string | none | File name, regex `^[A-Za-z0-9][A-Za-z0-9_.-]{0,63}\.(png\|jpe?g\|gif)$` |
| `refresh_minutes` | number | 30 | Directory refresh period |
| `target_aliases` | map | empty | Short name to target |
| `daily_cap` | int or null | null | Maximum post and reply actions per day |
| `token_env` | string | see 3.4 | Must match `[A-Za-z_][A-Za-z0-9_]*` |
| `dm_mode` | `watch` or `off` | `watch` | Handling of DMs from people who are not owners |

Space label regex: `^[a-z0-9][a-z0-9_-]{0,39}$`.

Common space keys:
| Key | Meaning |
|---|---|
| `owner_ids` | Platform user ids with owner trust |
| `known` | Map of platform user id to display name |
| `listen` | Legacy list of channels; behaves as assist mode on Discord, Telegram and Lark |
| `default_target` | Target when nothing else decides; lowercased |
| `project` | Project slug for the space |
| `channel_projects` | Map of channel id or `#name` to project |
| `bot_posts_per_hour` | Integer >= 1, default 20; loop guard per thread |
| `command_senders` | Non-owner users allowed to run chat commands |
| `mode`, `channels` | Channel mode defaults and per-channel overrides (see the channel modes spec) |

Validation rules:
- Every id is checked against the platform's id pattern.
- An `agents` entry naming an unknown space label is a configuration error.
- Configuration errors name the offending path as `blocks.<name>.<key>`.

### 1.3 Trust
- `owner`: the sender id is in the space's owners.
- `known`: the sender id is in `known`.
- `external`: everyone else.

Text from anyone other than an owner is delivered inside an untrusted frame whose opening marker begins `<<<crabwire-untrusted`. Any such marker inside the sender's text is neutralised first.

For visibility rules a chat user is identified as `<platform>:<user id>`. A channel has the resource `channel:<space>/<channel>` and, where a name is known and matches `[a-z0-9][a-z0-9_.-]{0,79}` after lowercasing, the alias `channel:<space>/#<name>`.

### 1.4 Addressing and roots
A message is addressed to the bot when any of these holds:
1. It mentions the bot (platform-specific detection).
2. It is a direct message.
3. It is in a thread that crabwire started or has answered.
4. It is a reply to a message the bot sent.
5. The platform is direct-only (WeChat, iMessage).

The root of an inbound message is chosen in this order:
1. If it replies to a message the bot sent, the root stored for that bot message.
2. Otherwise its thread id, if it has one. Exception: on Telegram a forum topic is a conversation scope, not a root; the message id is still used as root.
3. Otherwise the message's own id.

Every part of a multi-part bot post is recorded, so replying to any part resolves to the same root and target.

### 1.5 Deduplication
- Key: (block, space, channel, message id).
- The claim on a key is released if processing raises, so the platform's redelivery can succeed.
- Keys are kept for 14 days.

### 1.6 In-chat commands
Recognised only when the message is addressed to the bot. They are answered in chat and not forwarded.
| Input | Effect |
|---|---|
| `/use <name>` | Makes that agent answer in this chat, or in this thread if sent in a thread |
| `/use default` | Clears the choice |
| `/who` | Says who answers here |
| `/agents` | Lists the agents that can answer |
| `@name text` | Sends this one message to that agent |
| `//text` | Sends `/text` literally, with no command handling |

- `/cmd@bot` is honoured only on Telegram, and only when the handle is this bot's.
- Commands are limited to owners and `command_senders`; bots never qualify. Others are told "Ask the owner to run this command here."
- Name resolution, first hit wins: exact slug, exact display name, prefix (at least 2 characters), fuzzy similarity ratio >= 0.75. Comparison uses casefolded alphanumerics only. If ambiguous, the reply lists up to 5 candidates.
- A legacy form is also accepted after a mention: a leading slug `[A-Za-z0-9][A-Za-z0-9-]{0,39}` followed by `:`, `,`, whitespace or end of text selects a target.

English replies clients may match on:
- "{name} answers here now."
- "{name} answers in this thread now."
- "{name} answers here."
- "{name} answers in this thread."
- "Agents here are {names}. {suffix}"
- "Which one? {names}."
- "Send /use and an agent name to choose who answers here."
- "Send /agents to see who can answer."
- "{name} is away. Your message waits for {name}."

The away notice is posted once per target and is re-armed when that target next answers.

### 1.7 Inbox event
Kind is `<platform>_event`. Fields:
| Field | Notes |
|---|---|
| `event_id` | `<space>:<channel>:<message>` |
| `chat_kind` | `dm`, `mention`, `reply` or `listen` |
| `addressed_to_us` | bool |
| `text` | Framed when the sender is not an owner |
| `raw_text` | Optional; the sender's text |
| `subject` | One line, e.g. "Dana in Discord #builds asks: check the canary" |
| `target`, `target_kind` | The chosen destination |
| `trust` | `owner`, `known` or `external` |
| `from` | `{kind, space, channel, channel_name, user, user_name, thread?, is_bot, trust, message, root, link}` |
| `route_level`, `mode`, `actions`, `note` | Optional routing detail |

When a target is private and the sender is not an owner, the item is filed as `context` rather than as a request, with a limit of 5 per sender per 600 s.

A routed task's text is made of these parts, separated by blank lines: the subject, the body, the message link, and a line saying "Your final reply is posted back in that <Platform title> thread as <name>."

### 1.8 Reply relay
- Final and message replies from the target are posted back to the originating thread.
- They go to the same thread when the requester was an owner, the target is not private, or the channel is not shared. Otherwise they go to the first owner's DM, prefixed "Reply from {name} to a message in a shared channel" and a blank line. If no owner DM is possible the reply is withheld.
- Loop guard: at most `bot_posts_per_hour` bot posts per thread. A multi-part post counts once.
- There is also a cap on automated turns per thread.
- Assist mode truncates the reply to the assist maximum.
- On platforms with no native persona, a first line with the agent's name is added only when the answering agent differs from the previous one in that conversation: `<name>\n<text>`. Telegram uses its own bold prefix under the same rule.
- The typing indicator runs from routing until the reply, for at most 600 s. It is not started when the agent is offline.

### 1.9 Drops
A message that is not routed is counted and audited with one of these reasons:

`channel mode off`, `external bot message`, `work mode requires an owner event`, `assist needs a target`, `triage needs an agent`, `work needs a target`, `mode target unavailable`, `choose a Captain by alias or full address`, `mode project unavailable`, `mode target belongs to another project`, `channel access restricted`, `target access restricted`, `sender rate limit`, `conversation paused`, `project route changed`, `route delivery failed`.

Each (block, space, channel, reason) is audited at most once per 10 minutes. An accepted message whose delivery to the target fails is retried every 60 s for up to 6 h.

### 1.10 Transport health
Object `{last_success, error_since, degraded}`.
- `error_since` is set at the first failure and cleared by any success.
- `degraded` becomes true after 120 s of continuous failure. That raises one owner notice, which the next success clears.

### 1.11 Bot avatar from configuration
- On connect, if `avatar` is set and the resolved file's SHA-256 differs from the last one applied for this bot id, it is uploaded once.
- Status reports `avatar: {file, applied, error}`.
- Failures never stop the connection and are not retried in that connection. Errors are "avatar file not found", or the provider error.
- The step is skipped when the owner has saved an icon in the console (see 10.3).

## 2. MCP tools
### 2.1 `<block>_post` (Discord, Telegram, Matrix, Lark)
| Parameter | Type | Default |
|---|---|---|
| `space` | string | required |
| `channel` | string | required |
| `text` | string | required |
| `thread` | string | `""` |
| `persona` | string | `""` |

Annotations: readOnly false, destructive false, idempotent false, openWorld true.

Result: `{message, channel, root}`. `root` is the given thread, or the first message id of the new post.

Rules:
- The caller needs owner trust and a grant for the space. Without one the error reads "agent X has no grant on ...".
- `channel` must match the platform's id pattern, else "channel must be a <platform> channel or chat id".
- Empty text is refused.
- `persona` is a target slug. When empty, the caller's own name is used.
- A post with `thread` counts towards that thread's turn cap.
- `daily_cap` applies.
- Each post is audited: source is the agent, destination is the block, action `post`, target `<space>/<channel>`.

### 2.2 `<block>_status` (all six)
No parameters. Annotated read-only.

For an owner with no restrictions:

```
{
  platform, connected, missing: [string], setup: {...}, avatar: {file, applied, error},
  spaces: { <label>: {owners: <count>, listen: [...], default_target, project} },
  targets: <count>, refreshed_at, refresh_health: {...},
  modes, dropped, drop_reasons: {<reason>: <count>},
  you: {agent, spaces: [...]}
}
```

For anyone else: `{platform, connected, spaces: {<granted label>: {project}}, modes, you}`.

Additions per platform:
- Discord: `discovered`, `transport_health`, `owner_lookup_health`, and `personas: "missing Manage Webhooks"` while that permission is absent.
- Telegram: `transport_health`. While another receiver holds the bot: `connected: false` and `state: "in_use_elsewhere"`.
- WeChat and iMessage: no `modes` or `you`.

`missing` is an ordered list of plain-language steps. Empty means nothing is left to do.

### 2.3 `<block>_provision` (Discord, Telegram, Matrix, Lark)
No parameters. Not read-only. Owner only ("provisioning is the owner's").
- Discord, Telegram, Matrix: `{missing, setup, link, expires_in_s: 1800, secret: "bot_token", next}`. `link` is a claim link (section 3).
- Lark: `{missing, setup, link: "<base>/connections/lark", next}`, because Lark needs four credentials.

### 2.4 Replying
Discord, Telegram, Matrix and Lark use the generic `reply` tool (specified elsewhere). The equivalent block action takes:
- `ref`: an inbox handle, or `<space>:<channel>[:<root>]` built from `from.space`, `from.channel` and `from.root`
- `text`: string
- `final`: bool, default true

Result: `{message, channel, root}`. The caller may only reply to conversations in its own inbox. A ref naming only a space is refused.

WeChat and iMessage expose `<block>_reply(ref: string, text: string)` with the same annotations as post and the same result shape. A ref not from the caller's inbox fails with an error containing "own inbox". These two have no post or provision tool. The generic `reply` tool works for them too.

## 3. Token provisioning by claim link
### 3.1 Purpose
A bot token never passes through an agent. The agent gets a link, the owner opens it and pastes the token, and the server stores it sealed and reconnects.

### 3.2 Link forms
| Deployment | Link |
|---|---|
| Cloudflare Access sign-in is configured, or `CRABWIRE_KEY_OWNER` is not set | First form: `<public_url>/claims/<block>/<code>`, where code is 24 random bytes, URL-safe base64 |
| `CRABWIRE_KEY_OWNER` is set and Access is not configured | Second form: `<base_url>/claim/<code>`, where code is 43 characters |

Both live 1800 s and work once. In the first form, opening a new link for a block invalidates its earlier open links.

If neither sign-in nor a key can protect a link, provisioning fails with an error beginning "token links need owner sign-in configured".

### 3.3 Submission
First form:
- GET shows a page and POST submits it. Both require the owner's sign-in; a signed-out GET redirects to it. Responses are HTML pages.
- POST fields: `csrf` and `token`.

Second form:
- Browser: form with `csrf` and `token`, plus `owner_key` when the server has no owner sign-in.
- Scripted: `Authorization: Bearer <owner key>` and field `token`. With `Accept: application/json`, errors are `{"error", "message"}`, sent with `Cache-Control: no-store`.

Outcomes:
| Status | Condition | JSON `error` |
|---|---|---|
| 200 | Saved | |
| 400 | Token does not match the platform format ("Use a bot token"), or the online check failed | `claim_input` |
| 401 | Not signed in | `signed_out` |
| 403 | Wrong owner key | `claim_owner_key` |
| 410 | Unknown, used or expired code | `claim_unavailable` |

A rejected value does not consume the link. Surrounding whitespace is stripped from the token.

Storage is AES-GCM with a fresh 12-byte nonce, using a key file in the data directory. The token never appears in logs, status, audit rows or error text. Saving audits `secret_claim` (first form) or `token_claim` (second form).

### 3.4 Token precedence
- With Access configured: the environment variable, then the stored value.
- Without Access: the value saved through a second-form link, then the environment variable, then a value saved through a first-form link. So a new token saved by link replaces one from the environment.
- `setup.token_source` is `"env"` whenever the environment variable is set, else `"stored"` or null.
- Default variable names: `DISCORD_BOT_TOKEN`, `TELEGRAM_BOT_TOKEN`, and for Matrix the block name in upper case plus `_BOT_TOKEN`, so `MATRIX_BOT_TOKEN`. `token_env` overrides.
- `setup.claim_pending` is true while an open link exists.

### 3.5 Rejected tokens
When a provider refuses the current token:
- `missing` gains "Replace the <ENV> credential for <block>." This survives restart and clears when the provider accepts a token.
- A replacement claim link can be sent to the owner. It is tied to the refused credential. If that credential has since been replaced, the link answers 410.
- A refusal of an older token, arriving after a new one was saved, is ignored.

### 3.6 `connect`
`connect(what, project?, choose?)` returns:

```
{ what, complete, guide?, done: [...],
  next: [ {by: "person"|"you", do, link?, optional?, call?: {tool, arguments}, choices?, main?} ],
  modes?, state? }
```

`complete` is true when every remaining step is optional; `state` is then `"connected"`.

For chat blocks the steps come in this order:
1. No token: one person step with the claim link, and nothing after it.
2. A discovered but unassigned chat or server: an approval step for the first candidate. Approval also grants the caller that space.
3. A space without an owner: an approval step naming the most recent DM sender.
4. The remaining `missing` entries.
5. Optional: call `chat_main_set` with `{block, space, chat: "", target: "<chosen target>"}`. For Telegram this appears only once every other step is optional.
6. Optional: an avatar suggestion.

Enabling a block that is not in the configuration needs owner approval. Extra `choose` keys:
| `what` | Keys |
|---|---|
| `matrix` | `homeserver` (required) |
| `lark` | `domain`: `feishu` or `lark`, default `lark` |
| `wechat` | `existing_binding`: bool |
| `imessage` | `handles`: list |

`project` is accepted for matrix, lark, wechat and imessage.

## 4. Discord
### 4.1 Configuration
| Key | Default | Notes |
|---|---|---|
| `spaces.<label>.guild_id` | none | Snowflake `[1-9][0-9]{0,19}`, below 2^64, unique across spaces |
| `application_id` | learned at READY | Needed for an invite URL before first connection |
| `dm_space` | first space | Space that receives DMs |
| `threads` | `true` | Reply in threads |
| `personas` | `true` | Post as the agent through a webhook |
| `message_content` | `true` | Request the Message Content intent |
| `ack_reaction` | eyes emoji (U+1F440) | null disables |

At most one space may omit `guild_id`. It is the "auto" space (4.4).

Token format: 50 to 100 characters in total, three dot-separated parts of `[A-Za-z0-9_-]+`.

### 4.2 Intents
| Intent | Bit |
|---|---|
| GUILDS | 0 |
| GUILD_MESSAGES | 9 |
| DIRECT_MESSAGES | 12 |
| MESSAGE_CONTENT | 15, omitted when `message_content` is false |

### 4.3 Invite URL
`https://discord.com/oauth2/authorize` with `client_id`, `scope=bot`, `permissions`. When exactly one guild is configured and there is no auto space, `guild_id` and `disable_guild_select=true` are added.

Permission bits:
| Bit | Permission | Included |
|---|---|---|
| 10 | View channel | always |
| 11 | Send messages | always |
| 16 | Read message history | always |
| 26 | Change nickname | always |
| 38 | Send in threads | always |
| 35 | Create public threads | `threads` |
| 6 | Add reactions | `ack_reaction` set |
| 29 | Manage webhooks | `personas` |

### 4.4 Owners and the auto space
- Owners are the space's `owner_ids`. If empty, the application's owner is used: the team's `owner_user_id` for a team application, otherwise `owner.id`, from `GET /oauth2/applications/@me`.
- That lookup retries from 1 s, doubling to 60 s. It stops on a 4xx other than 429. A result is discarded if the token changed while it was in flight. Its state is reported as `owner_lookup_health`.
- The auto space binds to a guild only when exactly one joined, unclaimed guild is owned by one of that space's owners. With zero or several candidates it stays unbound.
- If the guild's ownership later moves to someone else, the binding ends.

### 4.5 REST
- Base `https://discord.com/api/v10`.
- `User-Agent` has the form `DiscordBot (<project url>, <version>)`.
- `Authorization: Bot <token>`, except on webhook execution and interaction callbacks, which carry their own token in the path.
- Timeout 20 s.
- Up to 4 attempts. Only 429 is retried. The delay comes from JSON `retry_after`, else the `Retry-After` header, else 1 s. A delay that is non-finite, negative or above 30 s fails at once as a 429.
- Error text: "Discord REST returned HTTP <status>", or "Discord REST request failed" for transport errors. URLs holding a token are never logged.
- 401 on a bot-authenticated call marks the token rejected if it is still the current token. 401 on a webhook call does not.

### 4.6 Gateway connection
Discovery:
1. `GET /gateway/bot` returns `url`. A 401 here is treated as fatal code 4004.
2. The URL is accepted only if all of these hold: scheme `wss`; host matches `gateway(?:-[a-z0-9]+)*\.discord\.gg`; no user info; port absent or 443; no fragment. The same test applies to `resume_gateway_url`.
3. The query is replaced by `v=10&encoding=json`. Redirects are refused. Connect timeout 15 s.

The gateway does not start until this server instance is live (after an update has been promoted).

Handshake:
- HELLO (op 10) must arrive within 15 s with a positive, finite `heartbeat_interval` in milliseconds.
- With no session, send IDENTIFY (op 2): `{token, intents, properties: {os, browser: "crabwire", device: "crabwire"}}`.
- With a session, send RESUME (op 6): `{token, session_id, seq}`, connecting to the validated resume URL.
- READY or RESUMED must follow within 30 s.
- Any send must finish within 10 s.

Heartbeat:
- The first is sent after a random fraction of the interval, then one per interval.
- The payload is the last *received* sequence number, or null.
- If a heartbeat is not acknowledged (op 11) before the next is due, the connection is closed and resumed.
- A server op 1 is answered with an immediate heartbeat.

Dispatch and sequence tracking:
- Two sequence numbers are kept: last received and last processed. RESUME uses the last **processed** one, so an event accepted from the socket but not handled is replayed.
- Dispatches go through a queue of 1024 and are handled one at a time, in order. If the queue is full, the client reconnects and replays from the processed sequence.
- Events with a sequence at or below the last received are ignored.
- Events that are malformed or not relevant still advance the processed sequence.
- If a session has received events but processed none, the client waits up to 15 s for one to finish. After that it drops the session and identifies afresh.
- Non-text frames and invalid JSON are ignored.

Control opcodes:
| Op | Action |
|---|---|
| 7 | Reconnect with no delay, keeping the session |
| 9 with `d` exactly `true` | Wait a random 1 to 5 s, then resume |
| 9 otherwise | Same wait, then identify afresh |

Close codes:
| Code | Action |
|---|---|
| 4004 | Fatal; token rejected |
| 4010, 4011, 4012, 4013, 4014 | Fatal; a specific `missing` step is shown |
| 4007, 4009 | Session discarded; reconnect |
| other | Reconnect and resume |

- Backoff starts at 1 s and doubles to 60 s. The actual delay is random between half and the full value. It resets once a connection has become ready.
- The client closes with code 4000 when it intends to resume, and waits at most 2 s for the close.
- After a fatal code nothing reconnects until a new token is saved or the server restarts.

Handler failure:
- An event whose handling fails is tried 3 times in total, with waits of 0.25 s and 1 s. It is then skipped and the sequence advances.
- The first failure raises an owner notice titled "Discord dispatch failed". It gives only the attempt, "Gateway sequence N" and the Discord message id. Message content is never included.
- The next successful event clears the notice.

Saving a new token stops the gateway, clears every cache tied to the old bot (session, guilds, channels, webhooks, owner lookup) and starts again.

### 4.7 Events used
| Event | Use |
|---|---|
| READY | Bot id; bot name (`global_name`, else `username`); application id; guild ids. Clears caches, starts owner lookup, avatar and command registration |
| GUILD_CREATE, GUILD_UPDATE | Guild name, `owner_id`, channels, active threads |
| GUILD_DELETE | Removes the guild, unless `unavailable` is true (an outage) |
| CHANNEL_ and THREAD_ CREATE, UPDATE, DELETE | Channel cache |
| THREAD_LIST_SYNC | Channel cache |
| MESSAGE_CREATE | Inbound message |
| INTERACTION_CREATE | Slash commands |

### 4.8 Slash commands
Registered once per connection with `POST /applications/{application_id}/commands`, one call each for `use`, `who` and `agents`:

`{type: 1, name, description, integration_types: [0], contexts: [0, 1]}`

`use` also has one option: `{type: 3, name: "agent", required: true, autocomplete: true}`.

Handling:
- Interaction types 2 (command) and 4 (autocomplete) are handled.
- Answers go to `POST /interactions/{id}/{token}/callback`. The interaction token must match `[A-Za-z0-9_.-]{1,512}`.
- Autocomplete answers have type 8 and at most 25 choices. `name` and `value` are cut to 100 characters. A `default` choice is included. A user who may not run commands gets an empty list.
- Command answers have type 4 with `flags: 64` (ephemeral), `allowed_mentions: {parse: []}` and at most 2000 characters.
- A slash command counts as addressed to the bot.

### 4.9 Inbound message normalisation
1. Ids must be valid snowflakes, otherwise the event is ignored.
2. Ignore messages from the bot itself, from webhooks the bot owns, and from this application's own `application_id`.
3. The channel comes from the cache, or `GET /channels/{id}`.
4. For thread channels (types 10, 11, 12), `channel` is the parent id and `thread` is the thread id. The parent must be in the same guild.
5. Channel types 1 and 3 are direct messages and go to `dm_space`. Others go to the space bound to the guild.
6. A mention is `<@id>` or `<@!id>` for the bot in the content, or the bot in the `mentions` array. A leading bot mention is removed once.
7. `reply_to` is taken from `message_reference` only if its type is 0 or absent and it names the same channel.
8. The sender is a bot if `author.bot` is true or `webhook_id` is present.
9. Display name: member nickname, else `global_name`, else `username`.
10. Link: `https://discord.com/channels/<guild id or @me>/<channel or thread>/<message>`.

Lookup errors that may pass (transport errors, 408, 429, 5xx) count as a handler failure and are retried as in 4.6. Others drop the message with a hint.

Placement hints: a message from an unassigned guild, or a DM when no space can take it, causes a DM to the owner explaining what to configure, at most once per hour.

DM senders are remembered (the first 50) and shown in `discovered.dm_users`, so the owner's id can be found.

### 4.10 Acknowledgement and typing
- Acknowledge: `PUT /channels/{thread or channel}/messages/{message}/reactions/{percent-encoded emoji}/@me`. Errors are ignored.
- Typing: `POST /channels/{thread or channel}/typing` every 8 s.
- Open a DM: `POST /users/@me/channels {recipient_id}`; the result's `id` is the channel.

### 4.11 Threads
Applies when `threads` is true and the channel is type 0 (text) or 5 (announcement). A reply to a message in the channel is posted in a public thread started from that message.
1. The thread id equals the root message id. Look it up first; if it exists, use it.
2. On 404, `POST /channels/{channel}/messages/{root}/threads {name}`.
3. If creation fails, look up again, since another process may have created it. If it still does not exist, the error stands.
4. Add the original author: `PUT /channels/{thread}/thread-members/{author}`.

Thread name:
- The first non-blank line of the original message, with user mentions shown as `@name` and channel mentions as `#channel`. Role mentions and the bot's own mention are removed.
- Whitespace is collapsed and the result cut to 100 characters.
- If empty: "Reply to <author>". If the author is unknown: "crabwire".

A thread given to a post must belong to the given channel.

### 4.12 Posting as the bot
- The channel's guild must be bound to the space, otherwise "The Discord channel does not belong to this space".
- `POST /channels/{thread or channel}/messages` with `content` and always `allowed_mentions: {parse: []}`.
- `message_reference: {message_id}` is added to the first chunk only, and only when no thread is used (including DMs).
- Text is split at 2000 UTF-16 code units, never inside a surrogate pair.
- One chunk returns one id; several return the list of ids in order.

### 4.13 Posting as an agent
Used when `personas` is true, the channel is in a guild, an agent persona is known, and there is no message reference.
1. `GET /channels/{parent channel}/webhooks`. Reuse one created by this bot user or application whose token matches `[A-Za-z0-9_-]+`. Otherwise `POST` to the same path with `{name: "crabwire"}`.
2. `POST /webhooks/{id}/{token}?wait=true`, plus `thread_id` for a thread.
3. The body adds `username` and, when available, `avatar_url`.

- `username`: every occurrence of "discord" or "clyde", in any case, is replaced by "crabwire", because Discord refuses them. Limit 80 characters; fallback "crabwire".
- `avatar_url` must be https. A configured or saved file gives `<public_url>/avatars/<file>`, with `?v=<modification time in ns>` for files that can change in place. The default file is `<persona id>.png`.
- A 403 at any step posts the same text as the bot instead. Status then shows `personas: "missing Manage Webhooks"`, and `missing` asks for the invite URL to be opened again. Later posts try the webhook again; a success clears the flag.
- DMs are always posted as the bot.

### 4.14 Bot identity
- Everywhere: `PATCH /users/@me` with `username` and/or `avatar`.
- In one guild: `PATCH /guilds/{guild}/members/@me` with `nick` and/or `avatar`. Reset sends null for both.
- `avatar` is a `data:image/png;base64,` URI. Only the changed fields are sent. These calls are not retried on 429.
- A space-level change on an auto space that is unbound fails with an error containing "Connect a Discord server".

Guild avatar refusal: a 400 or 403 with `code` 50101, or `code` 50035 whose `errors` has `avatar`. If the caller opted in to the fallback, personas are on and the public URL is https, then only the nickname is applied. The bot's own posts in that guild then go through the webhook with that name and icon, except posts that need a message reference. Any other error is returned unchanged.

With `post_every_agent` set for a guild, agents post there under the bot's identity rather than their own.

### 4.15 Status details
`setup`: `{developer_portal_url, invite_url, application_id, bot_user_id, bot_name, token_source, claim_pending, intents: [names], steps: [...]}`.

`discovered`: `{application_owner_ids, guilds: [{id, name, owner_id, space, channels: [{id, name, type}]}], dm_users: [{id, name}]}`. Channels are sorted by name; threads are left out.

`missing` covers these cases:
- No token, or the token was rejected.
- Fatal close codes. For 4014: turn on the Message Content intent in the developer portal.
- Application id unknown.
- "Invite the bot to <label>: <url>".
- "Invite the bot to a server you own for space <label>: <url>".
- "Re-open the invite URL to grant Manage Webhooks: <url>".
- A space has no known owner.

## 5. Telegram
### 5.1 Configuration
| Key | Default | Notes |
|---|---|---|
| `spaces.<label>.chats` | empty | Negative integers, unique across spaces |
| `dm_space` | first space | Space that receives private chats |
| `ack_reaction` | eyes emoji | null disables |
| `persona_prefix` | `true` | Bold agent name on replies |

Token format: `[0-9]{5,16}:[A-Za-z0-9_-]{30,64}`. Chat id format in tools: `^-?[0-9]{1,24}$`. User ids: `[1-9][0-9]{0,23}`.

### 5.2 Bot API calls
- `POST https://api.telegram.org/bot<token>/<method>` with JSON, except the photo upload (multipart).
- Timeout 10 s; 60 s read timeout for `getUpdates`.
- Success needs a 2xx status, `ok: true` and a `result`.
- Error text: "API error <code>". The token is never logged.
- 429 is retried once for retryable calls, after `parameters.retry_after` seconds (default 1). Polling, reactions and identity changes are not retried this way.
- The credential is considered rejected on 401 from any method, or 404 from `getMe`.

### 5.3 Connecting
1. Wait until this instance is live. A malformed token is treated as rejected without a call.
2. `getMe`: id, `username` (`[A-Za-z0-9_]{1,32}`), name, `can_read_all_group_messages`. Privacy mode is on when that last field is false.
3. `getWebhookInfo`: a non-empty `url` means another program receives this bot's messages. Stop with a receiver conflict. crabwire never sets or deletes a webhook.
4. Avatar, if due: `setMyProfilePhoto`, multipart. Field `photo` is `{"type":"static","photo":"attach://p"}`; part `p` is `avatar.jpg`, JPEG quality 92.
5. `setMyCommands` with `use`, `who` and `agents`.
6. Every 60 s, `getChat` for each configured group. A failure adds the step "add the bot to <label> chat <id>". Stored topic names older than 14 days are pruned.

### 5.4 Long polling
- `getUpdates {offset, timeout: 50, allowed_updates: ["message"]}`.
- Updates are handled in `update_id` order. After each one, `offset = update_id + 1` is stored per (block, bot id).
- A stored offset is used for 6 days. After that, polling starts without one.
- An empty result is followed by a 0.1 s pause.
- On failure the wait is the larger of the backoff (1 s doubling to 60 s) and any `retry_after`.
- 401 or 404 clears the known bot identity. A rejected token stops polling until a new one is saved.

### 5.5 Receiver conflict
Another program polling the same bot makes `getUpdates` return 409.
1. On 409, call `getWebhookInfo`. If a webhook is set, stop at once (detail `webhook`).
2. Otherwise record the conflict time. If 3 conflicts lie within the last 10 minutes, stop (detail `polling`).
3. Otherwise wait 36 s and poll again.

Successful polls do not reset the count; conflicts only age out.

Stopping:
- Stores a SHA-256 fingerprint of the token, so a restart with the same token stays stopped.
- Audits `receiver_conflict` with outcome refused.
- Sets status `state: "in_use_elsewhere"`.
- Makes `missing` exactly one entry: "This bot already sends messages to another program. Create a new bot for crabwire in BotFather." If the token came from the environment, " Open a new token link from telegram_provision and save the new token." is appended.

A new token clears the state.

Online check when a token is claimed: call `getWebhookInfo`.
| Result | Outcome |
|---|---|
| No webhook | Accept |
| Webhook set | 400 with the conflict message |
| 401 or 404 | Accept; the connection reports the rejection |
| Other failure | 400 "Try the token link again when Telegram is available." |

### 5.6 Inbound message normalisation
1. Ignore the bot's own messages, chat types other than `private`, `group`, `supergroup`, and private chats whose chat id differs from the sender id.
2. Text is `text`, else `caption`. With neither, the message is not routed.
3. Private chats go to `dm_space`. Groups go to the space that lists them.
4. The last 20 chats seen (private chats and unassigned groups) are kept, newest first, for `setup.seen_chats`.
5. Forum topic names are learned from topic service messages (128 characters at most).
6. Name: first and last name, else username.
7. Link, for supergroups: `https://t.me/c/<chat id without the -100 prefix>/<message id>`.
8. For a topic with id above 1, the channel-mode key is `<chat>:<topic>`; the group's own mode is its fallback.
9. `reply_to` is the replied message's id.
10. A forwarded message (`forward_origin` or `forward_date`) is never a command or a mention.

Addressing in groups:
- `/crabwire ...` always addresses the bot; the prefix is removed.
- `/crabwire@<this bot>` and `/<command>@<this bot>` address it; the handle is removed.
- `/<command>@<another bot>` does not.
- The known commands `use`, `who` and `agents` stay in the text for command handling.
- An entity of type `mention` whose text equals `@<bot username>` (any case), or `text_mention` whose user id is the bot's, addresses it. Offsets and lengths are in UTF-16 units.
- Only a mention at the start is removed from the text.
- `@botname` in the text with no entity is not a mention.

### 5.7 Sending
`sendMessage` with:
| Field | Value |
|---|---|
| `chat_id` | The chat |
| `text` | The chunk |
| `link_preview_options` | `{is_disabled: true}` |
| `reply_parameters` | `{message_id, allow_sending_without_reply}`, when there is a root, on every chunk |
| `message_thread_id` | When the replied message is in a known topic |
| `parse_mode` | `HTML`, only when a persona prefix is used |

- `allow_sending_without_reply` is true normally, and false for assist replies, which must not appear detached.
- Persona prefix: `<b>name</b>` and a newline in the first chunk. The name and body are HTML-escaped (`&`, `<`, `>`, `"`, `'`).
- Escaped text is split so each chunk is at most 4096 characters after escaping, and no entity is cut.
- Plain text is split at 4096.
- Blank chunks are skipped. If nothing remains it is an error.
- A direct chat's id equals the user's id, so no opening call is needed.

Acknowledge: `setMessageReaction {chat_id, message_id, reaction: [{type: "emoji", emoji}]}`. Errors are ignored.

Typing: `sendChatAction {chat_id, action: "typing", message_thread_id?}` every 4.5 s.

Identity: `setMyName` and `setMyProfilePhoto`. These apply to the whole bot; there is no per-chat identity.

### 5.8 Status details
`setup`: `{bot_father_url, bot_url, add_to_group_url, bot: {id, username, name}, privacy_mode, token_source, claim_pending, seen_chats: [{id, title, type}], steps}`. `add_to_group_url` ends in `?startgroup=crabwire`.

`missing`, in order (a receiver conflict replaces them all):
1. "no bot token: open the link from telegram_provision"
2. The token was rejected.
3. "in @BotFather: /setprivacy, choose the bot, Disable, then remove and re-add the bot to the group". Only when a group uses a watch, assist or triage mode and privacy mode is on.
4. "add the bot to <label> chat <id>"
5. "set blocks.telegram.spaces.<label>.owner_ids (DM the bot and look up your id in telegram_status)"

## 6. Matrix
### 6.1 Configuration
- `homeserver` is required and must be https. Plain http is allowed only for `localhost`, `127.0.0.1` and `::1`. User info, whitespace, backslash, `?` and `#` are refused. A path prefix is allowed; a trailing slash is removed.
- `project` and `default_target` may be set on the block and apply to spaces that do not set their own.
- `spaces.<label>.rooms`: room ids matching `![^\s]+`, unique.
- `owner_ids`: `@[^:\s]+:[^/\s]+`.
- With no `spaces`, there is one named `default`.
- A space without `rooms` is a catch-all. An unlisted room goes to the catch-all only if there is exactly one.
- Token format: `[!-~]{1,4096}`.

### 6.2 API
- Base `<homeserver>/_matrix/client/v3/`, `Authorization: Bearer <token>`.
- Timeout 10 s; 40 s read timeout for sync. Redirects are not followed.
- 429 is retried once, after the larger of `Retry-After` (seconds or HTTP date) and `retry_after_ms`; default 1 s.
- Error text: "Matrix API error <status>".

### 6.3 Sync
1. `GET account/whoami` gives the bot's user id. 401 marks the token rejected and stops.
2. `GET sync` with `filter`, `timeout` and, after the first call, `since`.

- The filter asks for no presence and no ephemeral events; account data `m.direct`; state `m.room.member` and `m.room.encryption`; timeline `m.room.message` and `m.room.encrypted` plus those state types. The timeline limit is 0 on the first sync and 50 later.
- `timeout` is 0 on the first sync and 30000 ms later. History before the first sync is not delivered.
- `since` is stored per (block, homeserver, bot user).
- Backoff is 1 s doubling to 60 s.

### 6.4 Rooms
- Invites are accepted (`POST join/{room}`) only when the inviter is an owner of the room's space, or of the one catch-all that matches. 403 and 404 on joining are ignored.
- A room is a DM when the invite was marked direct, or it is in `m.direct`, or it has exactly two joined members and the other is an owner, a command sender or a known user.
- Members come from `GET rooms/{room}/joined_members`, cached until a membership change or a limited timeline.
- Encrypted rooms are never read or written. The owner gets one notice (`m.notice`) in a private DM, which is created if needed with `createRoom {preset: "private_chat", is_direct: true, invite: [owner]}`. The text is "Create the Matrix room with encryption off to use crabwire." It is sent once per room and remembered across restarts.
- Before a send, encryption is checked with `GET rooms/{room}/state/m.room.encryption`; 404 `M_NOT_FOUND` means unencrypted.

### 6.5 Inbound
- Only `m.text` and `m.emote`. Edits (`m.replace`) are ignored.
- Thread: `rel_type: "m.thread"` gives the root event id.
- `m.in_reply_to` is ignored when `is_falling_back` is true.
- A quoted reply fallback at the start of the body is removed.
- Mention: the bot is in `m.mentions.user_ids`, or the text starts with its user id, display name or `@display name` (any case) followed by end, whitespace, `,` or `:`. A leading mention is removed.

### 6.6 Outbound
- `PUT rooms/{room}/send/m.room.message/{txn}` with `{msgtype: "m.text", body}` and `m.relates_to` when needed. The same transaction id is used when a send is retried.
- In a thread: `{rel_type: "m.thread", event_id: <root>, is_falling_back: true, "m.in_reply_to": {event_id}}`. The inner id is the previous chunk, else the replied message, else the root.
- Outside a thread only the first chunk carries a reply relation.
- Chunks are 16000 characters.
- Edit: `m.replace` with `m.new_content`. The fallback body is `* <text>`, or "* Message edited." when the event would exceed 30000 bytes.
- Acknowledge: `m.reaction` with a transaction id derived from the message, so it is not duplicated.
- Typing: `PUT rooms/{room}/typing/{bot} {typing: true, timeout: 30000}` every 25 s.
- A room outside the space is refused: "Choose a Matrix room in this space."

Room ids contain colons, so in a ref of the form `<space>:<room>[:<root>]` the root is recognised by its leading `$`.

`setup`: `{homeserver, bot_user_id, claim_pending}`. `missing` contains "Save the Matrix bot access token." or "Replace the Matrix bot access token."

## 7. Lark and Feishu
### 7.1 Configuration and credentials
- `domain`: `feishu` (`open.feishu.cn`) or `lark` (`open.larksuite.com`), default `lark`.
- `spaces.<label>.chats`: `oc_...` ids. `owner_ids`: `ou_...` ids. `dm_space` as elsewhere. `project` and `default_target` may be set on the block.
- If there is one space and it lists no chats, it takes all groups.

Id formats: application `cli_[A-Za-z0-9]{1,120}`; user `ou_`, chat `oc_`, message `om_` and thread `omt_`, each followed by `[A-Za-z0-9]{1,128}`.

Four credentials are needed: `app_id`, `app_secret`, `verification_token`, `encrypt_key`. Each is 1 to 512 printable characters. They are saved together:

`POST /api/connections/lark/credentials[?block=<name>]`, JSON body with the four fields, owner session and CSRF.
| Status | Meaning |
|---|---|
| 200 `{"ok": true}` | Saved; request verification and bot identity are reset |
| 400 | A value is missing or malformed |
| 404 | No such block |
| 503 | The values could not be sealed |

### 7.2 Event webhook
`POST /lark/<block>/events`

Verification:
- Headers `X-Lark-Request-Timestamp` (1 to 16 digits, within 300 s of now), `X-Lark-Request-Nonce`, `X-Lark-Signature`.
- The signature is the hex SHA-256 of timestamp + nonce + encrypt key + raw body, compared in constant time.
- The body is `{"encrypt": "<base64>"}`. The decoded bytes are a 16-byte IV followed by AES-256-CBC ciphertext with PKCS#7 padding. The key is SHA-256 of the encrypt key.

| Status | Condition |
|---|---|
| 200 `{"challenge": ...}` | `url_verification` with the right token. A signature is not required, but is checked when present |
| 200 | Event accepted, a duplicate, or a type or schema crabwire does not use |
| 400 | Event id missing or not 1 to 128 characters |
| 403 | Bad or missing signature, stale timestamp (checked whenever the header is present), body that is not JSON or does not decrypt, not encrypted, wrong `header.token`, or wrong `app_id` |
| 503 | No credentials saved, or the queue is full |

- Only schema `2.0` with `im.message.receive_v1` is processed. This is checked before `app_id` and the event id, so other event types get 200.
- The last 4096 event ids are remembered.
- The queue holds 256 events. The 200 is sent before processing.

### 7.3 API
- `POST /open-apis/auth/v3/tenant_access_token/internal {app_id, app_secret}`. The token is cached until 300 s before it expires. It is renewed once on 401 or `code` 99991663.
- Rate limits: HTTP 429, or `code` 99991400 or 230020. Up to 3 attempts. The delay is `x-ogw-ratelimit-reset` or `Retry-After` if at most 60 s, else 1 s then 2 s.
- Timeout 10 s.
- `GET /open-apis/bot/v3/info` gives `bot.open_id` and `bot.app_name`.

### 7.4 Inbound
- Only `sender_type` `user`. `chat_type` `p2p` is a DM; `group` is a group.
- `text`, or `post`: the title and the rows' text and link text, joined by newlines, with or without a locale wrapper.
- The bot's own mention placeholder (`@_user_N`) marks a mention and is removed.
- The last 32 chats are kept in `setup.seen_chats` as `{id, type, user_id?}`.
- The link between a message's root and its thread id is kept for 14 days. A quote with no thread id is not a thread.
- The owner's DM chat id is remembered, for relays that must go to the owner privately.

### 7.5 Outbound
- New message: `POST /open-apis/im/v1/messages?receive_id_type=chat_id` with `{receive_id, msg_type: "text", content}`, where `content` is a JSON string `{"text": ...}`.
- Reply: `POST /open-apis/im/v1/messages/{id}/reply` with `reply_in_thread`, true when the message is in a known thread.
- A reply to a message crabwire has not seen is first checked with `GET /open-apis/im/v1/messages/{id}`, to confirm it belongs to the chat.
- Chunks are 4000 characters.
- Edit: `PUT /open-apis/im/v1/messages/{id}`.
- Acknowledge: `POST /open-apis/im/v1/messages/{id}/reactions {reaction_type: {emoji_type: "OK"}}`.

`setup`: `{domain, request_url, credentials_saved, request_verified, bot_name, seen_chats, owner_ids}`. `connect` includes `request_url` until Lark has verified it. A group added through `connect` gets the label `group-<slug>`, slug at most 30 characters.

## 8. WeChat
### 8.1 Model
- One block per server. The keys `spaces`, `owner_ids`, `token_env`, `channel`, `channels` and `chats` are refused.
- There is one space, `owner`. The account that confirms the QR code is the owner. Signing in again must be with the same account; a different one, or a response without an owner id, ends in state `error` and keeps the old binding.
- The session token is stored sealed. If the stored binding cannot be read, a new QR code may not replace it.

### 8.2 API
- `https://ilinkai.weixin.qq.com/ilink/bot/<path>`. After sign-in the returned `baseurl` is used (the default when absent). Every host must be https and be `weixin.qq.com` or a subdomain of it.
- All requests: `iLink-App-Id: bot`, `iLink-App-ClientVersion: 132106`.
- POST adds `AuthorizationType: ilink_bot_token` and `X-WECHAT-UIN`, the base64 of a random unsigned 32-bit number in decimal. Signed-in calls add `Authorization: Bearer <token>`.
- Signed-in bodies include `base_info: {channel_version: "2.4.10", bot_agent: "crabwire/<version>"}`.
- A non-zero `ret` or `errcode` is an error. Code -14, or HTTP 401, means the session ended: the state becomes `reconnect`, polling stops, and this survives a restart.

### 8.3 Sign-in
1. `POST get_bot_qrcode?bot_type=3 {local_token_list: []}` (15 s) returns `qrcode` and `qrcode_img_content`.
2. `GET get_qrcode_status?qrcode=<id>[&verify_code=<pin>]` (35 s), with no POST headers.

| Status | Action |
|---|---|
| `wait` | Poll again |
| `scaned` | State `scanned` |
| `scaned_but_redirect` | State `scanned`; continue on `redirect_host` |
| `need_verifycode`, `confirmed_but_need_verifycode` | State `pin_required`; wait for the PIN |
| `verify_code_blocked`, `expired` | Get a new QR code |
| `confirmed` | Save `bot_token`, `ilink_bot_id`, `ilink_user_id`, `baseurl` |

Limits: 3 QR codes and 480 s in total; 1 s between polls, 3 s while waiting for a PIN; retry backoff up to 30 s. Each new QR code raises `generation` by 1.

### 8.4 Receiving
- `POST getupdates {get_updates_buf}`. The read timeout is 35 s, or the server's `longpolling_timeout_ms` when between 1000 and 120000. The returned buffer is stored and sent next time.
- `POST msg/notifystart` when polling starts and `POST msg/notifystop` when it ends (10 s each).
- Backoff 2 s to 30 s; 1 s pause after an empty result. Polling waits until this instance is live.
- Accepted: `message_type` 1, from the owner, to this bot, not in a group. Text items are joined by newlines.
- A message with only an image (2), voice (3), file (4) or video (5) gets one reply: "Send text to continue in WeChat."
- The message id is `<bot id>/<message id>`. Message ids may exceed 2^63, so treat them as unsigned 64-bit or as strings.

### 8.5 Sending
`POST sendmessage` (15 s; 429 retried once after 1 s):

```
{msg: {from_user_id: "", to_user_id: <owner>, client_id: "crabwire-<hex>", message_type: 2,
       message_state: 2, context_token, item_list: [{type: 1, text_item: {text}}]}}
```
- Each reply needs the `context_token` of the message it answers. Tokens are stored sealed for 24 h, the latest 512. Without one the error is "Reply to a recent message from the WeChat owner". So unprompted posts are not possible.
- Any other recipient is refused with an error containing "connected owner".
- The result's message id is the `client_id`. Chunks are 4096 characters.

### 8.6 Console endpoints
Owner session required; writes also need CSRF. Owner keys sent as Bearer do not work here.
| Request | Result |
|---|---|
| `GET /api/connections/wechat/qr?generation=N` | PNG with `Cache-Control: no-store`; 404 if N is not the current code |
| `POST /api/connections/wechat/login` | `{"ok": true}`; 409 if a sign-in is running |
| `POST /api/connections/wechat/login/pin {pin, generation}` | `{"ok": true}`; 400 unless the body is JSON with exactly those keys, a string and an integer; 409 when the PIN is not `[0-9]{1,12}`, the generation is old, or no PIN is wanted |

`setup`: `{owner_id, transport_health, login: {state, generation, has_qr, can_start}}`. States: `idle`, `waiting`, `scanned`, `pin_required`, `confirmed`, `reconnect`, `refresh_failed`, `error`.

## 9. iMessage
### 9.1 Model
iMessage runs through a paired Mac companion that has the `imessage` capability. The server never talks to Apple.
- Keys: `handles` (0 to 8), `companion` (id or name), `project`, `default_target`. `spaces` is refused.
- One block and one space, `owner`. The configured handles are the owner.
- A handle is a phone number `\+[1-9][0-9]{6,14}` or an email address. Spaces and phone punctuation are removed, a missing `+` is added, and emails are lowercased.
- `PATCH /api/connections/imessage/handles {handles: [...]}` (owner session, CSRF) returns `{handles}` normalised; 400 if any is invalid. It overrides the configuration and persists. A change resets the cursors and restarts watching.

### 9.2 Companion actions
| Action | Arguments | Progress | Result |
|---|---|---|---|
| `status` | `{}` | | `{ready, cursor, accounts?, reason?}` |
| `watch` | `{after, handles, max_s}`, `max_s` 1 to 840 | `{cursor}` or a message | `{cursor}` |
| `send` | `{handle, text}`, text at most 8000 | | `{sent: true}` |

A message is `{rowid, guid, handle, chat_guid, text, date_unix, from_me, service}`.

Server side:
- `watch` is called with `max_s` 840 and a timeout of 870 s, again and again. `send` has a timeout of 35 s.
- While the companion is offline the wait is 5 s doubling to 60 s.
- The cursor is stored per companion and moves past ignored messages. A row at or below the cursor is ignored.
- Messages from handles that are not configured are ignored, even if the companion sends them.

### 9.3 Mac side
- Reads `~/Library/Messages/chat.db` read-only, checking the database and its WAL every 0.5 s, in batches of 256 rows.
- `after: 0` starts at the current newest row, so history is not delivered. The first progress event is always the starting cursor.
- Delivers only one-to-one chats, over iMessage or SMS, with one of the given handles, and with non-blank text. Tapbacks and attachments without text are skipped.
- When the text column is null, text is decoded from the attributed body. When both exist the text column wins.
- Dates count from 978307200 (Unix time); values of 10^12 and above are nanoseconds.
- Messages the owner sends to themselves are delivered with `from_me: true`. Copies of crabwire's own replies are suppressed by comparing SHA-256 of the text for 120 s, up to 2048 entries. This starts before the send completes, because the copy can arrive first.
- Sends with `/usr/bin/osascript` and a fixed script. The handle and text are separate process arguments after `--`, never part of the script. Timeout 30 s.
- If osascript's error ends in `(-1743)`, the error asks for the Automation permission. Any other failure is "Messages could not send the reply." The raw error is not returned.
- If the database cannot be opened, the reason asks for Full Disk Access.

### 9.4 Replies and setup
- `imessage_reply` works only for a conversation in the caller's own inbox, and only to a configured handle ("owner handles" appears in the error otherwise).
- `setup`: `{companion_name, handles, last_message_at}`.
- `missing` says "Start crabwire Companion with the iMessage capability on your Mac." while no suitable companion is online. A permission error from the companion is shown there too.

`connect` steps, in order: pair the companion; grant the capability; give the handles; grant Full Disk Access; then an optional `chat_main_set` call and "Text the Mac from your iPhone to test."

## 10. Console HTTP endpoints
All need the owner's session. Responses carry `Cache-Control: no-store`. Writes need CSRF.

### 10.1 `GET /api/connections/{platform}`
`{platform, block, state, details}`, with state `not_configured`, `connected`, `disconnected` or `in_use_elsewhere`.
| Platform | `details` |
|---|---|
| discord | `{bot_name, invite_url, owner_ids, guilds: [{id, name, space, owner_id, channels: [{id, name, project, listening}]}], avatar}` |
| telegram | `{bot_name, owner_ids, chats: [{id, title, type, space, listen}], avatar, receiver_issue?, receiver_issue_key?, receiver_issue_args?}` |
| matrix | `{homeserver, bot_user_id}` |
| lark, wechat, imessage | The `setup` object |

- `avatar`: `{file, state, url}`, state `applied`, `failed`, `pending` or `not_configured`.
- Telegram `id` is a string. `listen` is `direct`, `listening` or `unlisted`.
- `receiver_issue_key` is `connections.telegram.receiverConflict`, with suffix `Env` when the token came from the environment.

### 10.2 `GET /api/connections/{discord|telegram}/avatar`
The bot's current image, or 404.

### 10.3 `/api/bot-identities/{block}`
- GET reads the saved identities. POST changes one.
- GET and a successful POST return `{block, platform, identity, spaces: [{id, name, identity}]}`. An identity is `{name, icon_url, can_edit_icon, can_edit, permissions_url, overridden}`, plus `post_every_agent` for a space.
- Body: `{space?, name?, icon?, reset?, post_every_agent?}`. Send either `reset: true` or at least one change, not both. `post_every_agent` needs `space`. Violations and unknown spaces give `invalid_identity`.
- Changes are audited as `bot_identity.set` or `bot_identity.reset`.
- `icon` is base64 of a PNG, JPEG or WEBP, at most 2 MiB and 2048 px per side. It is stored as a 512 px PNG.
- Name length: Discord 2 to 32 (1 to 32 for one space), Telegram 1 to 64.

| Error | Status |
|---|---|
| `identity_unavailable` | 404 |
| `invalid_identity`, `invalid_icon` | 400 |
| `missing_permission` | 403 |
| `identity_not_saved` | 502 |

## 11. Edge cases worth testing
Shared
1. The same message delivered twice routes once. If the first attempt raised, the second one routes.
2. Replying to the second chunk of a long bot post reaches the same root and target.
3. The agent name line appears only when the answering agent changes.
4. `/use` from a user who is neither owner nor command sender changes nothing.
5. A private target answering a non-owner in a shared channel goes to the owner's DM, not the channel.
6. A three-chunk reply counts once towards `bot_posts_per_hour`.
7. An untrusted frame marker typed by an external sender cannot close the frame.

Claim links

8. A malformed token gives 400 and leaves the link usable; a second successful use gives 410.
9. A 401 for the old token arriving after a new token was saved does not mark the new one rejected.
10. Without Access, a token saved by link wins over the environment variable; with Access the environment wins. The token does not appear in logs, status, audit or JSON errors.

Discord

11. RESUME uses the processed sequence while the heartbeat uses the received one.
12. Queue overflow reconnects and loses no message.
13. Op 9 with `true` resumes; with `false`, or a truthy non-boolean, it identifies.
14. A missed heartbeat acknowledgement reconnects. A server op 1 gets an immediate heartbeat.
15. A gateway or resume URL on another host, with user info, or on another port is refused.
16. Codes 4004 and 4014 stop reconnecting. Codes 4007 and 4009 start a new session.
17. An event failing three times is skipped, later events still run, and the notice holds no message text.
18. `GUILD_DELETE` with `unavailable: true` keeps the guild and its binding.
19. The auto space binds with one owned guild, stays unbound with two, and unbinds when ownership moves.
20. 429 with `retry_after: 0` is retried up to 4 attempts in all; with 31 it fails at once.
21. A 2000-unit split next to an emoji does not cut the surrogate pair.
22. A webhook 403 posts as the bot in the same place, and a later success clears the status note.
23. A persona named "Discord Clyde" does not reach the webhook under that name.
24. Thread creation racing with another process reuses the existing thread.
25. A thread name from a message that is only a bot mention falls back to "Reply to <author>".
26. Guild avatar refusal with 50101 falls back only when opted in, personas are on and the URL is https.
27. A reply referencing a message in another channel is not treated as a reply.

Telegram

28. Three 409s within 10 minutes stop polling, even with successful polls between them. Three spread over a longer time do not.
29. A webhook found after one 409 stops at once, and crabwire never calls `deleteWebhook`.
30. A restart with the conflicted token stays stopped; a new token starts.
31. The offset is per bot: a new bot does not inherit the old offset. An offset older than 6 days is not used.
32. Mention entities after an emoji are found, because offsets are UTF-16.
33. `/crabwire@OtherBot` and a forwarded `/crabwire` do not address the bot; `@bot` without an entity does not either.
34. An escaped body made of `&` characters splits into chunks of at most 4096 with no broken entity.
35. A reply in a forum topic carries `message_thread_id`, while the root stays the message id.
36. An assist reply to a deleted message fails rather than posting unattached.

Matrix

37. An encrypted room causes one owner notice, not one per restart or message.
38. An invite from someone who is not an owner is not accepted.
39. A ref with a room id containing a port (`!a:host:8448:$root`) parses correctly.
40. Retrying a send reuses the transaction id.
41. An unlisted room with two catch-all spaces is not routed.

Lark

42. A timestamp 301 s old is refused even with a valid signature.
43. An unencrypted event with a valid token is refused.
44. A full queue gives 503, so Lark redelivers; a duplicate event id gives 200 and is processed once.
45. `url_verification` works before any signed event, but not with the wrong token.

WeChat

46. A reply after the 24 h context expiry fails with a clear error and sends nothing.
47. A PIN for an old generation gives 409.
48. A redirect host outside `weixin.qq.com`, or one containing `/`, is refused.
49. Signing in again with another account keeps the old owner and does not start polling.
50. Two media messages each get the text-only hint once; redelivery of the same one does not repeat it.

iMessage

51. crabwire's reply in a self-chat is not delivered back, including when the copy arrives before the send finishes.
52. An inbound message from another person with the same text as a recent reply is still delivered.
53. The first watch delivers no history; a restart resumes from the stored cursor.
54. Text containing quotes, `-e` or `$(...)` is sent unchanged and cannot alter the script.
55. Changing the handles resets the cursor and restarts the watch.

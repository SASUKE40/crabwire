# 34. Companion client: device program, CLI and local capabilities

Functional specification of the program that runs on a user's device, pairs with a crabwire server, and
lets the server run a closed set of local actions. Server-side behaviour is stated only where the
client depends on it. "Must" describes observable behaviour. User-facing prose is described, not
quoted; quoted text is a wire token or something another program matches.

Contents: 1 model, 2 CLI, 3 device state, 4 HTTP contract, 5 connection loop, 6 job execution,
7 health, 8 consent and grants, 9 shared session/wake/reply behaviour, 10 hook command and hook
socket, 11 capabilities, 12 desktop-app drivers, 13 service and macOS app, 14 edge cases.

---

## 1. Model

- The device opens every connection. No inbound port. One SSE stream carries jobs down; ordinary
  POSTs carry results, progress, claims, events and health up.
- A **capability** is a named feature with a version, a title, a list of **actions** (name,
  description, JSON Schema) and optionally a background loop that emits **events**.
- Capabilities are opted into at pairing. Nothing outside the declared actions can run.
- Capability ids (choices of `--cap`): `notify`, `drop`, `mcp`, `hooks`, `herdr`, `rex`, `codex`,
  `opencode`, `dsh`, `ade`, `happy`, `muse`, `acp`, `pi`, `webhook`, `imessage`.
- Auto-enabled on Linux and macOS even without `--cap`:
  - `acp` if any of `agy`, `kiro-cli`, `cline`, `copilot`, `fx` or `gemini` is on `PATH`;
  - `pi` if `pi` or `omp` is on `PATH`.
- Each enabled capability is probed. An unavailable one is left out of the declaration and its reason
  (one short sentence) is printed; the others proceed. Duplicated ids collapse, order preserved. An
  unknown id is an error listing the choices.

## 2. CLI

`crabwire companion <action>`. Failures print `crabwire: <sentence>` on stderr with exit code 1; usage errors
exit 2. Logging of the HTTP library is silenced while running so URLs, headers and keys never print.

### 2.1 `connect URL [options]`

| Option | Meaning |
| --- | --- |
| `--code CODE` | pairing code; otherwise read from a hidden prompt |
| `--name NAME` | device name; default is the hostname |
| `--no-run` | pair and exit |
| `--cap ID` (repeat) | opt in to a capability |
| `--drop-dir PATH` | Drop folder; default `~/crabwire Drop`; `~` expanded, made absolute |
| `--mcp NAME=COMMAND` or `NAME=URL` (repeat) | local MCP server |
| `--no-memory-sync` | keep Claude Code auto-memory files on the device |

Required order, so that nothing is asked for or sent before local validation passes:

1. Validate the URL: `https`, or `http` with host exactly `localhost`, `127.0.0.1` or `::1`. Reject
   userinfo, port 0, any path other than empty or `/`, `?`, `#`, backslash, whitespace, control
   characters. Never echo the bad URL. Store without the trailing slash.
2. Validate the name: trimmed, 1..120 characters, all printable.
3. `--cap mcp` and `--mcp` must be used together, or it is an error. Parse the MCP specs (11.3).
4. Probe capabilities (requested plus auto-enabled). If the user passed at least one `--cap` and
   nothing in the combined set is available, fail with the first reason. Otherwise print each reason
   and go on, even with an empty set. Exception: `imessage` that lacks only Full Disk Access is still
   declared by `--no-run` and by every later `run`, because the permission is given to the background
   app afterwards; the reason is printed all the same.
5. If a pairing already exists, check whether the server revoked it: `GET /companion/hello` with the
   stored key. Only status 401 with JSON body `{"error":"invalid_token"}` counts as revoked; then
   the old state is removed, the disconnected message printed, and pairing continues. Any other
   answer or a network failure keeps the old state and fails, telling the user to disconnect first.
6. Obtain the code; trim; empty is an error.
7. `POST /companion/pair`; validate the reply; save state; print the paired message.
8. Unless `--no-run`, run the companion.

### 2.2 Other actions

- `run`: run the paired companion in the foreground. Unpaired is an error.
- `status`: prints, one per line: running or stopped; the companion id; the deployment URL;
  `Connection <state>` in lower case (`connecting`, `connected`, `reconnecting`, `starting`,
  `offline`); active problem sentences (7), only while running; the title of each available
  capability; the reason for each unavailable one; the bare name of each MCP server (never its
  command or URL). Unpaired: stopped, offline, and a hint to pair; exit 0.
- `disconnect`: `POST /companion/revoke` with `{}`. 200 or 401 both remove local state and print the
  disconnected message. A network failure or other status keeps the state and fails. Unpaired: hint,
  exit 0.
- `service install|uninstall|start|stop|status|logs` (13). `install` and `start` need a pairing. The
  other four must work even when the state file is missing or corrupt.

`crabwire hook ...` is separate (10).

## 3. Device state

### 3.1 Location

`companion.json` in, by precedence: `$CRABWIRE_COMPANION_HOME` (`~` expanded); on Windows
`%APPDATA%\crabwire` (fallback `~\AppData\Roaming\crabwire`); otherwise `~/.config/crabwire`. `XDG_CONFIG_HOME` is
deliberately not consulted for this directory (it is for webhook manifests, ADE manifests and
plugins). Siblings: `companion.lock`, `companion.runtime`, `hooks.sock`, `dsh.sock`; on Windows also
`companion-task.xml` and `companion.log`.

### 3.2 `companion.json`

| Field | Type | Notes |
| --- | --- | --- |
| `url` | string | normalised base URL |
| `companion_id` | string | `^cmp_[0-9a-f]{24}$` |
| `device_key` | string | `^cwd_[A-Za-z0-9_-]{43}$`; secret |
| `enabled_caps` | string[] | exactly the ids the user passed; unknown ids are retained |
| `drop_dir` | string | absolute path |
| `mcp_servers` | string[] | raw `NAME=...` specs; default `[]` |
| `name` | string or null | set only if `--name` was given |
| `memory_sync` | bool | default true |

The id `muse` is filtered out of `enabled_caps` on every load (tests treat it as a legacy id), yet
`muse` is also a current `--cap` choice. As a result the original serves Muse Code only in the process that
did the pairing; a later `run` or the service omits it. The user docs promise it keeps working, so
this looks like a defect: the implementer must choose whether to copy it.
`enabled_caps` contains `mcp` exactly when `mcp_servers` is non-empty, or the file is
invalid.

**Load**: the parent must be a real directory and the file a regular file, neither a symlink nor a
Windows reparse point; open without following links; compare identity before and after open; at most
64 KiB; on POSIX owned by the current user with no group/other bits. Missing means unpaired. Anything
else wrong is an error; it is never treated as unpaired and never overwritten.

**Save**: create the directory 0700 (tighten an existing owned one), write a temp file in it with
mode 0600, publish it atomically without replacing an existing file (hard link on POSIX, exclusive
rename on Windows). If the target exists, fail and ask the user to disconnect first.

**Clear**: reload and delete only if URL, id and key all still match the caller's. A changed name or
other preference does not prevent clearing; a different pairing does.

Keys, MCP commands and MCP URLs must not appear in debug output, status output, service definitions
or error text. There is no OS keychain use; the 0600 file is the store.

### 3.3 Single instance and runtime file

- `companion.lock` (0600, not followed if a link) is held with a non-blocking exclusive lock for the
  whole run. A second runner fails with an already-running error. The parent directory must be private
  and owned. `status` probes the lock without creating the file.
- `companion.runtime` is replaced atomically with
  `{"id":<companion id>,"connection":"Connecting"|"Connected"|"Reconnecting","problems":[<keys>]}`
  and removed on exit. Write failures are ignored. The reader takes at most 4096 bytes and requires
  a matching id. Lock free: offline. Lock held but file unreadable or mismatched: running, `Starting`.

## 4. HTTP contract (client view)

Base path `<url>/companion/`. Headers: `User-Agent: crabwire/<version>` always;
`Authorization: Bearer <device_key>` on everything except pairing. Timeout 15 s plus one second for every
64 KiB of the body, at most 120 s, so that a 10 MiB file can leave over a slow uplink; stream read timeout
75 s. Ignore proxy environment variables. Never follow redirects.

| Request | Body | Notes |
| --- | --- | --- |
| `POST pair` | declaration + `code` | reply `{"companion_id","device_key"}` |
| `POST hello` | declaration + `version`, `protocol:1`, `health_reports:true` | reply `{"ok":true,"protocol":1,"min_protocol":1,"problems":[...]}` |
| `GET hello` | none | only asks whether the key is still valid (2.1): 200, or 401 `invalid_token` |
| `GET events` | none, `Accept: text/event-stream` | SSE |
| `POST results` | see 6 | |
| `POST claims` | `{"job_id","kind","payload":{}}` | reply JSON object |
| `POST emit` | `{"capability","kind","payload":{}}` | reply JSON object, normally `{"ok":true}` |
| `POST health` | `{"problem","failed":bool}` | exactly these two keys |
| `POST update-status` | `{"current","target","outcome"}` | macOS only (13.3) |
| `POST revoke` | `{}` | |

**Declaration**: `name`, `platform` (lower-case OS name: `linux`, `darwin`, `windows`; `unknown` if
empty; 64 max) and `capabilities`, an array of
`{"id","version","title","actions":[{"name","description","schema"}]}`. The default name is the
hostname cut to 120 characters, or `Companion`. Server limits the client must respect: 32
capabilities, 32 actions each, ids and action names `^[a-z][a-z0-9_-]{0,31}$`, `version` 32,
`title` 80, `description` 240 characters, all printable.

**Pairing**: codes are 10 symbols from `ABCDEFGHJKLMNPQRSTUVWXYZ23456789` shown as `XXXXX-XXXXX`,
single use, valid 600 s; the server ignores case and punctuation. Status 400/401/403/404/410 means
"check URL and code"; any other failure or a malformed reply means "check the connection". Validate id and
key formats before storing. Never print the server's error body.

**Emit** size limits: payload 16 KiB; for kind `memory.sync` 128 KiB, and then the request must carry
the query `?kind=memory.sync` so the server allows the larger body. A claim is accepted only while its
job is outstanding.

**401 anywhere on an authenticated call** (hello, events, results, claims, emit, health) means revoked:
cancel all work, clear state if it still holds this pairing, print the disconnected message, exit 0.

## 5. Connection loop

One cycle:

1. `POST hello`.
   - 401: revoked.
   - 403: stop; tell the user to disconnect and pair again to add capabilities. State is kept.
     Foreground exit 1; in the background print it and exit 0 so the service manager does not loop.
   - If status is 2xx or 426 and the JSON has an integer `min_protocol` greater than 1: print an
     update-required sentence on stderr once and end normally, keeping state.
   - Other non-2xx or transport error: go to step 5.
2. `GET events`. Must be 2xx with media type exactly `text/event-stream` (parameters ignored);
   otherwise treat as a transport error.
3. Mark `Connected`, forget which sessions were already reported (so all are reported again), start
   every capability's background loop, and if hello returned a `problems` list seed and start health
   sync (7). An old server returning no list gets no health posts.
4. Read events. SSE parsing: lines; `field:value` with one optional leading space removed; `data`
   lines joined with newline; dispatch on a blank line only if an event name was set.
   - `ping`: `{}`. Sent once immediately and then every 15 s.
   - `job`: `{"job_id","capability","action","args"}`; `job_id` matches `^cj_[0-9a-f]{32}$`, `args`
     is an object. Malformed jobs are ignored.
   - `revoked`: as 401. Unknown events are ignored.
5. On end or error: cancel capability loops and unfinished jobs, mark `Reconnecting`, wait, repeat.

Backoff: base starts at 1 s; wait = clamp(base × uniform(0.8, 1.2), 1, 60); base then doubles to at
most 60. Base resets to 1 only on receiving a job, or a ping that is not the first of the stream. A
server that accepts streams and drops them right after the first ping therefore still backs off.

Result posts already in flight live outside the cycle: they survive a dropped stream and keep
retrying. Revocation cancels them.

Background loop failures: any failure other than revocation reports `capability_loop` and restarts the loop after 1,
2, 4 ... 60 s; the delay resets to 1 if the loop had run for at least 30 s. A loop that returns
normally is finished until the next connection.

Capabilities that watch a local program apply their own inner reconnect as well: any return or error
from the watcher marks `capability_loop` failed, waits 1, 2, 4 ... 30 s (reset after 30 s of
running) and retries; revocation passes through. `rex` retries without marking the problem.

## 6. Job execution

- At most 4 jobs execute at once; more wait. A job id is executed at most once per process: remember
  the latest 1024 ids and ignore repeats, across reconnects too.
- Capability or action not in the local registry: result is an error saying it is unavailable.
- Arguments are validated by each action itself; the schema is not trusted as the enforcement.
- Success body: `{"job_id","ok":true,"result":{...}}`; must be finite JSON (no NaN/Infinity).
- Failure body: `{"job_id","ok":false,"error":"<sentence>"}`. Expected failures carry their fixed
  sentence. Anything unexpected yields one generic sentence with no detail. The server shows the
  sentence only if it is printable and 1..200 characters.
- Result post attempts: immediately, then after 0.25, 1, 3 and 10 s. Retry on transport errors, 5xx,
  408, 429. Any other 4xx (for example 404 for an expired job) ends quietly. All five failing raises
  `result_post`; the next successful post clears it. The body must be identical in every attempt:
  the server keeps a receipt and answers 409 to a different one.
- Progress: `{"job_id","progress":{...}}`, sent once. Failure raises `progress_post` and is ignored by
  the job, except for the iMessage watch, which then fails. A later success clears it.
- Claim: lets a running job ask the server for a secret or an approval. Kinds: `ade-settings`,
  `herdr-settings`, `muse_code.api_key`. Always sent with an empty payload. Failure is an action error.
- Results over 1 MiB (compact UTF-8 JSON) are refused by the server except for `drop.get`.

## 7. Health problems

| Key | Raised when | Posted |
| --- | --- | --- |
| `capability_loop` | a background loop stopped | yes |
| `hook_queue` | the hook socket queue or connection limit was reached | yes |
| `progress_post` | a progress post failed | yes |
| `reply_retry` | a reply could not be confirmed | yes |
| `result_post` | a job result could not be delivered | yes |
| `local_prompt`, `local_reply` | raised by the server itself | never by client |

- `capability_loop` is tracked per capability; it clears when no capability is failing.
- Post each transition once: `failed:true` on first failure, `failed:false` on recovery. The `problems`
  list from hello counts as already reported, so a recovery seen after a restart is still posted.
- `hook_queue` and `reply_retry` come from the capabilities. Compare them with the capabilities' current health at
  the start of every connection, so that a problem solved while disconnected, or gone with a restart, is cleared.
- A transport or HTTP failure while posting waits 5 s and retries.
- Current keys are mirrored to the runtime file. `status` prints a sentence for each known key and
  ignores others.
- Implementation note: the reference also raises two internal keys for Muse and app-driver turns. The
  server rejects unknown keys with 400, which stalls the queue. Keep any such key local.

## 8. Consent and grants

1. **Device owner**: `--cap`, `--mcp`, `--drop-dir`, `--no-memory-sync`. To change them, disconnect and
   pair again.
2. **Server grant**: all capabilities declared at pairing are granted. Ids first seen in a later hello
   (for example an auto-enabled `acp`) are pending until the owner grants them on the server.
   Until then the server sends no jobs for them and answers their events with 403. The client keeps
   running; the refused event is an ordinary emit failure.
3. **App approvals**: held by the server and read through claims. Herdr reply capture and the direct
   APIs of cmux, Paseo and Agent of Empires are used only when the claim says so.
4. **The agent's own approvals**: the client never answers a permission prompt in the user's favour. It
   refuses to prompt a blocked session, cancels ACP permission requests, and starts CLIs in their asking or
   untrusted mode.
5. **Revocation** is immediate from either side.

## 9. Shared behaviour of session capabilities

`hooks`, `herdr`, `rex`, `codex`, `opencode`, `dsh`, `ade`, `happy`, `muse`, `acp` and `pi` deal in
**sessions** of local agents.

### 9.1 `<cap>.session` event

```json
{"harness":"codex","session":"...","agent":"codex","name":"","dir":"repo","state":"idle","detail":"","reader":true}
```

- `state`: `working`, `blocked`, `idle`, `done`, `ended`, `unknown`; anything else becomes `unknown`.
- `session`: `^[A-Za-z0-9_-][A-Za-z0-9_.-]{0,159}$`, or a Herdr pane id
  `^w[0-9A-HJKMNP-TV-Z]{1,16}:p[0-9A-HJKMNP-TV-Z]{1,16}$`.
- Truncation: `name` 64, `agent` 32, `dir` 64, `detail` 120 characters.
- `dir` is only the last path component. Full paths never leave the device. Drop it if it is `.` or
  `..`, contains `:`, or is not printable.
- `reader` is omitted unless known.
- Emission is deduplicated per (cap, harness, session): an identical payload is resent only after 6
  hours; a change that leaves `state` unchanged is dropped within 1 s of the last emission. Record an
  emission only after the server accepted it, so failures are retried at the next observation.
- When a session disappears, emit its last payload with state `ended`.

### 9.2 `list` and `prompt`

- `list`: no arguments; result `{"sessions":[<payload>...]}`. Not offered by `hooks`.
- `prompt`: exactly `session`, `text`, `conversation`, `agent`, all strings; `hooks` and `ade` add
  `harness`; `acp` and `pi` add `root`. Session, conversation and agent must be non-blank and
  printable. Text is at most 60 000 characters and may contain no control or surrogate characters except
  newline, tab, carriage return. Herdr also refuses tab and carriage return; Rex refuses carriage return.
- Result is `{"delivered":true}` or `{"queued":true}`; `hooks` returns `{}`.
- The server waits 10 s for a wake (25 s for `acp` and `pi`) and 5 s for a `list`, so confirm
  acceptance fast and finish the turn in the background.

### 9.3 Wakes and replies

- A delivered prompt registers a **wake** under one or more keys: session, conversation, agent, expiry
  30 minutes. A key maps to one wake; registering again replaces it. Consuming a wake removes all its keys.
- When the final answer is known, emit `<cap>.reply`
  `{"session","conversation","agent","text"}` and consume the wake. One answer per wake.
- Blank answers are not sent. Text is cut to 12 000 characters and further so that its JSON-escaped
  UTF-8 form (without quotes) is at most 12 000 bytes, always on a character boundary. Lone surrogates
  are replaced.
- If the emit fails on the way or gets 408, 429 or 5xx, keep the wake and retry in the background after 1, 2,
  4 ... 60 s until the wake expires or is replaced; then drop it and raise `reply_retry`. Success clears the problem.
- Any other 4xx is final: consume the wake at once, without a problem. The usual case is a 404 because the agent
  already answered with the reply tool, or because the server passed on an answer it had stored after a 503.
  While a reply is being sent, no second reply for that wake may start.
- Wakes live only in memory. After a restart an answer is not relayed.

## 10. Hook command and hook socket

### 10.1 `crabwire hook`

- `crabwire hook <name>`: read one JSON event from stdin and forward it. `<name>` is `claude-code`, `codex`, or any
  agent name `^[a-z0-9][a-z0-9-]{0,39}$` using the neutral format.
- `crabwire hook antigravity <SessionStart|PreInvocation|Stop>`
- `crabwire hook <name> --wakes <session>`: stay open and print wake lines.
- `crabwire hook amp|antigravity|openclaw --install-plugin`
- `-h`/`--help`: usage on stdout.

The forwarding forms run inside other tools' hooks, so they are **silent and exit 0 in every case**:
companion absent, bad JSON, bad UTF-8, wrong arguments, socket error, interrupt. They must be quick
to start (skip general CLI set-up). Supported on Linux and macOS only.

stdin: at most 1 MiB (one byte more is ignored entirely). Return as soon as the buffered bytes, right-trimmed,
end in `}` and parse as JSON, without waiting for EOF, since some tools leave the pipe open. Give up after 2 s
without new bytes. Must be an object.

Before connecting check that the state directory is a real directory owned by the user with mode
exactly 0700 and `hooks.sock` a socket owned by the user with mode exactly 0600. The 0.5 s budget
covers connecting and writing. Write one JSON line (no reply is read).

### 10.2 Events accepted

Native events (stdin fields `session_id`, `hook_event_name`, `cwd`, `notification_type`,
`last_assistant_message`):

| Agent | idle | working | blocked | done | ended |
| --- | --- | --- | --- | --- | --- |
| `claude-code` | `SessionStart`, `StopFailure` | `UserPromptSubmit`, `PreToolUse` | `PermissionRequest` | `Stop` | `SessionEnd` |
| `codex` | `SessionStart`, `Interrupt` | `UserPromptSubmit`, `PreToolUse` | `PermissionRequest` | `Stop` | `SessionEnd` |
| `antigravity` | `SessionStart` | `PreInvocation` | | `Stop` | |

`claude-code` `Notification` maps by type: `permission_prompt`, `elicitation_dialog`,
`agent_needs_input` to blocked; `idle_prompt` to idle; other types are dropped. `claude-code`
`PostToolUse` is only for memory (10.5). Everything else is dropped. Native session ids match
`^[A-Za-z0-9_.:-]{1,128}$`.

Antigravity: the event comes from the command line, the session from `conversationId`, the folder from
the first of `workspacePaths`. `Stop` counts only if `fullyIdle` is true. Its final text is not
in the documented hook input, so normally only the state is reported.

Neutral format for any other tool (recognised by the presence of both `event` and `session`):
`{"event":"start|working|blocked|idle|done|ended","session":"...","name":"","dir":"","text":"","conversation":""}`.
`start` means idle. `text` and `conversation` count only with `done`. Session follows 9.1. Extra fields
are ignored.

### 10.3 Wire format on `hooks.sock`

One line, LF terminated. Event:

```json
{"harness":"codex","session_id":"abc","hook_event_name":"Stop","dir":"work","name":"","notification_type":"",
 "ade":"orca","pane_id":"w1:p2","rex_block":"<uuid>","text":"final answer","conversation":"h_..."}
```

- Optional fields are omitted when empty. Only listed fields may be sent: prompts, tool input,
  transcript paths, API error details and full paths are discarded in the hook process.
- `dir` and `name` are last path components, 64 characters, printable.
- `pane_id` comes from `HERDR_PANE_ID`, `rex_block` from `REX_BLOCK` with an optional `block:` prefix
  removed and a lower-case UUID required. Never taken from stdin.
- `ade` from the environment, first match: `conductor` (`CONDUCTOR_WORKSPACE_NAME`,
  `CONDUCTOR_WORKSPACE_PATH`); `paseo` (label `PASEO_WORKTREE_PATH`; also `PASEO_WORKSPACE_ID`,
  `PASEO_TERMINAL_ID`, `PASEO_AGENT_ID`); `orca` (labels `ORCA_WORKSPACE_NAME`, `ORCA_WORKTREE_PATH`; also
  `ORCA_PANE_KEY`, `ORCA_TERMINAL_HANDLE`, `ORCA_WORKTREE_ID`). The label becomes `name`; without one use the
  event's name, then the folder.
- `text` is the final answer for `Stop` or neutral `done`, cut as in 9.3.
- The receiver validates everything again; do not trust the sender.

Subscription: `{"harness":"amp","wakes":"<session>"}` and the connection stays open. The companion
writes `{"text","conversation"}` lines. The subscribing process copies bytes to stdout and exits when
the companion closes or its own parent process goes away (checked about once a second).

### 10.4 Receiver (the `hooks` capability)

- Creates the directory 0700 (refusing symlinks and other owners), takes an exclusive non-blocking
  lock on the directory, replaces a stale socket only if it is a socket owned by the user, binds
  `hooks.sock` 0600, unlinks on exit. A regular file at that path is an error and left untouched.
- Limits: 64 non-subscription connections, 64 queued events, 32 subscriptions, one per (agent,
  session). Events are at most 64 KiB, memory events 128 KiB. First line must arrive in 0.5 s. Exceeding
  the queue or connection limit raises `hook_queue`; the next queued event clears it.
- The queue keeps filling while the companion is not connected and is worked off after the reconnect, so a final
  answer is not lost. When it is full, the end of a turn replaces the oldest event that only reports a state.
- Each event produces a `hooks.session` report with harness = agent = the hook name. `detail` is
  `ade: <name>` when known; `StopFailure` adds "API error". `reader:true` is included when the
  session has a subscription; opening or closing one on an already reported session re-emits the
  report with the new `reader` value.
- Action `prompt` (args of 9.2 plus `harness`): needs an open subscription for that (harness, session),
  no pending wake, and a last state other than blocked. Registers the wake, writes the line (0.5 s limit),
  returns `{}`. A failed write withdraws the wake and closes the stream.
- Reply matching:
  - A wake sent through a subscription is answered by a `done` with text whose `conversation` is
    absent or equal. A `done` with the matching conversation and no text consumes the wake silently. A
    different or empty conversation is an unrelated turn and leaves the wake alone.
  - Otherwise a final text without a `conversation` field may answer a wake registered by another
    capability: same agent and session, or the pane (`herdr:<pane>`), or the Rex block. The
    wake's agent must equal the hook's agent.
  - The event must have been received at or after the wake was registered.
- Agent names used here match the server's: a pane wake for `claude-code` is answered by
  `crabwire hook claude-code`.

### 10.5 Claude Code auto-memory sync

On `PostToolUse` with `tool_name` `Write`, `Edit` or `MultiEdit`, if the edited file is an auto-memory
file and memory sync is on, the hook sends `"memory":{"path","content","kind":"auto-memory"}`.

- File name: printable, ends `.md`, longer than 3 characters, not starting with a dot, and not
  (any case) `memory.md`, `claude.md`, `claude.local.md`, `agents.md`. Check before and after resolving links.
- Location: `<config>/projects/<project>/memory/<file>` where `<config>` is `CLAUDE_CONFIG_DIR` or
  `~/.claude`; or directly inside the absolute directory in `autoMemoryDirectory` of that config's
  `settings.json` (read limit 64 KiB).
- `path` is `<project>/<file>` or `<directory name>/<file>`; at most 512 characters, one slash, no
  backslash. The absolute path is never sent.
- Walk directories without following links; require a regular file owned by the user, at most 20 000
  characters of UTF-8.

The companion emits `memory.sync` with
`{"source":"claude-code-auto-memory","dir":"<folder>","items":[{"source_key","title","body","tags"}]}`,
one item. Leading `---` front matter is stripped; `name`, `description` and `type` are read from it
as simple `key: value` lines with one layer of matching quotes removed. Title: `name`, else
`description`, else the first Markdown heading, else the file stem; 200 characters. `tags` is
`[type]` or `[]`. Unterminated front matter is ordinary body. A failed emit is dropped.

### 10.6 Hooks and plugins installed into local tools

| Tool | What is installed | Events | Notes |
| --- | --- | --- | --- |
| Claude Code | hook entries merged into `~/.claude/settings.json` (also shipped in the channel plugin) | `SessionStart`, `UserPromptSubmit`, `PreToolUse`, `PostToolUse` (matcher `Write\|Edit\|MultiEdit`, async), `PermissionRequest`, `Notification` (matcher with the four types above), `Stop`, `StopFailure`, `SessionEnd` | 1 s timeout each |
| Codex | entries merged into `~/.codex/hooks.json` or the custom Codex folder | the codex row of 10.2 | 1 s timeout |
| Antigravity CLI | plugin named `crabwire` | `SessionStart`, `PreInvocation`, `Stop` | must print `{}` on stdout |
| Amp | one TypeScript plugin file | see below | |
| OpenClaw | channel plugin | not a companion feature; it follows the server's inbox itself | |

Each hook entry is a shell command that first tests that `hooks.sock` exists in
`${CRABWIRE_COMPANION_HOME:-$HOME/.config/crabwire}`, then runs `crabwire hook ...`, and always exits 0.
Claude and Codex files are merged by the user; the CLI does not edit them.

`--install-plugin`:

- `amp`: write `crabwire.ts` atomically to `$XDG_CONFIG_HOME/amp/plugins/` (absolute values only, else
  `~/.config`), replacing an older version and leaving no temp files. Print the path.
- `antigravity`, `openclaw`: copy the packaged plugin to `<config>/crabwire/plugins/<name>`, replacing the old copy,
  then run `agy plugin install <dir>`; or `npm ci --omit=dev --prefix <dir>` followed by
  `openclaw plugins install --link --force --accept-capabilities <dir>`. A missing program or non-zero
  exit fails with a non-zero status and asks the user to rerun.

Amp plugin behaviour: find an executable `crabwire` on `PATH`, else do nothing. Per thread keep one
`crabwire hook amp --wakes <thread>` child. Report `start` on session start, `working` on agent start, `done` with
the text of the last assistant message on success, `idle` on failure (`done` without text if the
turn came from a wake), and `ended` after 30 minutes idle or on dispose. When a wake arrives and the
thread is idle, append it as a user message; if a turn is running, hold one wake and continue
with it when the turn ends. Report `conversation` with the wake's id for a wake turn and as an
empty string for the user's own turn, so ordinary turns never answer a wake. Each report child is
limited to 950 ms.

## 11. Capabilities

Versions are `"1"` except `codex`, which is `"1.0.0"`. All local HTTP and WebSocket clients ignore proxy
settings and refuse redirects. All child processes discard stderr unless stated.

### 11.1 `notify` (Notifications)

`show {title: string<=80, body: string<=500}`, both required, no NUL. Result `{"shown":true}`.

- macOS `/usr/bin/osascript`; Linux `notify-send`; Windows
  `%SystemRoot%\System32\WindowsPowerShell\v1.0\powershell.exe` showing a WinRT toast.
- User text must be passed as data: separate arguments after `--` on macOS and Linux, JSON on stdin on
  Windows. It is never part of a script.
- 10 s timeout, then kill. Unavailable if the program is missing; on Linux the reason names the
  `libnotify-bin` package.

### 11.2 `drop` (Drop folder)

| Action | Args | Result |
| --- | --- | --- |
| `list` | none | `{"files":[{"name","size"}]}` sorted by name |
| `get` | `name` | `{"name","content_b64"}` |
| `put` | `name`, `content_b64` | `{"name": <name actually used>}` |

- 10 MiB per file; the encoded string at most 4*ceil(10 MiB / 3) characters; strict standard base64.
- Names: 1..255 characters and at most 255 UTF-8 bytes; only letters, marks, numbers and
  ``space _ - . ( ) + [ ] @ , ' & # !``; no `..`; no trailing space or dot; stem not a Windows device
  name (`CON`, `PRN`, `AUX`, `NUL`, `CONIN$`, `CONOUT$`, `COM1`-`COM9`, `LPT1`-`LPT9` and superscript
  1-3 forms); not starting `.crabwire-drop-`; not containing crabwire framing markers (`crabwire-untrusted`, or `[`
  optional spaces `crabwire` as a word, any case).
- The folder is created 0700 on first use, not when probing. It must be a real directory, not a link.
- Only regular files with one hard link are listed or read. Links, hard links, folders and files with
  unacceptable names are not listed. Work relative to an open directory handle and recheck identity after open.
- `put` never overwrites: `a.png`, `a (2).png`, ... up to 10 000. Write a private temp file, then
  publish with an exclusive link or rename. Concurrent puts get distinct names.

### 11.3 `mcp` (Local MCP)

Specs: name `^[A-Za-z0-9][A-Za-z0-9_-]{0,47}$`, unique, up to 16 servers, 32 KiB in total as JSON. Target is
either a command split with POSIX shell quoting (never run through a shell) or an `http` URL whose
host is literally `localhost`, `127.0.0.1` or `::1` (not `127.0.0.2`, `127.1`, or mapped IPv6), without
userinfo, fragment, backslash or port 0. Invalid input gives one fixed error that never echoes it.

| Action | Args | Result |
| --- | --- | --- |
| `servers` | none | `{"servers":[{"name","kind":"stdio"\|"http","online":bool}]}` |
| `tools` | `server` | `{"tools":[{"name","description","inputSchema"}]}` |
| `call` | `server`, `tool`, `arguments` (object) | `{"content":[...],"isError":false,"structuredContent"?}` |

- Connections open lazily on first `tools` or `call`, are reused, and are serialised per server. All
  close when the event stream drops.
- A crash or timeout fails that call and is **never replayed**; the next call starts a new connection.
- 110 s per call including connecting. `servers` probes HTTP servers for up to 3 s; for stdio it only reports
  whether one is already connected.
- `tools` follows pagination, at most 100 cursors, no repeats. Results are limited to 1 MiB.
- HTTP: `localhost` tries `127.0.0.1` and then `::1`; other origins are refused; connect timeout 5 s, no
  read timeout; closing DELETE limited to 2 s. A non-2xx POST reports only the status number.
- Tool errors: pass on the message only if it is at most 160 characters, consists of plain words and simple
  punctuation, and has no credential-like word (authorization, bearer, credential, key, password, secret,
  token, with plurals). Otherwise a fixed sentence.
- On Windows only `.exe` and `.com` commands are allowed.

### 11.4 `hooks` (Local agent hooks)

Section 10.4. Linux and macOS only. Sole action `prompt`.

### 11.5 `herdr` (Herdr)

Socket: `HERDR_SOCKET_PATH`; else `~/.config/herdr/herdr.sock`; with `HERDR_SESSION` other than `default`,
`~/.config/herdr/sessions/<name>/herdr.sock` (name `[A-Za-z0-9._-]{1,64}`, not `.` or `..`). Available on POSIX if the
variable is set, the socket exists, or `herdr` is on `PATH`.

Protocol: one request per connection. Send `{"id":"crabwire","method","params"}` + LF; receive one line
`{"id":"crabwire","result":{"type":...}}` or `{"error":{"code"}}`. Lines up to 1 MiB, 5 s per exchange. Error codes `agent_blocked`,
`agent_not_running`, `agent_not_found` get their own sentences.

| Method | Params | Result type |
| --- | --- | --- |
| `agent.list` | `{}` | `agent_list`, rows in `agents`: `pane_id`, `agent`, `name`, `foreground_cwd`, `cwd`, `agent_status` |
| `agent.prompt` | `{"target","text"}` | `agent_prompted`, `agent.pane_id` must equal the target |
| `events.subscribe` | `{"subscriptions":[{"type","pane_id"?}]}` | `subscription_started`, then event lines `{"event","data"}` |
| `pane.read` | `{"pane_id","source":"recent_unwrapped","lines":200,"format":"text","strip_ansi":true}` | `pane_read`, text in `read.text` |

- Watch: subscribe to `pane.agent_detected`, `pane.exited` and `pane.agent_status_changed` for each known pane;
  relist on any event and at least every 5 s; resubscribe when the set of panes changes. A pane that disappears
  is `ended` and its wake dropped. `agent_status` uses the state words of 9.1 (not `ended`).
- `prompt`: claim `herdr-settings`.
  - `{"approved":true}`: append marker instructions to the text (12.2), subscribe to the pane, prompt it,
    acknowledge the job, and on each `done` or `idle` status read the screen until the marked answer
    appears; emit it as the reply. Give up on pane exit or wake expiry.
  - Otherwise: send the plain text and register the wake for a status hook to answer.
- One prompt per pane at a time. While an approved turn is outstanding, another prompt to that pane is refused.

### 11.6 `rex` (Rex)

Program `rex` from `REX_BIN_DIR`, then `PATH`. Available if `version --json` exits 0 with integer
`api_revision` >= 24; an older one gives an "update Rex" reason. `CRABWIRE_REX_HOSTS` is a comma-separated list of extra
host labels (`[A-Za-z0-9][A-Za-z0-9._-]{0,63}`); a bad label makes the capability unavailable.

Every call: `rex --autostart=false --color=never --timeout=5s [--server=<host>] ...`, 10 s hard limit, 1 MiB
output. Exit 3 means the pane or session is closed, 4 the server unreachable.

- List per host: `ls --json` (`sessions[].session_id` = `session:<uuid>`, `label`);
  `block ls --session=<id> --json` (`blocks[]`; keep `creator_name` `com.superlogical.terminal` and `block_id`
  `block:<uuid>`); `block call --block=<block> process` for the foreground process, at most 4 in parallel. A failed process
  query leaves the agent empty.
- Session id is the UUID; name is session label + space + block label; dir from the process `cwd`; state always
  `unknown`; detail `host <label>` for remote hosts.
- Agent detection: compare the process name, argv0 and, for `node`, `bun`, `deno`, `python`, `python3`, the script path
  components, against `claude codex gemini opencode amp goose qwen kiro kiro-cli cline dsh antigravity agy`,
  exactly or as `<agent>-...`, ignoring a leading dash and case. `agy` is antigravity, `kiro-cli` is kiro. Otherwise report the bare
  process name.
- Poll every 10 s. If one host fails, keep its previously known panes; if all fail, that is an error.
- `prompt`: `api call block.event -` with stdin
  `{"session_id","block_id","event":{"type":"paste","payload":{"text"}}}`; wait 0.3 s; `send --block=<block>` with a carriage return on
  stdin. The reply comes only through a status hook that carries the block id.

### 11.7 `codex` (Codex app server)

Unix socket: `CRABWIRE_CODEX_SOCKET`, else `$CODEX_HOME/app-server-control/app-server-control.sock`, else the same under `~/.codex`.
Available on POSIX if the variable is set, the socket exists, or `codex` is on `PATH`.

WebSocket over that socket, path `/rpc`, heartbeat 15 s. JSON-RPC-like messages without a `jsonrpc` field; 5 s
per call. Start with `initialize` (`clientInfo` name `crabwire`, title `crabwire`, version) then notification
`initialized`. Requests from the server are ignored, never answered, so approvals stay with the user.

- Sessions: `thread/loaded/list` (paged by `nextCursor`, 32 pages max), then `thread/read`
  `{"threadId","includeTurns":false}`. Status `active` is working, or blocked if `activeFlags` contains
  `waitingOnApproval` or `waitingOnUserInput`; `idle`; `notLoaded` is ended. Refresh every 5 s and on
  `thread/status/changed` and `thread/closed`. An unreadable thread keeps its last known report.
- Prompt: thread must be loaded and not blocked, with no pending wake. Input is
  `[{"type":"text","text","text_elements":[]}]`.
  - idle: `turn/start`, remember `turn.id`.
  - working: `thread/turns/list` `{"limit":1,"itemsView":"notLoaded"}` must show a turn `inProgress`; then
    `turn/steer` with `expectedTurnId`; the returned `turnId` must match.
- Answer: from `item/completed` of that turn, items of type `agentMessage` with phase null or `final_answer`; `final_answer`
  wins over null, later wins over earlier. Sent on `turn/completed` with status `completed`. If no text was seen,
  read history: `thread/items/list` `{"turnId","limit":16,"sortDirection":"desc"}` up to 8 pages. Threads with `historyMode`
  `legacy` use `thread/turns/list` with `"itemsView":"full"` from the turn's `backwardsCursor` instead. Wait 5 s before accepting an
  empty answer. `failed` and `interrupted` drop the wake. A reconnect resumes watching through the 5 s reconciliation.

### 11.8 `opencode` (OpenCode)

`CRABWIRE_OPENCODE_URL` required: `http` or `https`, `localhost` or a loopback address, no userinfo, query, fragment or
whitespace. `OPENCODE_SERVER_PASSWORD` enables Basic auth with user `opencode`. Timeout 10 s.

Route discovery: read the OpenAPI document at `/doc`, else `/openapi.json`. Path parameter may be `{sessionID}` or `{id}`.

| Purpose | New API | Legacy (preferred) |
| --- | --- | --- |
| list, events | `/api/session`, `/api/event` | `/experimental/session` or `/session`, `/global/event` or `/event` |
| prompt | `POST /api/session/{id}/prompt` | `POST /session/{id}/prompt_async` (must return 204) |
| messages | `/api/session/{id}/message` | `/session/{id}/message` |
| status | `/api/session/active` or `/api/session/status` | `/session/status` |
| pending approvals | per session `/permission` and `/form` or `/question`; all: `/api/permission/request`, `/api/form` or `/api/question/request` | `/permission`, `/question` |
| wait | `POST .../wait` or `/api/experimental/session/{id}/wait` | none |

Use the legacy routes whenever list, events, prompt and messages are all declared. Checked with 1.17.14 and 1.19.6: they declare
both sets, but `/api/session/{id}/prompt` runs in a second engine with its own message store, so its agent does not know the
conversation, the user never sees the prompt, and `/api/session/active` misses the turns of the user's own session. OpenCode's
terminal client and `opencode run` use the legacy routes. Its development branch has only `/api`, which is why that set stays as
the fallback. `/session` lists only the project the server was started in; `/experimental/session` lists all projects.

The new API needs all of list, events, prompt and messages, and a prompt body schema (following a local `$ref`) with property
`text` or `prompt`; otherwise unavailable. A list goes on with `cursor`, from `cursor.next` or the `x-next-cursor` header. If legacy routes declare a `directory` query parameter, send the session's directory.

- States: `busy`, `running`, `retry` are working; `idle`; pending approval means blocked. A session missing from the status answer
  is idle, since OpenCode lists only those at work; with `/session/status` this holds for the directory that was asked, and a session of
  a directory that was not asked is unknown. At most 32 directories are asked, those of the latest sessions. `/api/session/active` is
  polled every 5 s; otherwise sessions are relisted every 6 h.
- Events (type in `type`, body in `data` or `properties`, possibly wrapped in `payload`): `session.status`, `session.idle`,
  `session.execution.started|succeeded|failed|interrupted`, `session.next.step.started`, `session.created|updated|moved|deleted|archived|unarchived`,
  and `permission|question|form` + `asked|created|replied|rejected|cancelled` (an optional `.v2` segment is ignored). Frames over 1 MiB are skipped.
- Prompt: refuse if the session is missing, archived, blocked or already has a wake. Message id is `msg_`, the low 48 bits of Unix milliseconds
  × 4096 (strictly increasing) as 12 lower-case hex digits, then 14 random hex digits. The width matters: versions up to at least 1.17.14
  compare ids as text and do not answer a message whose id sorts before the last answer. Legacy body `{"messageID","parts":[{"type":"text","text"}]}`; new body
  `{"id","delivery":"queue"}` plus `"text"` or `"prompt":{"text"}`, and the reply's `data.id` must echo the id. Result `{"queued":true}`.
- Answer: when the session becomes idle (not after failed or interrupted), read up to 6 pages of 50 messages, newest first,
  back to the user message with the prompt's id. Use the newest assistant message of that turn: join non-empty text
  parts with newlines, skipping synthetic, ignored and summary content. If another user message comes later, its answer is not ours. If finished
  without text, drop the wake.

### 11.9 `dsh` (DeepSeek Harness)

A plugin inside DeepSeek listens on `dsh.sock` in the state directory. Available on POSIX if `dsh` is on `PATH` or the
socket exists. One JSON line per request, one per response, 1 MiB, 5 s:

- `{"method":"list"}` → `{"result":{"sessions":[{"id","name","dir","state"}]}}`
- `{"method":"prompt","session","text"}` → `{"result":{"receipt":{"messageId"}}}` or `{"error":{"code":"agent_blocked"|"agent_not_running"}}`
- `{"method":"subscribe"}` → `{"result":{"subscribed":true}}`, then lines
  `{"event":"state","session","state"}` and `{"event":"final","session","text","messageIds":[...]}`

Reconcile every 5 s. A reply is a `final` whose `messageIds` contains the receipt; a `final` or `ended` can arrive before the
prompt response, so buffer up to 32 while prompting. One pending wake per session.

### 11.10 `happy` (Happy)

Folder `$HAPPY_HOME_DIR/agent` or `~/.happy/agent` with `server.sock` and `token` (`[A-Za-z0-9_-]{43}`). HTTP over the socket, bearer token, 10 s, bodies up
to 8 MiB.

- List: `GET /v0/projects`, `/v0/workspaces` (503 means empty), `/v0/bots`, `/v0/tasks`. Use rows with `status` `active`; `compute.path` gives the
  folder; agents are in `agents[]` for the first two, `agent` for the others, plus nested `subtasks`. Skip archived ones and those with
  `canSendMessages` or `userVisible` false. Ids match `^[a-z][a-z0-9]{1,95}$`. `pendingQuestionId` is blocked; `thinking`, `working`, `generating_tools`,
  `running_tools` are working. Every 10 s.
- Prompt: `GET /v0/agents/<id>/mode`; if `mode` is null use `defaults` from `/v0/config` with `serviceTier` null; need `providerId`, `modelId`,
  `effort`, `permissionMode`, `serviceTier`. Then `POST /v0/agents/<id>/send` `{"id","text","mode"}` → 202. The id is `a` + first 23 hex digits of SHA-256 of the
  conversation, which makes a retry idempotent.
- Reply: every 3 s read `GET /v0/agents/<id>/messages?omitToolData=true`, up to 3 pages (`before` = first run's id, `hasMore`). In a run with status
  `completed` whose only user message is ours, join the text blocks of role `agent` with blank lines. `aborted`, `failed` or a mixed run drops the wake.

### 11.11 `muse` (Muse Code)

Absolute path of `muse` on `PATH`, not `.cmd` or `.bat`. Children get a minimal environment (path, home, locale, temp and XDG variables). Session ids are canonical
lower-case UUIDs. `agent` must be `muse-code`.

- Discovery: `muse sessions --json` (one line, `sessions[]` with `sessionId`, `name`, `workspaceLabel`), merged with `muse serve` on
  stdio: JSON-RPC 2.0 lines, `initialize`, `initialized`, `session/list` `{"limit":200}`. Status `notLoaded` and `idle` are idle, `running` working. Live sessions
  are `unknown`. Require schema version 1, compatibility epoch 0, and fingerprint `sha256:<64 hex>`. No background polling: discovery
  runs on `list` and `prompt`.
- Turn: `muse attach --stdio <session>`: `session/resume`, then `turn/start` with a UUIDv7 `commandId`, `"ifBusy":"queue"` and
  text input. Must be `accepted` and `started` or `queued`. Collect `item/completed` agent messages (not commentary) for that turn until
  `turn/completed` with terminal `completed`. Approval requests get an empty result and unknown requests get -32601.
- If attach exits 1 or 4 (host offline), claim `muse_code.api_key` → `{"api_key"}` and run `muse exec --session-id --workspace --prompt-file --api-key-stdin`.
  The key goes on stdin, the prompt in a private temp file. No key is an error. If the output contains the key, discard it.
- Up to 8 active turns, one per session. The job must be admitted within 8 s; result `{"queued":true}`.

### 11.12 `acp` (Agent Client Protocol)

The companion starts these agents itself. Sessions are the installed agents, always idle, id = agent name; rescanned every 10 s.

| Agent | Command |
| --- | --- |
| `antigravity-cli` | `agy acp`; if `agy` is absent, `gemini --acp` |
| `kiro` | `kiro-cli acp --agent-engine=v3 --workspace-trust=untrusted` |
| `cline` | `cline --acp` |
| `copilot` | `copilot --acp --stdio` |
| `fx` | `fx acp --permission-mode ask` |

- `prompt` adds `root` (printable, up to 160): the conversation root. `session` must equal `agent`. The same root continues the same remote session.
- Newline-delimited JSON-RPC 2.0 on stdio, 1 MiB lines, working directory = the companion's. `initialize` with protocol version 1 and empty
  capabilities, 7 s; version must be 1. Then `session/new` `{"cwd","mcpServers":[]}`. After a process restart use `session/resume` if
  advertised, else `session/load` if advertised, else a new session. Opening is limited to 20 s.
- `session/prompt`; collect `agent_message_chunk` text from `session/update`, 12 000 characters. Turn limit 600 s, then
  `session/cancel`. `session/request_permission` is answered `cancelled`; other requests get -32601. Error -32000 means sign in.
- One process per agent; `fx` uses one per root, up to 32. 12 active turns, one per (agent, root); 256 remembered sessions. Processes run in their own group and
  are killed with it on disconnect.
- Headless fallback when ACP is unreachable, for the two CLIs that have one; the choice sticks for that root:
  - `agy --input-format stream-json --output-format stream-json --disable-slash-commands [--conversation <id>]`: stdin
    `{"event":"user","message":{"content"}}`; exactly one `{"event":"result","result":{"status","conversation_id","response"}}`; only `SUCCESS` with exit 0. Recognise
    sign-in and denied-permission messages in stderr (64 KiB max).
  - `fx ask --json --permission-mode ask [--resume <id>]`: text on stdin; `{"session_id","final_output"}`.
- Result `{"delivered":true}` once the turn starts. The wake is registered when the answer is ready; blank answers are not sent.

### 11.13 `pi` (Pi)

Agents `pi` and `omp`, same `prompt` shape as `acp`. One process per (agent, root): `<agent> --mode rpc --no-session` (`omp` adds `--no-ui`), JSON lines, ready
within 7 s, 12 processes. Send `{"id":<conversation>,"type":"prompt","message"}` with the text prefixed by a short crabwire heading; if a prompt is already pending
add `"streamingBehavior":"steer"`. Wait 5 s for `{"type":"response","command":"prompt","id","success"}`; refuse if not successful, `data.disposition` is `handled`, or
`data.agentInvoked` is false. Keep the text of the latest assistant `message_end`; on `agent_settled` (pi) or `session_settled` (omp) send it to every
conversation in the batch, unless `aborted`. `omp` also sends `prompt_result`; a status other than `completed` removes that conversation. A process
with no work for an hour, or a turn over 600 s, ends.

### 11.14 `webhook` (Local webhook)

Delivers mailbox messages for a paired agent to a local HTTP receiver. Manifests: `$XDG_CONFIG_HOME/crabwire/webhook/*.json` (default `~/.config`), up to 32, 32 KiB each, exactly:

```json
{"name":"assistant","url":"http://127.0.0.1:8644/hook","auth":"standard-webhooks","key_env":"CRABWIRE_KEY_ASSISTANT","secret_env":"CRABWIRE_WEBHOOK_ASSISTANT"}
```

- `name`: agent name `^[a-z0-9][a-z0-9-]{0,39}$`, not reserved (`slack local mailbox agent auto admin config core memory owner`), unique.
  `auth`: `standard-webhooks` or `bearer`. `key_env`: `^CRABWIRE_KEY_[A-Z0-9_]{1,52}$`; `secret_env`: `^CRABWIRE_WEBHOOK_[A-Z0-9_]{1,52}$`. Duplicate
  JSON keys are an error. A bad file is logged and skipped. The capability is always available, even with no manifests.
- URL: `http` or `https`, 4096 characters, no userinfo, fragment, whitespace or backslash. Every resolved address must be loopback, `10/8`, `172.16/12`,
  `192.168/16`, `100.64/10` or `fc00::/7` (IPv4-mapped IPv6 counted as IPv4), never `100.100.100.200` or `fd00:ec2::/32`. Bearer over plain `http` requires
  loopback. Check literal addresses at load; resolve and check all at every send, and connect only to checked addresses.
- On connect emit `webhook.routes` `{"routes":[{"agent","key"}]}` using the paired keys from the environment. Send it even when empty so old routes
  are cleared. Retry after 0.5 and 1 s. Reply `{"ok","accepted":[],"refused":[]}`; log refused names, never keys.
- Action `wake`: exactly `agent`, `conversation`, `handle`, `message_id`, `from` (object), `subject`, `text`. POST compact UTF-8 JSON:
  the same fields plus `"type":"crabwire.message"` and `"reply"`, a sentence telling the receiver to call the `reply` tool with this handle. Result `{}` on 2xx.
- `standard-webhooks`: secret `whsec_` + base64 of 24..64 bytes; headers `webhook-id` = message id, `webhook-timestamp` = Unix seconds,
  `webhook-signature` = `v1,` + base64 HMAC-SHA256 of `<id>.<timestamp>.<body>`. `bearer`: `Authorization: Bearer <secret>`, visible ASCII, 1..4096.
- 10 s per attempt. Retry after 0.5 and 1 s on transport errors, 429 and 5xx, with the same id and body (fresh timestamp). Other statuses and redirects
  fail at once with one fixed sentence.

### 11.15 `imessage` (iMessage)

macOS only; `/usr/bin/osascript` and read-only access to `~/Library/Messages/chat.db`.

| Action | Args | Result |
| --- | --- | --- |
| `status` | none | `{"ready":bool,"cursor":int,"accounts"?:[],"reason"?}` |
| `watch` | `after` (>=0), `handles` (1..8), `max_s` (1..840) | `{"cursor"}`; progress frames below |
| `send` | `handle`, `text` (1..8000) | `{"sent":true}` |

- Handles are normalised: trimmed, lower-cased, phone punctuation removed, to `+` and 7..15 digits, or an email address.
- `watch`: a new watch ends the previous one. `after` 0 starts at the newest message. First progress is `{"cursor"}`. Check the size, inode and mtime of the
  database and its `-wal` every 0.5 s; read in batches of 256 rows. Each message:
  `{"rowid","guid","handle","chat_guid","text","date_unix","from_me","service"}`.
- Accept only one-to-one chats from the given handles, service `iMessage` or `SMS`, not reactions. Own messages count only in a chat with oneself, where text that
  the companion sent in the last 120 s is ignored to prevent loops. When the `text` column is empty, decode the string from the `attributedBody` typed-stream blob.
  Dates count from 2001-01-01, in seconds or nanoseconds.
- `send`: a fixed AppleScript with handle and text as arguments, 30 s, one at a time. Error -1743 means Automation permission is missing. Busy or locked
  databases are retried silently; a permission failure asks for Full Disk Access.

## 12. `ade`: drivers for agent desktop apps

Actions: `list`, `prompt` (adds `harness`), and `create {harness, cwd, provider}`, which starts a session and returns its payload. `create` works only for the
approved direct APIs. For `prompt`, `agent` must equal `harness`. Discovery runs on request, not on a timer. `list` adds `"unavailable":{<name>:<reason>}` when any driver
failed. Drivers not installed at start are probed again at each `list`.

Order for a name: approved direct API; if its **connection** fails (not any other error), the command-line driver; plus the built-in drivers of 12.4.

General limits: 8 active prompts; one per session, but a declarative driver may replace an unanswered wake after 30 s. The target must be `idle` or `done` (a
busy Maestro tab is allowed). Children get only path, home, temp, XDG variables and those the driver names. `.cmd` and `.bat` are refused.

### 12.1 Settings claim

`ade-settings` → object with an entry for each app the owner approved: `cmux`, `paseo`, `agent-of-empires`, each `{}` or `{"credential":"..."}`. Never stored on
the device.

### 12.2 Marked terminal answers

For terminal apps, append a request to put the final answer between two lines, `CRABWIRE-<16 hex>-START` and `CRABWIRE-<16 hex>-END`, with a new random value per
prompt. The answer is the text between a line holding only the start marker and a line holding only the end marker. The prompt's own mention of the markers must not match.

### 12.3 Direct APIs

- **cmux**: Unix socket `CMUX_SOCKET_PATH` or `/tmp/cmux.sock`; `{"id":"crabwire","method","params"}` lines, reply `{"id","ok":true,"result"}`; 3 s. List
  `workspace.list`, `surface.list` (first 32 of each), `surface.input_state`; keep terminal surfaces with an agent, not `CMUX_SURFACE_ID`. `lifecycle` `running`, `idle`,
  `needsInput`. Prompt only if idle, input empty and typing not blocked: `terminal.paste` with `submit_key:"return"`, then `surface.wait_text_change`
  (15 s long poll by `revision`) until the marked answer. Create: `workspace.create` with provider `claude` or `codex`.
- **Paseo**: `ws://127.0.0.1:6767/ws`. Send `hello` (`clientType` `cli`, `protocolVersion` 1, optional `auth` password), wait for status `server_info`. Close code 4003 or a
  rejected hello for a password reason is an auth error. Requests are `{"type":"session","message":{"type","requestId",...}}`. List `fetch_agents_request`, 100 per
  page. Prompt needs feature `nonAgentMessageQueue` and an idle agent without permissions pending; subscribe to its timeline if supported;
  `send_agent_message_request` with `activeTurnBehavior:"queue"` and a new `messageId`. The turn is the one whose `user_message` has that `clientMessageId`;
  answer is the last contiguous assistant message at `turn_completed`; 600 s. Create: provider `<provider>/<model>`.
- **Agent of Empires**: private socket `daemon/api.sock` in the app's config folder (socket 0600, folder 0700, owned, trusted ancestors), or `AOE_DAEMON_URL` /
  `http://127.0.0.1:8080` with a bearer credential, loopback only. Carry the `aoe-runtime-epoch` header; a changed epoch is an error. List
  `GET /api/sessions?state=live`, not `AOE_SESSION_ID`. Structured sessions: `POST /api/sessions/<id>/acp/prompt` (202) then poll `/acp/replay` by sequence each
  second until `Stopped` with `end_turn`; the job is acknowledged on 202, and the wake is then dropped without an answer if the prompt was `steered` into or merged with another turn. Terminal sessions: `POST .../send` with `revive:false`, watch `/api/runtime/ws`
  snapshots, and read `.../output` for the marked answer. Create: `POST /api/sessions?wait=ready`.

### 12.4 Built-in drivers

- **Orca** (`orca`; `orca-ide` on Linux): `repo list`, `agent installed`, `agent list`, each `--json` with `ok:true`. Offers `start-<32 hex>` (new workspace per local git repo with
  the default agent) and `chat-<id>`. Send: `worktree create ... --setup skip --prompt=<text>` or `agent send`. Replies come through hooks or the crabwire connector.
- **Maestro** (`maestro-cli`): `list agents --json`, and for Claude Code agents `list sessions <agent> --limit 10 --json`. Targets are `provider-<32 hex>`. `send [--session <id>] -- <agent> <text>`, up to
  600 s, returns the answer in `response`.
- **Vibe Kanban** (`vibe-kanban-mcp`, an MCP server on stdio): tools `list_workspaces`, `list_sessions`, `list_repos`; sends with `run_session_prompt`, or
  `start_workspace` on branch `main` for `start-<repo uuid>`. No answer is read.

### 12.5 Declarative drivers

One JSON manifest per app. Bundled ones cover agent-of-empires, bb, claude-squad, cmux, emdash, maestro, orca, orchestrator, paradev, paseo and traycer. Users
can add files in `$XDG_CONFIG_HOME/crabwire/ade/` (default `~/.config`): POSIX only, directory exactly 0700, files exactly 0600, owned, not links, 32 KiB. A
name already loaded is refused. Names follow agent rules and may not be a built-in agent, capability or chat platform name.

| Field | Meaning |
| --- | --- |
| `name`, `available`, `list`, `send` | required |
| `check`, `wait`, `read` | optional commands before sending, and to fetch the answer (`wait` needs `read`) |
| `caller_env`, `caller_error` | variable holding the companion's own session id, and the message if missing |
| `caller_session` | command and `session` path that turn the caller into the session to exclude |
| `without_caller` | alternative `send` and `reply` when the caller is unknown |
| `environment` | up to 8 more variables to pass |
| `linux_executable` | other program name on Linux |

Command object: `argv` (1..64; first is a bare or absolute program), `timeout`, `expect` (up to 12 path/value checks, type-exact), and by kind: `list` has `sessions`, `id`, `name`, `dir`, `state`,
`states` (map to 9.1 states), `where`, `present`, `bind`, `output` `json|lines`; `send` has `stdin:"text"`, `receipt`, `reply`, `output` `json|none`; `read` has `reply`.

- Placeholders `{session}`, `{text}`, `{caller}`, `{receipt}` and bound names must be a whole argument, or the value of
  `{"option":"--x","value":"{text}"}`, passed as `--x=<value>`. A bare `{text}` must follow `--`. `send` uses the session and the text exactly once. No shell.
- Paths: JSON pointer if starting with `/`, else dotted; empty is the whole document.
- `reply` is a path, or `{items, text, match, after?, until?, first?}`: take the item after the last one matching `after`, stop (no answer) if an `until` item follows, and
  choose the last (or `first`) one matching `match`.
- Default/maximum seconds: `available` 2/3, `list` 3/3, `check` 2/2, `send` 3/15 (120/600 with `reply`), `wait`, `read`, `caller_session` 3/5. Output 12 000 bytes, `read` 2 MiB.
- After sending, poll `wait` + `read` after 1, 2, 4 ... 30 s until an answer or wake expiry; failed reads are retried.

Bundled behaviour in brief:

| App | Program | Delivery | Answer |
| --- | --- | --- | --- |
| Agent of Empires | `aoe` | `send --no-revive` | none (hooks) |
| bb | `bb` | `thread tell --mode queue`, stdin; needs `BB_TERMINAL_SESSION_ID` | none |
| Claude Squad, Emdash | `tmux` | load and paste a buffer, press Enter; sessions named `claudesquad_*` or having the option `@emdash_identity` | none |
| cmux | `cmux` | `paste --submit`, stdin; needs `CMUX_SURFACE_ID` | none |
| Maestro | `maestro-cli` | `dispatch --tab --queue` | `session show --tail 50` |
| Orca | `orca` | `orchestration send`, stdin; needs `ORCA_TERMINAL_HANDLE`; never types in the terminal | `orchestration inbox`, matched on thread = receipt |
| Orchestrator | `ao` | `send --session --message=` | `session get --transcript 200` |
| Paradev | `paradev` | `sessions send --local`; needs `SUPERSET_WORKSPACE_ID` | none |
| Paseo | `paseo` | `send --behavior queue --no-wait`; plain send if `PASEO_AGENT_ID` is missing | `logs --tail 200` |
| Traycer | `traycer` | `agent send`; needs `TRAYCER_AGENT_ID` | none |

## 13. Background service

### 13.1 Definitions

Name `crabwire-companion`; with a non-default state directory add `-` and the first 16 hex digits of SHA-256 of the directory path. The service runs the installed program in a background mode with the state directory as its
argument; no secret is in the definition. The definition captures the current `PATH` (absolute entries only). Installing from a throwaway cache (for example a `uvx` run) is refused.

| Platform | Manager | Points to match |
| --- | --- | --- |
| Linux | `systemctl --user`, unit in `$XDG_CONFIG_HOME/systemd/user/` | start at login, restart on failure after 5 s, umask 0077, quote `"`, `\`, `%`, `$` |
| macOS | launchd agent `io.github.sasuke40.crabwire-companion` in `~/Library/LaunchAgents`, domain `gui/<uid>` | run at load, keep alive unless exit 0, throttle 10 s, Aqua session, log in `~/Library/Logs/crabwire/` |
| Windows | Task Scheduler, name + `-<user SID>` | logon trigger, least privilege, no time limit, restart each minute, one instance |

- `install` is idempotent: an unchanged definition is not rewritten or restarted. Units with the older `switchboard-companion` name are stopped and removed.
- `install` and `start` refuse while a foreground companion holds the lock. `uninstall` keeps the pairing. `status` prints two lines: installed or absent, running or stopped.
- `logs`: 100 journal lines on Linux; last 64 KiB of the log file elsewhere. Log files are private.
- Background exits: 0 if unpaired, already running or told to pair again; 1 on errors, so the manager restarts it. SIGTERM is a clean exit.

### 13.2 macOS app

If the release carries a pin (`{"sha256","team_id"}`), `service install` puts the signed **crabwire Companion** app (`io.github.sasuke40.companion`) in `~/Applications` and launchd starts the
companion through it, so macOS permissions attach to a stable identity. The archive comes from this version's GitHub release (`crabwire-companion-macos.zip`), HTTPS on GitHub hosts only, 32 MiB
(64 MiB unpacked, 128 entries, no links or `..`), matching the pinned hash, then `codesign` with the pinned team and `spctl`. A malformed pin is an error, not a fallback; no pin means
no app. A lock in `~/Applications` serialises installs; replacement is an atomic swap.

### 13.3 macOS app updates

Only in the background on macOS: first check 60 s after start, then every 24 h. Compare the latest stable GitHub release (`vX.Y.Z`, not draft or pre-release) with the installed app. Same major version only.
Verify, swap, test-launch, and swap back if the test fails. Report `{"current","target","outcome"}` with `updated`, `failed`, `rolled_back`, `unavailable` or `major` to `update-status`, trying
at once, after 30 s and after 120 s. A Rust version may leave 13.2 and 13.3 out; iMessage then needs permissions for the binary itself.

## 14. Edge cases worth testing

Pairing and state
1. A bad URL, name or MCP spec fails before the code prompt, sends nothing, and is not echoed.
2. `--cap mcp` without `--mcp`, and the reverse.
3. Pair reply with a malformed id or key: no state file; server body not printed.
4. Existing pairing: only 401 with `invalid_token` allows re-pairing; 401 with another body, 500 or offline keeps it.
5. State file as a symlink, mode 0644, 64 KiB + 1, or in a symlinked directory: refused.
6. Revocation after the file was replaced by a different pairing leaves the new file alone.
7. `enabled_caps` with an unknown id survives load; `muse` follows the decision in 3.2.
8. Second runner fails; `status` creates no lock file; a failed runtime write does not stop the runner.

Connection
9. Streams that die after one ping back off 1, 2, 4 ... 60; a second ping or a job resets to 1.
10. 200 with a non-SSE content type is a failure. `min_protocol` 2 ends the run once, state kept, both with 200 and 426.
11. hello 403: exit 1 in the foreground, 0 in the background.
12. 401 at each of hello, events, results, claims, emit and health clears state and cancels jobs.
13. The same job id delivered twice, including after a reconnect, runs once. Five slow jobs: four run.
14. Result post: 503 four times then 200; five failures raise `result_post`; 404 ends without a problem; body identical in each attempt.
15. A dropped stream cancels running jobs but not a result being posted.
16. A result with NaN, or an unexpected internal error, gives the generic failure.
17. `memory.sync` uses the query parameter; other events do not.
18. Capability loop delays 1, 2, 4, 8, 16, 32, 60, 60; two loops failing need both to recover before clearing.

Sessions and replies
19. An unchanged session is resent after 6 h, and right after a reconnect. A failed emit does not count as reported.
20. Answers of emoji, control characters and quotes are cut to 12 000 escaped bytes on a character boundary.
21. A reply is retried with growing delays, stops when the wake expires or is replaced, and is sent once.
22. A Windows path, trailing slash or `..` as folder yields only a safe last component.

Hooks
23. No companion, bad JSON, invalid UTF-8, 1 MiB + 1 of input: no output, exit 0, no directory created.
24. Complete JSON without EOF is forwarded at once; partial JSON gives up after 2 s; a nested `}` at a chunk boundary does not end reading early.
25. Sensitive input fields never reach the socket; `pane_id` in stdin is ignored.
26. Stale socket replaced; regular file at the path kept; state directory symlink refused; second listener refused.
27. 32 idle subscriptions do not reduce the 64 event connections.
28. `done` with an empty conversation leaves a stream wake pending; with the right one it answers; an event received before the wake does not.
29. Antigravity `Stop` with `fullyIdle` false is ignored.
30. Memory: symlink out of the folder, `MEMORY.md`, another user's file, sync turned off, custom directory, unterminated front matter.
31. Amp plugin install replaces the old file and leaves no temp file, with and without `XDG_CONFIG_HOME`.

Capabilities
32. Notify text such as `"; rm -rf` or a leading `-` appears literally.
33. Drop: names `NUL`, `a..b`, `note:x`, `C:\x`; exactly 10 MiB and one byte more; four concurrent puts; hard link and symlink; `list` names can be passed to `get`.
34. MCP: `127.0.0.2`, `127.1`, `localhost.example`; server crash mid-call is not replayed; error text with the word "token" is hidden; redirect not followed.
35. Herdr: approved and not approved; pane exits mid-turn; the echoed prompt does not count as the marked answer.
36. Rex: host down keeps its panes; closed pane; `\r` refused; `REX_BLOCK` with and without the prefix.
37. Codex: steering an active turn; turn completes with no text and history has it; reconnect mid-turn; legacy history.
38. OpenCode: both API shapes; approval appears between check and send; later user message steals the last answer.
39. DeepSeek: `final` arrives before the prompt response.
40. Happy: 503 on workspaces; same conversation sent twice uses the same id; a run with two user messages gives no reply.
41. ACP: permission request is cancelled; crash then resume, load or new; headless fallback stays headless.
42. Webhook: DNS answer with one public address refused; bearer over `http` to `10.0.0.1` refused; 429 then 200 keeps the id; empty routes still sent; redirect fails.
43. iMessage: reaction, group chat, own echo within 120 s, empty text with `attributedBody`, nanosecond dates.
44. ADE: manifest with `{text}` not after `--`, duplicate keys, 0644 file, reserved name; output over the limit; driver installed after start found by the next `list`; fallback to the CLI only on connection failure.
45. Service: reinstall with no change does not restart; `uninstall` works with a corrupt state file; the device key is not in the definition.

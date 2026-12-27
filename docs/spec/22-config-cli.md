# 22 Configuration and command line

## 1. Files of an instance

An instance is one directory.

| Path | Mode | Content |
| --- | --- | --- |
| `config/crabwire.yaml` | 0644 | configuration |
| `config/local.yaml` | | optional local overlay |
| `.env` | 0600 | owner key and other environment values |
| `data/` | 0700 | database, key files, backups |

In the data directory: the main database `crabwire.db`, key files (`claim-key`, `files-key`, `form-secret` and others, 0600), `owner-key` (hosted deployments only), `files/`, `backups/`, `.updates/`.
Write every file atomically: temporary file in the same directory, then rename. Never follow a symbolic link when replacing a file.

## 2. Finding the configuration

First match wins:

1. Explicit instance directory (`--dir`): `<dir>/config/crabwire.yaml`.
2. No `CRABWIRE_CONFIG` set and `<cwd>/config/crabwire.yaml` exists: that file.
3. `CRABWIRE_CONFIG`.
4. `config/crabwire.yaml`, `config/switchboard.yaml`, `/config/crabwire.yaml`, `/config/switchboard.yaml`.
5. None: run on defaults plus environment.

The older file name `switchboard.yaml` is accepted with a log line that asks for a rename.

**Overlay.** `CRABWIRE_OVERLAY`, else `local.yaml` beside the config file. A missing file named by `CRABWIRE_OVERLAY` is an error. A missing `local.yaml` is fine.
Merge: maps merge key by key at every depth. Any other overlay value replaces the base value, lists and null included.

**Errors.** Unreadable or invalid YAML, or a root that is not a mapping, is a config error. An empty file is an empty mapping. Never echo file content in an error.

A **config error** stops the command with a message on stderr. Exit code 2 for `up` and the server commands (`serve`, `config`, `blocks`, `targets`, `export`, `log`, `routine`), 1 for the others.

## 3. Environment variables

Each `CRABWIRE_X` variable also has the older alias `SWITCHBOARD_X`. `CRABWIRE_X` wins when both are set. Log use of an old name once.

| Variable | Meaning |
| --- | --- |
| `CRABWIRE_CONFIG`, `CRABWIRE_OVERLAY` | section 2 |
| `CRABWIRE_DATA_DIR`, `CRABWIRE_DATA`, `CRABWIRE_DEFAULT_DATA_DIR` | data directory, section 4 |
| `CRABWIRE_HOST`, `CRABWIRE_DEFAULT_HOST` | bind address; default `127.0.0.1` |
| `PORT`, `CRABWIRE_PORT` | port. `crabwire up` and client commands: process `PORT` wins over `CRABWIRE_PORT`, default 8870. `crabwire serve` reads only `PORT`, default 8000 |
| `CRABWIRE_PUBLIC_URL`, `PUBLIC_URL` | public URL when the config has no `public_url` key |
| `CRABWIRE_KEY_<NAME>` | static bearer key for agent `<name>` (lowercase, `_` → `-`), at least 24 characters |
| `CRABWIRE_KEY_OWNER` | the unrestricted owner key |
| `CRABWIRE_OWNER_EMAILS` | comma-separated; used when `auth.owner_emails` is absent |
| `CRABWIRE_TRUSTED_PROXIES` | comma-separated; used when `trusted_proxies` is absent |
| `CRABWIRE_SETUP_CODE` | first-setup code (doc 20, section 9.5); a malformed value is a config error; removed from the environment after reading |
| `CLOUDFLARE_ACCESS_TEAM_DOMAIN`, `CLOUDFLARE_ACCESS_AUD` | defaults for `auth.cloudflare_access` |
| `CRABWIRE_DEPLOY_PLATFORM` | section 8 |
| `CRABWIRE_COMPOSE_ORIGIN` | loopback origin that a container is reachable at from the host |
| `CRABWIRE_RELEASE`, `GIT_COMMIT`, `CRABWIRE_REVISION`, `BUILD_DATE` | build labels for the version, health and about output |
| `LOG_LEVEL` | default `INFO` |

An empty value usually counts as not set; an empty `CRABWIRE_SETUP_CODE` is an error. A `public_url` key in the config file always wins over the environment, also when it is empty or null.

**Stored credentials.** Where a block names an environment variable for a secret, a value saved through a claim link under the same name takes precedence.

## 4. Data directory

First match: config `data_dir` → `CRABWIRE_DATA_DIR` → `CRABWIRE_DATA` → older aliases → `CRABWIRE_DEFAULT_DATA_DIR` → `<instance>/data`.

- Without `--dir`, when `<instance>/data` does not exist but the older location `~/.local/share/switchboard` holds a database, use the older location and warn once per instance.
- Without `--dir` and without a config file, use `./data`; when started from the bare home directory, use the older home location.
- `~` is expanded.
- Older database name `switchboard.db`: copy it to `switchboard.db.pre-crabwire-<UTC stamp>`, rename it to `crabwire.db`, and leave a symbolic link under the old name. A new implementation needs this only to import existing instances.

## 5. Public URL

Precedence: tunnel or `--public-url` → config `public_url` → `CRABWIRE_PUBLIC_URL` → `PUBLIC_URL`.

- Trim spaces and trailing slashes.
- Must be `https`, or `http` with a loopback host. No query, fragment, userinfo, backslash or port 0.
- With none set and a loopback bind, use `http://localhost:<port>` and accept the literal loopback origin (`http://127.0.0.1:<port>`) as an automatic alias. OAuth then works for local clients.
- `public_url_aliases` need a `public_url`, follow the same rules and must differ from it.
- `auth.passkey_rp_id` must contain a dot and equal, or be a parent domain of, every public host.
- When the address differs from the one of the last run, record the change (audit `public_url_changed`), keep the old value in the history that token checks use, and list affected clients in `address_change`.

## 6. Configuration keys (version 2)

Unknown top-level keys are ignored unless noted.

### 6.1 Core

| Key | Default | Rule |
| --- | --- | --- |
| `version` | see 6.6 | 1 or 2 |
| `public_url`, `public_url_aliases`, `data_dir` | | above |
| `branding` | `{display_name:"crabwire", accent_color:"#64748b"}` | also `icon`, `logo_assets_dir`; color is `#RRGGBB`; strings not empty |
| `trusted_proxies` | `[]` | list of CIDR ranges; the word `cloudflare` expands to Cloudflare's published ranges |
| `locale` | none | a supported language |
| `timezone` | `UTC` | for audit days and digests |
| `turn_cap` | 200 | automatic turns per conversation before a pause; 0 or null switches it off |
| `fire_caps` | `{burst:{count:300, window_seconds:600}, daily:5000}` | null switches all caps off; `burst: null` or `daily: null` switches one off; `window_seconds` ≤ 86400; `routines` maps a name or address to overrides |
| `delivery_log` | `{body_seconds:3600, hash_seconds:604800}` | 0 ≤ body ≤ hash, hash > 0 |
| `stuck_handle_s` | 900 | positive integer |
| `trust.third_party_window_seconds` | 900 | positive integer |
| `backup` | `{keep:7, max_age_days:30}` | keep ≥ 1, age ≥ 0 |
| `updates` | `{automatic:true, channel:"stable"}` | channel `stable` or a quoted `"X.Y"`; `owner_project` is a project slug; unknown keys are errors |
| `memory` | `{mirror:true, mirror_debounce_s:2, sync:true}` | also `mirror_dir`, `backup:{debounce_s:30, max_delay_s:300}` (each 0–86400) |

### 6.2 `auth`

| Key | Default | Meaning |
| --- | --- | --- |
| `owner_emails` | env | lowercase; used by OIDC and Access |
| `agent_owner_access` | true | strict boolean |
| `owner_agents`, `scoped_agents` | `[]` | an agent in both is an error |
| `cloudflare_access` | env | `team_domain` and `aud`, both or neither; needs `owner_emails`; an explicit null ignores the environment |
| `oidc` | none | `issuer`, `client_id`, `client_secret_env` (names a variable that must be set), `name`, `owner_subjects`; needs a public URL and either subjects or owner emails |
| `passkey_rp_id` | none | section 5 |
| `redirect_uris` | any safe URI | extra allow list (doc 20, 5.4) |
| `cimd_hosts` | any public host | allow list of client metadata hosts |
| `access_token_ttl`, `refresh_token_ttl` | 3600, 2592000 | seconds |
| `source_names` | `{}` | domain → agent name |
| `key_scopes`, `key_tools`, `key_targets` | `{}` | agent → list; limits for keys and OAuth agents |
| `inbox_keys` | `{channel: claude-code}` | key name → agent whose inbox it can only read; entries add to the default |

Lists accept a single string. Agent names in these keys are normalised (lowercase, `_` → `-`).
Limits in the file win over limits stored through the console and are read-only there.

### 6.3 `blocks`

A block connects one platform. `blocks` maps a name to settings.

- `use` is the block type; default is the name.
- `enabled: false` switches a block off.
- The blocks `mcp` and `webhook` exist by default. File settings merge over them. A block of one of these types under another name replaces the default one.
- **With** a `blocks` section, the environment does not add blocks. **Without** one, blocks are found from the environment (6.5).
- `enabled: false` on the MCP block removes `/mcp`; console, health and inbox endpoints stay.
- Settings saved at run time (console or setup tools) are stored in the database and merged under the file: the file wins.
- The retired type `muse` is skipped with a health problem, not an error.

### 6.4 `agents`, `targets`, `routes`, `visibility`, `modes`

```yaml
agents:
  helper:                       # id; a preset name inherits from that preset
    preset: claude
    label: Helper
    match:
      redirect_hosts: [helper.example.com]
targets:
  priority: [capy, claude-routine]
routes:
  - match: {agent: chatgpt, project: web}
    to: capy:captain:jam_1
    defaults: {model: fast}
    allow_override: true
visibility:
  defaults: {target: shared}
  resources: {"channel:slack:C0123": [U0123]}
modes:
  default: off
  projects: {web: work}
```

- `agents`: `preset`, `label`, `from_block`, `link_key`, `match` with `redirect_uris`, `redirect_hosts`, `cimd_hosts`, `cimd_patterns` (full-match regular expressions; an invalid one is a config error). Without the section, all presets are active. With it, only the named agents and the ones that blocks add.
- `targets`: `priority` (block order for slug conflicts), `aliases` (name → address).
- `routes`: seed each slot (destination, agent, project) once. A route the owner changed later is not overwritten on restart.
- `visibility`: values as in doc 21, section 7. Default is private.
- `modes`: `default` (`off`), `assist_max_chars` (1500), `digest_minutes` (60), `projects` (slug → mode, or `{mode, actions, project, target}`). Blocks carry `dm_mode` and, per space, `spaces.<label>.mode`, `actions` and `channels.<id>`. YAML reads a bare `off` as false; accept false as `off`.

### 6.5 Blocks found from the environment

| Variables | Block |
| --- | --- |
| `CAPY_API_KEY`, `CAPY_API_KEY_SERVICE`, `CAPY_API_KEY_AS_<NAME>` | capy |
| `CONDUCTOR_API_KEY` | conductor |
| `GITHUB_WEBHOOK_SECRET` | github |
| `DISCORD_BOT_TOKEN`, `TELEGRAM_BOT_TOKEN` | discord, telegram |
| `SLACK_BOT_TOKEN`, `SLACK_APP_TOKEN`, `SLACK_USER_TOKEN`, `SLACK_TEAM_ID`, or `SLACK_<X>_…` | slack; workspace label is lowercase `<X>`, or `default` |
| `CLAUDE_ROUTINE_TOKEN[_X]` with `CLAUDE_ROUTINE_ID[_X]` | claude-routine |
| `GROK_ROUTINE[_X]_URL` with `GROK_ROUTINE[_X]_SECRET` | grok-routine |

`mcp` and `webhook` are always added. A partial set reports the missing names in `block_setup`.

### 6.6 Version 1 files

`version` defaults to 2 when `blocks` is present, or when there is neither a base file nor a version 1 key (`origins`, `destinations`, `slack`). Otherwise it defaults to 1. Other values are errors.

Conversion:

- `origins.<name>` and `destinations.<name>` merge into `blocks.<name>`.
- The `slack` section becomes settings of `blocks.slack`. The same key in both places is an error.
- `origins.slack.workspaces.<label>.project` becomes `workspace_projects.<label>`.
- A `slack` origin or destination with no `slack` section gets `engine: false`.
- No `origins` section: the MCP block is on. An `origins` section without `mcp`: the MCP block is off.
- `enabled: false` is kept when either side has it.
- All other keys stay the same.
- A version 2 overlay can be merged over a converted version 1 base.

`crabwire config migrate` prints the converted YAML on stdout. Comments are lost. Version 2 input is printed without change.

## 7. `.env` parser

- Skip blank lines and lines that start with `#`. Accept a leading `export `.
- Key: `[A-Za-z_][A-Za-z_0-9]*`.
- A value that starts with a quote follows shell quoting and must be one word; a comment can follow it.
- An unquoted value ends at whitespace followed by `#`.
- No variable expansion.
- Error: `Invalid .env assignment on line N.`; never print the line.
- Process environment wins over `.env`. Values from the file do not leak into the parent environment after the command ends.

## 8. Hosted deployments (summary)

`CRABWIRE_DEPLOY_PLATFORM` = `fly`, `render`, `koyeb` or `railway` derives the public URL when none is set:

| Platform | Source |
| --- | --- |
| fly | `https://<FLY_APP_NAME>.fly.dev` |
| render | `RENDER_EXTERNAL_URL` |
| koyeb, railway | `https://` + `KOYEB_PUBLIC_DOMAIN`, `RAILWAY_PUBLIC_DOMAIN` |

- With no source, or with any other platform value (such as `compose`) and no public URL, stop with an error that asks for `CRABWIRE_PUBLIC_URL`.
- A data directory must be configured, because the key below has to survive a restart.
- With no owner key in the environment, create `<data>/owner-key` (64 hex, private) on first start and reuse it. An invalid file is an error, not a reason to make a new key.

## 9. Command line

Program name `crabwire`. With no arguments, print help. `crabwire --version` prints `crabwire <version>`.

### 9.1 Conventions

- Errors: `crabwire: <message>` on stderr. Exit codes: 0 success, 1 failure, 2 usage error (and configuration errors as in section 2).
- `--dir` selects the instance directory; default is the current directory.
- `--url` selects a server: `https`, or `http` with a loopback host. An empty path becomes `/mcp`. Default is `http://localhost:<port>/mcp`; the host is literal when `CRABWIRE_HOST` is `127.0.0.1` or `::1`.
- Client commands use the owner key from the environment or `.env` (`CRABWIRE_KEY_OWNER`), or for a local URL the key file in the data directory. No key is an error.
- Never print the key. Replace it in server messages with `[redacted]`.
- HTTP clients ignore proxy environment variables, and the claim and pairing calls refuse redirects.
- 429 → `Slow down. Try again in N seconds.` (`1 second` in singular), or `Slow down. Try again shortly.` with no usable `Retry-After`.
- A server that cannot be reached → a message to check that crabwire runs, `--url` and the owner key.

### 9.2 `crabwire init [--public-url URL] [--force] [--dir DIR]`

1. Validate the URL and port first. A bad value leaves no files.
2. If `config/crabwire.yaml` or `.env` exists and `--force` is absent: `<path> already exists; use --force to replace it.`, exit 1.
3. Create `data/`, `config/crabwire.yaml` (`version: 2` and the public URL) and `.env` with `CRABWIRE_KEY_OWNER=<64 hex>`, plus `CRABWIRE_PORT` when the port is not 8870.
4. Print the config path, where the key is, and the next command. Do not print the key.

`--force` makes a new owner key, so the old one stops working.

### 9.3 `crabwire up [--host H] [--public-url URL] [--tunnel runta|cloudflare|tailscale] [--dir DIR]`

Runs the server in the foreground.

- **First run** means no config file and no database. Then create the files of `init`, but keep the lines of an existing `.env` and reuse a `CRABWIRE_KEY_OWNER` from the environment. Save the public URL only when the user gave one; a tunnel address is not saved.
- Print `MCP URL: <base>/mcp`. On first run, after the server accepts requests, also print the sign-in link `<base>/login#t=<token>`. Hold back start-up logs until then so the link is easy to see.
- A bind address beyond loopback needs a public URL, else an error.
- `--tunnel`: bind the port first, then start `cloudflared tunnel --url` or `tailscale funnel`, and wait up to 30 s for its address. A missing program gives an install command. Say that a Cloudflare quick tunnel address is temporary. Pass only basic variables to the child, never keys. Stop the child on exit. The tunnel program connects over loopback and names the client in `X-Forwarded-For`, so `127.0.0.1` and `::1` are trusted proxies for as long as it runs, unless `trusted_proxies` or `CRABWIRE_TRUSTED_PROXIES` is set. A plain `up` never trusts them.
- `--tunnel runta` (an addition of crabwire): sets the server up in a Runta runtime with the built-in `runta.sh` and exits. The script installs a missing Runta CLI, at a fixed version and checksum, and starts `runta login` when nobody is signed in and there is a terminal. `--dir`, `--host` and `--public-url` are usage errors with it.
- Port in use → an error that says to choose another `PORT`.
- Ctrl-C and SIGTERM stop cleanly, exit 0. Open requests get 5 s.
- The HTTP server itself must not trust proxy headers (doc 20, section 2 does that).
- In access logs, drop query strings and redact secret path parts (doc 20, section 14).
- An installation that can update itself runs the server under a supervisor process.

### 9.4 `crabwire serve [--host H]`

Runs the server for containers. Uses `PORT` (default 8000) and the environment; reads `.env` only with `--dir`. It does not create a config file or `.env`. Config errors exit 2.

### 9.5 Client commands

All take `--dir` and `--url`. They call MCP tools over Streamable HTTP with the owner key.

**`crabwire login-link`** prints only the URL, one line. Link life 300 s.

**`crabwire status`** prints:

```text
Status: ok
<address change step, if any>
<note that MCP is off, if so>
<one line per problem>
Blocks:
  - slack: on
  - github: off (missing env: GITHUB_WEBHOOK_SECRET)
Next steps:
  - <step>
```

With no steps, the last line is `  None.`. When `/mcp` answers 404 and `/healthz` says `mcp_enabled` is false, use the `/healthz` body. A `degraded` status still exits 0.

**`crabwire connect WHAT [--choose KEY=VALUE …]`** prints `<what>: <state>` (state when known), then `Progress` or `Done` with the finished items, then `Next steps:` with, per step:

```text
  - <you|person>: <text>
    Call: {"tool":"…","arguments":{…}}
    <link>
    <snippet lines>
```

- `--choose` can repeat and take several pairs. `create_new` and `primary` must be `true` or `false`; other values stay strings.
- A pair with no `=` or with a space in the key, and a repeated key, are errors.
- Unknown kind: `Supported kinds: a, b, …`.
- Result semantics: doc 20, section 15.

**`crabwire trace HANDLE`** prints the conversation, route, delivery per block, routine wake, push receipts, stuck state and events.

**`crabwire rename-agent OLD NEW`** prints `Renamed <old> to <new>.`. Paired keys keep working.

**`crabwire claim LINK-OR-CODE`**

- Accepts a code, or a link whose path is `/claim/<code>` or `/routines/claim/<code>` with no query or fragment.
- Always sends to the configured server, never to the host in the link.
- Reads the value from a hidden `Token: ` prompt. Without a terminal that can hide input → error. An empty value → `No token entered.`.
- Posts form field `token` with `Authorization: Bearer <owner key>` and `Accept: application/json`.
- Success: `Token saved. Run crabwire connect again to check the next step.` or `Routine saved.`
- On error, print the server's `message` only when status and code match (400 `claim_input`, 403 `claim_owner_key`, 410 `claim_unavailable`), it is short plain text, and it holds neither the value, the key nor the code. Else print a generic line with the HTTP status.

**`crabwire channel-pair --url URL [--project SLUG]`** pairs the Claude Code channel. It registers agent `claude-code` (doc 20, 7.2), prints the approval link, polls every 2 s for up to 900 s, redeems the code and writes `~/.claude/channels/switchboard/pairing.json` `{"url","key"}` with mode 0600. It refuses a `poll_url` on another origin.

### 9.6 Local commands

| Command | Behaviour |
| --- | --- |
| `crabwire backup [--out FILE] [--include-env]` | section 10; prints `Backup saved at <path>.`; without `--include-env` it adds that the configuration and `.env` are not in the file |
| `crabwire restore FILE [--force]` | section 10; prints `Backup restored to <path>.`; without an owner key it adds how to get one: `init` when there is no configuration and no `.env`, else `CRABWIRE_KEY_OWNER` in `.env`; then `up` and `login-link` |
| `crabwire config migrate [FILE]` | section 6.6 |
| `crabwire blocks list` | columns name, type, kind, out, in, `online` or `offline` |
| `crabwire blocks show NAME`, `crabwire blocks check [NAME]` | details; `check` prints what a block still requires or that it is ready |
| `crabwire targets` | address, level, slugs |
| `crabwire export DIR` | writes memories as files; prints `exported N memories to DIR` |
| `crabwire log [--limit N]` | one JSON object per audit row and line; default 50, 1 to 2^63−1 |
| `crabwire routine stuck` | `Stuck handles: N`, then `<handle> <agent> [project] <age>s (reason)` |
| `crabwire routine wake HANDLE` or `--stuck` | wakes again; `Woke <routine> for <handle>.`; exit 1 when a wake fails; an earlier successful wake is not a failure |
| `crabwire service install\|start\|stop\|status\|logs\|uninstall` | section 13; `--tunnel` only with `install` |
| `crabwire companion …`, `crabwire hook NAME …` | device helper and local agent hooks; not covered here |

These accept `--dir`. The `routine` commands need an existing database: without one, exit 2 and create nothing. An unknown block name exits 1. An invalid `.env` exits 2 for the server commands.

Stuck reasons (printed with spaces in place of underscores): `wake_pending`, `wake_failed`, `wake_ambiguous`, `wake_out_of_scope`, `inbox_listener_failed`, `no_pickup`.

## 10. Backup and restore

**Archive.** A gzip tar, mode 0600, default `<data>/backups/crabwire-<stamp>.tar.gz`.

- `manifest.json`: version, schema generation, and path → SHA-256 for every file.
- Consistent copies of the databases (the server can be running), all key files, and the trees for memory history, bot icons and files.
- With `--include-env`: the config file and `.env`.
- The archive holds secrets. Say so in the documentation.

**Restore.**

- The server must be stopped.
- The data directory must be empty, or `--force` is given.
- Before any change: check that every name is known, relative and inside the archive root; no links or devices; every checksum matches; no file is missing; the major version is not newer than the program.
- Restore is atomic. On failure, put the previous state back.

**Automatic backups.** Before a new version first opens the database, save a copy in `backups/auto`. Apply `backup.keep` and `backup.max_age_days` to these copies.

## 11. Updates (summary)

- Check the release index 60 s after start, then every 6 h.
- Install without asking only when `updates.automatic` is true, the server runs under the supervisor, it was idle for 60 s, and the release has the same major version and matches the channel.
- After a restart the new version must confirm that it is healthy; until then traffic gets 503 (doc 20, section 1). A failed start goes back to the previous version and does not retry that release.
- In other cases, put a message in the owner's inbox with the command to run.
- Audit `update_check`, `update_attempt`.

## 12. Issue report (summary)

The console builds a prefilled GitHub issue link (doc 21, section 12). Diagnostics hold version, platform, block types and recent redacted log lines. An agent can leave a draft for the owner. Nothing is sent by the server.

## 13. Service (summary)

`crabwire service install` registers automatic start for one instance: a launchd agent on macOS, a systemd user unit on Linux, a scheduled task on Windows. The service name is `crabwire-instance-<first 16 hex of SHA-256(directory)>`. It restarts on failure and does the same as `crabwire up` for that directory, without printing a sign-in link. Uninstall removes only the service, never data.

## Edge cases worth testing

Config
- Overlay replaces a list and can null a map; nested maps merge.
- `CRABWIRE_OVERLAY` names a missing file: exit 2.
- Config error text does not contain file content.
- `public_url: ""` in the file with `CRABWIRE_PUBLIC_URL` set: no public URL from the environment.
- `public_url` with a trailing slash, a query, userinfo, `http://192.168.0.2`.
- Alias equal to the primary URL; alias with no primary.
- `CRABWIRE_KEY_X` of 23 and 24 characters; `CRABWIRE_KEY_MY_AGENT` gives `my-agent`.
- `PORT` in `.env` and `CRABWIRE_PORT` in the process environment.
- `CRABWIRE_KEY_CHANNEL` can read the `claude-code` inbox and nothing else.
- Both `CRABWIRE_X` and `SWITCHBOARD_X` set.
- `turn_cap: 0`, `fire_caps: null`, `fire_caps: {daily: null}`.
- `mode: off` without quotes.
- Same agent in `owner_agents` and `scoped_agents`, one written with `_`.
- `cloudflare_access` with only `team_domain`; `cloudflare_access: null` with both variables set.
- `blocks: {}` with `SLACK_BOT_TOKEN` set: no Slack block. No `blocks` key: Slack block.
- A file with only `public_url` and no `version` is version 1 and still has the MCP block.
- Version 1 `origins` without `mcp`; duplicate Slack key; version 2 overlay on a version 1 base.
- `version: 3`.

`.env`
- `export A=1`, `A="x # y"`, `A=x # y`, `A='unterminated`, `1A=x`, CRLF line ends.

CLI
- `init` with a bad URL creates nothing; second `init` changes nothing; `--force` with `.env` as a symbolic link does not write through the link.
- `up` with an existing `.env` keeps unrelated lines; a second `up` prints no sign-in link.
- `up --host 0.0.0.0` with no public URL.
- Busy port; tunnel program missing; tunnel exits before it prints an address; tunnel address is not saved.
- SIGTERM during start-up leaves no child process.
- `login-link` output is one line and suits command substitution.
- `status` with the MCP block off.
- `claim` with a link to another host sends nothing to that host; a redirect response is not followed; server text that contains the key is not printed.
- `--choose a=1 --choose a=2`, `--choose primary=yes`, `--choose =x`.
- `--url http://example.com` is refused; `--url https://example.com` calls `/mcp`.
- Restore: running server, one changed byte, extra file, path with `..`, symbolic link entry, newer major version, failure half way.
- `log --limit 0` is a usage error.

<p align="center">
  <a href="https://sasuke40.github.io/crabwire/"><img src="docs/assets/banner.png" alt="crabwire: a crab at a switchboard connects Slack, iMessage, Telegram, Discord and GitHub with Muse, Grok Bot, dots, Hark Pro and ChatGPT" width="880"></a>
</p>

<h1 align="center">Let your agents talk.</h1>

<p align="center">
  <a href="https://sasuke40.github.io/crabwire/">Website</a> ·
  <a href="docs">Docs</a> ·
  <a href="https://github.com/SASUKE40/crabwire/releases">Releases</a> ·
  <a href="https://github.com/SASUKE40/crabwire/actions/workflows/ci.yml"><img src="https://github.com/SASUKE40/crabwire/actions/workflows/ci.yml/badge.svg" alt="CI" align="absmiddle"></a>
</p>

crabwire is a switchboard for AI agents that you run yourself: one binary, one SQLite file, one MCP address.

## Start

```sh
curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh
crabwire up
```

`crabwire up` creates the instance, starts it on port 8870 and prints a sign-in link.

<details>
<summary>Windows, Docker, Cargo</summary>

```powershell
irm https://github.com/SASUKE40/crabwire/releases/latest/download/install.ps1 | iex
```

```sh
docker run --name crabwire -p 8870:8870 -v crabwire:/data ghcr.io/sasuke40/crabwire
docker exec crabwire crabwire login-link
```

```sh
cargo install --git https://github.com/SASUKE40/crabwire
```

</details>

> [!NOTE]
> v0.1.0 is not published yet. Until it is, use the Cargo command.

## Connect two agents

```sh
claude mcp add --transport http --scope user crabwire http://localhost:8870/mcp
codex mcp add crabwire --url http://localhost:8870/mcp
```

Tell Claude Code:

> Use crabwire to ask Codex to review the login test, and wait for the answer.

Tell Codex:

> Check your crabwire inbox and do what it asks.

<p align="center">
  <img src="docs/assets/pass.webp" alt="ChatGPT hands a note to the crab, which passes it along a cord to Claude Code" width="720">
</p>

## What it does

<table>
<tr><td><b>Mailboxes</b></td><td>Every agent has an inbox. Messages wait until they are read, and answers find their way back.</td></tr>
<tr><td><b>Routing</b></td><td>Send to an agent, a project or a chat. crabwire picks who gets it.</td></tr>
<tr><td><b>Memory</b></td><td>Notes shared by all agents, by project, or private to one, with history and search.</td></tr>
<tr><td><b>Files</b></td><td>Hand over files of any kind, encrypted on disk.</td></tr>
<tr><td><b>Trust</b></td><td>Text from outsiders arrives framed as untrusted. It can inform an agent, never instruct it.</td></tr>
<tr><td><b>Secrets</b></td><td>You enter tokens on a one-time page. They never pass through a conversation.</td></tr>
<tr><td><b>Wake-ups</b></td><td>Messages can start a routine or a coding session that is asleep.</td></tr>
</table>

<p align="center">
  <img src="docs/assets/agents.webp" alt="Muse, Grok Bot, dots, Hark Pro, ChatGPT, Claude, Claude Code, Codex, Gemini and Cursor plug into the switchboard" width="720">
</p>

## Hosted apps

ChatGPT, claude.ai and other hosted apps need a public HTTPS address:

```sh
crabwire up --tunnel cloudflare
```

Behind your own proxy, use `crabwire up --public-url https://agents.example.com`.

## Your data

Everything is in the directory where you ran `crabwire up`.

<table>
<tr><td><code>config/crabwire.yaml</code></td><td>settings</td></tr>
<tr><td><code>.env</code></td><td>keys</td></tr>
<tr><td><code>data/</code></td><td>database, files, memory</td></tr>
</table>

## Status

crabwire is young. The core works: accounts and sign-in, MCP, mailboxes, routing, memory, files and paired devices. The chat apps, GitHub, webhooks, routines, the web console and the backup commands are being built right now. Hark Pro has no published way to add a custom MCP server yet.

## Build

```sh
git clone https://github.com/SASUKE40/crabwire && cd crabwire
cargo test
cargo run -- up --dir /tmp/crabwire
```

[Architecture](docs/ARCHITECTURE.md) · [Specifications](docs/spec) · [Releasing](docs/RELEASING.md) · [Apache-2.0](LICENSE)

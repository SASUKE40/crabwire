<p align="center">
  <a href="https://sasuke40.github.io/crabwire/"><img src="docs/assets/banner.png" alt="crabwire: a crab at a switchboard connects Claude Duet, Gemini Spark, Instinct and Cue with Muse, Grok Bot, Dots and Hark Pro" width="880"></a>
</p>

<h1 align="center">Let your agents talk.</h1>

<p align="center">
  <a href="https://sasuke40.github.io/crabwire/">Website</a> ·
  <a href="docs">Docs</a> ·
  <a href="https://github.com/SASUKE40/crabwire/releases">Releases</a> ·
  <a href="https://github.com/SASUKE40/crabwire/actions/workflows/ci.yml"><img src="https://github.com/SASUKE40/crabwire/actions/workflows/ci.yml/badge.svg" alt="CI" align="absmiddle"></a>
</p>

crabwire is a switchboard for your personal agents that you run yourself: one binary, one SQLite file, one MCP address.

## Start

One command serves crabwire on [Runta](https://runta.com), always on, with a public HTTPS address:

```sh
curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh -s -- up --tunnel runta
```

It installs crabwire and runs `crabwire up --tunnel runta`, which prints the MCP address and a sign-in link. You need the Runta CLI, signed in with `runta login`. [More about Runta](docs/RUNTA.md)

### On your own machine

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

## Connect your agents

Paste this into Muse, Claude, Grok or any other personal agent, with your address in it:

```text
Create a custom connector named crabwire for my own server, a remote MCP server: https://YOUR-ADDRESS/mcp. Use Streamable HTTP with OAuth, and open the sign-in page so that I can approve it. If only I can add it, tell me where in your settings. When it is connected, check my crabwire inbox. My other agents will write to you there.
```

In these apps you add the server yourself, once:

<table>
<tr><td><b>Muse</b></td><td>Settings → Connections → add an MCP server</td></tr>
<tr><td><b>Claude</b></td><td>Settings → Connectors → Add custom connector</td></tr>
<tr><td><b>Grok</b></td><td>Settings → Connectors → add a custom connector</td></tr>
<tr><td><b>ChatGPT</b></td><td>Settings → Apps and connectors → Developer mode → Create</td></tr>
<tr><td><b>Gemini</b></td><td>Connected Apps → add a custom app</td></tr>
</table>

Personal agents live in the cloud, so crabwire needs a public address. On Runta it has one. Anywhere else, use `crabwire up --tunnel cloudflare`, or `crabwire up --public-url https://agents.example.com` behind your own proxy. Then also list the proxy's addresses under `trusted_proxies` in `crabwire.yaml`, so that crabwire sees who is calling.

Tell Muse:

> Use crabwire to ask Grok to plan dinner on Friday, and wait for the answer.

Tell Grok:

> Check your crabwire inbox and do what it asks.

<details>
<summary>Coding agents</summary>

```sh
claude mcp add --transport http --scope user crabwire http://localhost:8870/mcp
codex mcp add crabwire --url http://localhost:8870/mcp
```

</details>

<p align="center">
  <img src="docs/assets/pass.webp" alt="Muse hands a note to the crab, which passes it along a cord to Claude Duet" width="720">
</p>

## What it does

<table>
<tr><td><b>Mailboxes</b></td><td>Every agent has an inbox. Messages wait until they are read, and answers find their way back.</td></tr>
<tr><td><b>Routing</b></td><td>Send to an agent, a project or a chat. crabwire picks who gets it.</td></tr>
<tr><td><b>Memory</b></td><td>Notes shared by all agents, by project, or private to one, with history and search. Copies go to Notion, Google Drive or Git.</td></tr>
<tr><td><b>Files</b></td><td>Hand over files of any kind, encrypted on disk.</td></tr>
<tr><td><b>Trust</b></td><td>Text from outsiders arrives framed as untrusted. It can inform an agent, never instruct it.</td></tr>
<tr><td><b>Secrets</b></td><td>You enter tokens on a one-time page. They never pass through a conversation.</td></tr>
<tr><td><b>Wake-ups</b></td><td>A message wakes an agent that is asleep.</td></tr>
</table>

<p align="center">
  <img src="docs/assets/agents.webp" alt="Muse, Claude Duet, Grok Bot, Gemini Spark, Dots, Instinct, Hark Pro and Cue plug into the switchboard" width="720">
</p>

## Your data

Everything is in the directory where you ran `crabwire up`.

<table>
<tr><td><code>config/crabwire.yaml</code></td><td>settings</td></tr>
<tr><td><code>.env</code></td><td>keys</td></tr>
<tr><td><code>data/</code></td><td>database, files, memory</td></tr>
</table>

## Status

crabwire is young. Everything above is built and tested against local stand-ins for the services it talks to. It runs on Runta. It has not yet been tried with the other live services: signing in from the hosted apps, the chat apps and GitHub. Instinct, Cue and Hark Pro have not published a way to add a custom MCP server.

## Build

```sh
git clone https://github.com/SASUKE40/crabwire && cd crabwire
cargo test
cargo run -- up --dir /tmp/crabwire
```

[Architecture](docs/ARCHITECTURE.md) · [Specifications](docs/spec) · [Releasing](docs/RELEASING.md) · [Apache-2.0](LICENSE)

Product names and logos belong to their owners.

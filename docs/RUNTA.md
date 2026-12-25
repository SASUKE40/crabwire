# crabwire on Runta

[Runta](https://runta.com) gives crabwire a small computer in the cloud with a public HTTPS address.

## Start

```sh
npm install -g @runta/runta-cli    # macOS: brew install runta-dev/tap/runta
runta login                        # or: export RUNTA_TOKEN=rt...
curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/install.sh | sh -s -- up --tunnel runta
```

With crabwire installed, that is `crabwire up --tunnel runta`. Without installing it here, use `runta.sh`:

```sh
curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/runta.sh | sh
```

It prints the MCP address, a sign-in link and a message to paste into your agents. For a new link:

```sh
runta exec crabwire -- crabwire login-link --dir /var/lib/crabwire
```

## What you get

<table>
<tr><td><b>Runtime</b></td><td><code>crabwire</code>, 1 vCPU, 1024 MiB</td></tr>
<tr><td><b>Price</b></td><td>about $50 a month when always awake (<a href="https://runta.com/pricing">Runta's prices</a>, December 2026)</td></tr>
<tr><td><b>Address</b></td><td><code>https://8870-&lt;runtime id&gt;.runta.dev</code>, MCP at <code>/mcp</code></td></tr>
<tr><td><b>Data</b></td><td><code>/var/lib/crabwire</code>, on the disk of the runtime</td></tr>
<tr><td><b>Service</b></td><td>systemd unit <code>crabwire</code>; without systemd, a script that restarts crabwire after a crash</td></tr>
</table>

Set variables for `sh`, not for `curl`:

```sh
curl -fsSL https://github.com/SASUKE40/crabwire/releases/latest/download/runta.sh | RUNTA_NAME=hub RUNTA_MEMORY=2048 sh
```

`RUNTA_NAME`, `RUNTA_CPUS`, `RUNTA_MEMORY` and `RUNTA_IDLE_TIMEOUT` describe a new runtime. `CRABWIRE_VERSION` picks a release.

For your own domain, set `public_url` in `/var/lib/crabwire/config/crabwire.yaml`.

All callers can seem to come from one address, because Runta's proxy is in front of crabwire. Wrong keys from that address are blocked for a while; valid keys always work. If you know the addresses of the proxy, list them under `trusted_proxies` in the same file.

## Update

Run `crabwire up --tunnel runta` again, with the same `RUNTA_NAME`. Data, keys and address stay.

## Backup

```sh
runta checkpoint create crabwire crabwire-backup --wait
runta shutdown crabwire
runta checkpoint restore crabwire-backup crabwire-2 --publish 8870/https --wait
```

Shut the old runtime down before you restore, and never run both. They share the same chat accounts and queued work, so messages could be answered and jobs run twice.

A checkpoint holds the keys too. A restored runtime has a new address: run the script with `RUNTA_NAME=crabwire-2` to set it.

## Sleep

```sh
runta shutdown crabwire
runta boot crabwire
```

If the script said that the runtime has no systemd, run the script instead of `runta boot`.

With `RUNTA_IDLE_TIMEOUT=600`, a new runtime sleeps after 600 seconds without web requests and wakes on the next one. While it sleeps, timers do not run, chat connections such as Slack and Discord are closed, and waiting agents get no answer; that is why it is off by default.

## Remove

```sh
runta rm crabwire
```

This deletes the data. Checkpoints stay until `runta checkpoint rm`.

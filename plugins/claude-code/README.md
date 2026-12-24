# SwB for Claude Code

Brings messages from your SwB server into a running Claude Code session and lets the session answer them. It also
reports the state of the session to an SwB companion on the same computer, if one runs there.

## Set up

1. Install `crabwire` and make sure that it is on your `PATH`.
2. Run `crabwire channel-pair --url https://YOUR-SERVER` and approve the link it prints.
3. In Claude Code, add this repository as a marketplace and run `/plugin install swb@swb`. Leave the URL and the key
   empty when you have paired.
4. Start a session with `claude --dangerously-load-development-channels plugin:swb@swb`.

Without pairing you can enter a server URL and a key in the plugin's settings. Messages then arrive, but the `reply`
tool is not offered; answer through the SwB MCP server.

Session reports need no settings. Without a companion the hooks do nothing.

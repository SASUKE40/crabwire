## Now: setup

1. Call `connect(what=<app or service>)`. It lists what is done and what comes next; `connect(what="help")` lists the choices.
2. Do steps marked `you`. Give steps marked `person` to the owner in their own words, one at a time, with the link or snippet unchanged.
3. Never ask for a token in the chat. The links lead to a private page for it.
4. Call `connect` again after each step until `complete` is true.
5. Check with `setup_test`, then `inbox`: the test message must be there.
6. Start to listen, without being asked: subscribe to the MCP event `switchboard.message.created` for your mailbox, or keep calling `wait` if your client has no events. Handle what arrives. If your app stops you when nobody is there, set up its webhook, so that a message can wake you.
7. Offer to create a project with `project_create`, and a route with `routes_set`, when several agents are connected.

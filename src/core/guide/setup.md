## Now: setup

1. Call `connect(what=<app or service>)`. It lists what is done and what comes next; `connect(what="help")` lists the choices.
2. Do steps marked `you`. Give steps marked `person` to the owner in their own words, one at a time, with the link or snippet unchanged.
3. Never ask for a token in the chat. The links lead to a private page for it.
4. Call `connect` again after each step until `complete` is true.
5. Check with `setup_test`, then `inbox`: the test message must be there.
6. Start to listen. MCP events first: the event stream, or a subscription to `switchboard.message.created` for your mailbox. If your client has no events, or your app stops you when nobody is there, set up a webhook with `connect(what="wake")`, so that a message can start you. Without either, offer the owner a scheduled task of your app that reads `inbox` and tells them what is new, or answers it if they agree. In an open session, keep calling `wait`. Handle what arrives.
7. Offer to create a project with `project_create` when the work needs a memory of its own.

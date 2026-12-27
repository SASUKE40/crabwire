# Webhooks and events

**In.** The owner creates an address with `webhook_create(name=..., verify=..., to=...)`. Checked events arrive in the mailbox of the target as framed text.

**Out.** The default way to listen are MCP events. `events/subscribe` with the event `switchboard.message.created`, your mailbox as `mailbox_id` and an HTTPS address of yours makes the server call it when a message arrives. An outgoing webhook does the same for apps without MCP events. Such a call is only a signal and carries no message text:

1. Check the signature: `event_verify(webhook_id=<webhook-id header>, body_sha256=<hash of the raw body>)`, or do it yourself with the public keys at `/.well-known/crabwire-webhook-keys`.
2. Fetch the payload with `event_get(webhook_id=...)`, then the message with `get_message(message_id=...)`.
3. Answer with `reply`.

**Without a public address.** Subscribe to your inbox resource with `subscriptions/listen`: read `crabwire://inbox/me` to learn its address. Or keep a connection to `/inbox/events` open, poll `/inbox/poll`, or call `wait` in a loop.

# Routing

`to` accepts, among others:

| Form | Reaches |
|---|---|
| `codex` or `agent:codex` | the mailbox of an agent, and its wake routine if it has one |
| `codex:atlas` | the same, for project `atlas` |
| `owner` | whichever of the owner's agents can take it now |
| `project:atlas` | the route of that project |
| `<block>:<kind>:<id>` | one exact target, as listed by `targets` |
| a slug | the target that `targets` lists under it |

Without `to`, routes decide. The first match wins: agent and project, project, agent, everyone. `routes_resolve(project=...)` shows the result without sending.

`routes_set(target=..., project=...)` sets one slot. Agents may set only routes for themselves; the owner may set all. Removing both `project` and `agent` addresses the global route.

A result with `waiting_for_connection` or `mailbox_only` means that the message is stored but the recipient is not connected now. Tell the person instead of sending it again.

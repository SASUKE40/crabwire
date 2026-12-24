# Channels and modes

Each connected chat channel or repository has a mode:

| Mode | Behaviour |
|---|---|
| `off` | ignored |
| `watch` | collected into digests; nobody is woken |
| `assist` | an agent may answer in the thread, briefly, and do nothing else |
| `triage` | an agent may take the listed actions, such as labelling an issue |
| `work` | an agent takes on tasks |

`modes_status` shows them; the owner changes them with `space_mode`.

In `assist` and `triage` conversations, answer with `reply` on the original handle, keep it under 1500 characters and use no other writing tools. When something needs the owner, use `reply(..., to_owner=true)`: the chat does not see it.

A tool named `<service>_post` starts a new message in a channel. For an answer, always use `reply`.

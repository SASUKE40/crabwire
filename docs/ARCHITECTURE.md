# Architecture

crabwire is a self-hosted switchboard for AI agents, written in Rust from a specification: one binary, one SQLite database, no other services.

## Clean-room rule

Behaviour comes from `docs/spec/`, written by people and agents who read the original and who write no code here, and
from black-box recordings of a running original. Anyone who writes code here must not open the original's source,
its tests, or an installed copy of the package. Descriptions, guides and messages are our own words; only strings the
spec marks as matched by clients are literal.

## Layout

| Path | Content |
|---|---|
| `src/types.rs` | shared vocabulary: `Caller`, `Trust`, `Provenance`, `Sender`, `Target`, `ToolOutput` |
| `src/app.rs` | `App`: config, store, keys, HTTP clients, blocks and the state of each module |
| `src/bus.rs` | in-process change events; receivers re-read the store |
| `src/text.rs` | trust frames; the only code that builds or removes them |
| `src/core/` | provider-neutral core; one file per topic; `core::call` dispatches tools |
| `src/blocks/` | one module per integration behind the `Block` trait |
| `src/mcp/` | MCP transport, tool registry, events, tasks |
| `src/http/` | router, guard, OAuth server, owner sign-in, inbox over HTTP, console API and assets |
| `src/companion_server/` | server side of the companion protocol |
| `src/companion/` | the companion program itself |
| `src/cli/` | command line |
| `web/` | owner console (plain HTML, CSS and JavaScript modules, embedded in the binary) |

## Rules

- The core never names a provider; blocks reach it only through `core::*` functions and never call each other.
- Every tool call goes through `mcp::call_tool`: schema check, policy, dispatch.
- Handlers read and write through `Store::with` and `Store::tx`. Never hold the guard across an await, and never call
  `with` or `tx` inside another `with` or `tx` (the lock is not re-entrant).
- Every module owns its tables and declares them in its `SCHEMA`. Other modules use its functions, not its tables.
- Times are Unix seconds (`f64`) in the database and `util::iso` in JSON unless the spec says otherwise.
- Requests to addresses that other people choose use `app.net.public`; fixed provider APIs use `app.net.api`.
- Provider base URLs are read from an `api_url` setting of the block (undocumented default: the real one) so that tests
  can point them at a local server.
- Secrets are sealed with `app.sealer` and never appear in logs, audit rows or error messages.
- An error's message is written for the person or agent who must act on it, and says what to do next.

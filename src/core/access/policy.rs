//! What role each tool needs. A tool that is not in these tables is refused.

use crate::{app::SharedApp, mcp::registry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The unrestricted owner, or an agent with a one-time approval.
    Owner,
    /// The owner and these agents.
    Agents(&'static [&'static str]),
    /// Any signed-in caller. The tool itself limits it to the caller's own data: grants for memory, participation
    /// for conversations and files, authorship for changes to entries.
    Any,
}

pub fn role(app: &SharedApp, tool: &str) -> Option<Role> {
    core_role(tool).or_else(|| {
        let block = registry::block_for(app, tool)?;
        let action = tool.strip_prefix(&format!("{}_", block.cfg().name)).unwrap_or(tool);
        block_role(&block.cfg().kind, action)
    })
}

fn core_role(tool: &str) -> Option<Role> {
    Some(match tool {
        "project_create" | "project_update" | "webhook_keys" => Role::Owner,
        "login_link" | "visibility_set" | "message_trace" | "connect_code" | "agent_rename" => Role::Owner,
        "companion_code" | "companion_list" | "companion_grant" | "companion_invoke" => Role::Owner,
        "send" | "reply" | "status" | "result" | "cancel" | "setup_test" => Role::Any,
        "inbox" | "wait" | "inbox_ack" | "get_message" => Role::Any,
        "memory_write" | "memory_sync" | "memory_delete" | "memory_move" | "memory_restore" => Role::Any,
        "memory_search" | "memory_read" | "memory_list" | "memory_history" | "context_pack" => Role::Any,
        "project_list" | "targets" => Role::Any,
        "file_upload" | "file_upload_url" | "files_list" | "file_read" | "file_url" | "file_delete" => Role::Any,
        "secrets_get" | "connect" | "report_issue" | "crabwire_guide" | "more_tools" | "switchboard_status" => {
            Role::Any
        }
        "event_get" | "event_verify" => Role::Any,
        _ => return None,
    })
}

fn block_role(kind: &str, action: &str) -> Option<Role> {
    Some(match (kind, action) {
        ("webhook", "create" | "list" | "rotate" | "revoke" | "test") => Role::Owner,
        ("github", "status" | "sink_secret") => Role::Owner,
        ("github", "label" | "comment" | "open_issue" | "link_duplicate" | "notify_owner" | "reply") => Role::Any,
        ("claude-routine", "routine_pickup") => Role::Any,
        ("slack", "sink_secret") => Role::Owner,
        (
            "slack",
            "workspaces" | "channels" | "search" | "history" | "thread" | "watched" | "events" | "personas" | "react"
            | "request_write" | "write_requests",
        ) => Role::Any,
        ("slack" | "discord" | "telegram" | "matrix" | "lark", "post") => Role::Any,
        ("wechat" | "imessage", "reply") => Role::Any,
        ("capy", "list" | "captain_digest" | "captains" | "status" | "reply" | "result") => Role::Any,
        (_, "cloud_session_register") => Role::Any,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every tool of the published interface has a role, so none is refused by accident.
    #[test]
    fn covers_the_interface() {
        let tools: Vec<serde_json::Value> =
            serde_json::from_str(include_str!("../../../tests/fixtures/tools-interface.json")).unwrap();
        let blocks =
            ["webhook", "github", "slack", "discord", "telegram", "matrix", "lark", "wechat", "imessage", "capy"];
        for tool in tools.iter().filter_map(|t| t["name"].as_str()) {
            let of_block = blocks.iter().find_map(|b| block_role(b, tool.strip_prefix(b)?.strip_prefix('_')?));
            let found = core_role(tool).or(of_block).or(block_role("claude-routine", tool));
            assert!(found.is_some(), "{tool} has no role");
        }
        assert_eq!(core_role("nope"), None);
        assert_eq!(block_role("webhook", "nope"), None);
    }
}

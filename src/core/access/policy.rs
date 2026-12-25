//! What role each tool needs. A tool that is not in these tables is refused.

use crate::{app::SharedApp, mcp::registry};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// The unrestricted owner, or an agent with a one-time approval.
    Owner,
    /// Anyone, but others than the owner only for their own `agent` argument.
    OwnRoute,
    /// Anyone may call it without arguments to read; changing something is for the owner.
    OwnerToSet,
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
        "webhook_keys" | "space_mode" | "chat_main_set" => Role::Owner,
        "project_create" | "project_update" | "project_sync" => Role::Owner,
        "memory_promote" | "memory_settings" | "memory_export" | "memory_import" => Role::Owner,
        "memory_backup_status" | "memory_backup_configure" | "memory_backup_now" | "memory_backup_restore" => {
            Role::Owner
        }
        "login_link" | "visibility_list" | "visibility_set" | "message_trace" => Role::Owner,
        "connect_code" | "connect_list" | "connect_revoke" | "agent_rename" => Role::Owner,
        "companion_code" | "companion_list" | "companion_grant" | "companion_invoke" | "companion_revoke" => {
            Role::Owner
        }
        "routes_set" | "routes_remove" => Role::OwnRoute,
        "send" | "agent_send" | "reply" | "status" | "result" | "cancel" | "setup_test" => Role::Any,
        "inbox" | "wait" | "inbox_ack" | "get_message" => Role::Any,
        "memory_write" | "memory_create" | "memory_str_replace" | "memory_insert" | "memory_sync" => Role::Any,
        "memory_delete" | "memory_move" | "memory_rename" | "memory_restore" => Role::Any,
        "memory_search" | "memory_read" | "memory_list" | "memory_view" | "memory_history" | "memory_summary"
        | "memory_level" | "context_pack" => Role::Any,
        "project_list" | "routes_list" | "routes_resolve" | "targets" => Role::Any,
        "file_upload" | "file_upload_url" | "files_list" | "file_read" | "file_url" | "files_bundle"
        | "file_delete" => Role::Any,
        "files_settings" => Role::OwnerToSet,
        "modes_status" | "chat_main" => Role::Any,
        "secrets_get" | "connect" | "report_issue" | "crabwire_guide" | "switchboard_status" => Role::Any,
        "event_get" | "event_verify" => Role::Any,
        "muse_hook_setup" | "muse_hook_test" | "muse_hook_status" | "muse_hook_revoke" => Role::Any,
        _ => return None,
    })
}

fn block_role(kind: &str, action: &str) -> Option<Role> {
    Some(match (kind, action) {
        ("webhook", "create" | "list" | "rotate" | "revoke" | "test") => Role::Owner,
        ("github", "status" | "sink_secret") => Role::Owner,
        ("github", "label" | "comment" | "open_issue" | "link_duplicate" | "notify_owner" | "reply") => Role::Any,
        ("claude-routine", "routine_add" | "routine_remove") => Role::Owner,
        ("claude-routine", "routine_register") => Role::Agents(&["claude"]),
        ("claude-routine", "routine_list" | "routine_pickup") => Role::Any,
        ("slack", "sink_secret") => Role::Owner,
        (
            "slack",
            "workspaces" | "channels" | "search" | "history" | "thread" | "watched" | "events" | "personas" | "targets"
            | "wait" | "react" | "request_write" | "write_requests",
        ) => Role::Any,
        ("discord" | "telegram" | "matrix" | "lark", "provision") => Role::Owner,
        ("slack" | "discord" | "telegram" | "matrix" | "lark", "post" | "status") => Role::Any,
        ("wechat" | "imessage", "status" | "reply") => Role::Any,
        (
            "capy",
            "list" | "captain_digest" | "captains" | "delegate" | "wait" | "inbox" | "reply" | "status" | "result"
            | "cancel",
        ) => Role::Any,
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

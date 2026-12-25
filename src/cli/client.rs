//! Commands that talk to a running server (docs/spec/22-config-cli.md section 9.5).

use super::Command;
use crate::{Error, Result};
use serde_json::{Map, Value, json};
use server::Server;

mod claim;
mod server;
mod show;

pub use show::stuck as stuck_line;

pub async fn run(cmd: Command) -> Result<i32> {
    match cmd {
        Command::LoginLink(remote) => {
            let link = Server::find(&remote)?.call("login_link", json!({})).await?;
            let url = link["url"].as_str().filter(|u| !u.is_empty() && !u.contains(char::is_whitespace));
            println!("{}", url.ok_or_else(|| Error::upstream("The server sent no sign-in link."))?);
        }
        Command::Status(remote) => print!("{}", show::status(&status(&Server::find(&remote)?).await?)),
        Command::Connect { what, choose, remote } => {
            let choose = choices(&choose)?;
            let answer = Server::find(&remote)?.call("connect", json!({"what": what, "choose": choose})).await?;
            if answer["what"] == "unknown" {
                return Err(Error::not_found(format!("Supported kinds: {}", show::list(&answer["kinds"]))));
            }
            print!("{}", show::connect(&answer));
        }
        Command::Trace { handle, remote } => {
            let trace = Server::find(&remote)?.call("message_trace", json!({"conversation": handle})).await?;
            print!("{}", show::trace(&trace));
        }
        Command::RenameAgent { old, new, remote } => {
            let done = Server::find(&remote)?.call("agent_rename", json!({"old": old, "new": new})).await?;
            let name = |key: &str, typed: &str| done[key].as_str().unwrap_or(typed).to_string();
            println!("Renamed {} to {}.", name("old", &old), name("new", &new));
        }
        Command::Claim { link, remote } => println!("{}", claim::run(&Server::find(&remote)?, &link).await?),
        _ => return Err(Error::internal("this is not a client command")),
    }
    Ok(0)
}

/// With the MCP block off there is no tool to ask, but the health page has the same facts.
async fn status(server: &Server) -> Result<Value> {
    match server.call("switchboard_status", json!({})).await {
        Err(e) if e.code == server::NO_MCP => {
            let health = server.health().await?;
            if health["mcp_enabled"] == false { Ok(health) } else { Err(e) }
        }
        answer => answer,
    }
}

/// `KEY=VALUE` pairs as the `choose` argument.
fn choices(pairs: &[String]) -> Result<Map<String, Value>> {
    let mut out = Map::new();
    for pair in pairs {
        // The pair is not repeated: someone may have pasted a token.
        let (key, value) = pair
            .split_once('=')
            .filter(|(key, _)| !key.is_empty() && !key.contains(char::is_whitespace))
            .ok_or_else(|| Error::invalid("--choose takes KEY=VALUE pairs, such as --choose agent=codex."))?;
        let value = match (key, value) {
            ("create_new" | "primary", "true") => true.into(),
            ("create_new" | "primary", "false") => false.into(),
            ("create_new" | "primary", _) => return Err(Error::invalid(format!("{key} must be true or false."))),
            _ => Value::from(value),
        };
        if out.insert(key.into(), value).is_some() {
            return Err(Error::invalid(format!("--choose has {key} twice.")));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests;

//! Calls into the rest of the core. Tests answer them with [`fake::Fake`], so chat behaviour is tested on its own.

use crate::{
    Result,
    app::SharedApp,
    blocks::Reply,
    core::{
        access,
        conversations::{self, Conversation},
        files::FileRef,
        inbox,
        messaging::{self, Inbound, Mail},
        projects, routes, targets, visibility,
    },
    types::*,
};
use serde_json::{Map, Value};

/// The route that applies, and whether it belongs to the project rather than to the whole instance.
#[derive(Debug, Clone)]
pub struct Route {
    pub to: String,
    pub of_project: bool,
}

macro_rules! faked {
    ($app:expr, |$f:ident| $answer:expr) => {
        #[cfg(test)]
        if let Some($f) = $app.chat.fake.lock().unwrap().as_mut() {
            return $answer;
        }
    };
}

pub async fn targets(app: &SharedApp) -> Result<Vec<Target>> {
    faked!(app, |f| Ok(f.targets.clone()));
    Ok(targets::all(app, false).await?.0)
}

/// Address of a target somebody named.
pub async fn resolve(app: &SharedApp, who: &Caller, to: &str) -> Result<String> {
    faked!(app, |f| f.resolve(to));
    Ok(targets::resolve(app, who, to).await?.text())
}

pub fn allows(app: &SharedApp, sender: &Sender, names: &[String]) -> Result<bool> {
    faked!(app, |f| Ok(names.iter().any(|n| f.shared.contains(n))));
    visibility::allows(app, sender, names)
}

/// True when people other than the owner can reach the resource at all.
pub fn is_private(app: &SharedApp, names: &[String]) -> Result<bool> {
    faked!(app, |f| Ok(!names.iter().any(|n| f.shared.contains(n))));
    Ok(visibility::rule(app, names)? == "private")
}

pub fn route(app: &SharedApp, project: Option<&str>) -> Result<Option<Route>> {
    faked!(app, |f| Ok(f.route(project)));
    let found = routes::resolve(app, None, project, None)?;
    let of_project = project.is_some() && found.route.as_ref().is_some_and(|r| r["project"].is_string());
    Ok(found.to.map(|to| Route { to, of_project }))
}

pub fn project_exists(app: &SharedApp, slug: &str) -> Result<bool> {
    faked!(app, |f| Ok(!f.missing_projects.contains(slug)));
    Ok(projects::get(app, slug)?.is_some_and(|p| p["archived"] != true))
}

pub fn conversation(app: &SharedApp, handle: &str) -> Result<Option<Conversation>> {
    faked!(app, |f| Ok(f.conversations.get(handle).cloned()));
    conversations::get(app, handle)
}

pub fn set_origin(app: &SharedApp, handle: &str, origin: Value) -> Result<()> {
    faked!(app, |f| {
        if let Some(c) = f.conversations.get_mut(handle) {
            c.origin = origin;
        }
        Ok(())
    });
    conversations::update(app, handle, |c| c.origin = origin).map(drop)
}

/// Changes the newest item of a conversation while nobody has read it.
pub fn amend_unread(app: &SharedApp, handle: &str, members: Map<String, Value>) -> Result<bool> {
    faked!(app, |f| {
        let unread = f.unread.contains(handle);
        if unread {
            f.amended.push(members);
        }
        Ok(unread)
    });
    inbox::amend_unread(app, handle, members)
}

pub fn deliver(app: &SharedApp, mail: Mail) -> Result<Value> {
    faked!(app, |f| f.deliver(mail));
    messaging::deliver(app, mail)
}

/// Agents that read their mailbox or were active in the last 300 s.
pub fn connected(app: &SharedApp) -> Result<Vec<String>> {
    faked!(app, |f| Ok(f.connected.clone()));
    Ok(access::active_agents(app, 300.0).into_iter().map(|c| c.agent).collect())
}

/// Passes a message on to work in progress. False when the block takes no follow-ups, so new work has to be started.
pub async fn follow_up(app: &SharedApp, c: &Conversation, text: &str, files: &[FileRef]) -> Result<bool> {
    faked!(app, |f| {
        if !f.errors.is_empty() {
            return Err(f.errors.remove(0));
        }
        f.follow_ups.push((c.handle.clone(), text.into()));
        Ok(f.takes_follow_ups)
    });
    let Ok(block) = app.block(&c.destination) else { return Ok(false) };
    if !block.manifest().verbs.contains(&"reply") {
        return Ok(false);
    }
    let reply = Reply { text: text.into(), final_: false, delivery: None, files: files.to_vec() };
    block.reply(app, &Caller::system("chat"), &c.handle, reply).await?;
    Ok(true)
}

/// The generic `reply` tool.
pub async fn reply(app: &SharedApp, who: &Caller, args: Value) -> Result<Value> {
    faked!(app, |f| {
        f.replies.push(args);
        Ok(serde_json::json!({"ok": true}))
    });
    messaging::reply(app, who, args).await
}

pub async fn inbound(app: &SharedApp, message: Inbound) -> Result<Value> {
    faked!(app, |f| f.inbound(message));
    messaging::inbound(app, message).await
}

#[cfg(test)]
pub mod fake {
    use super::*;
    use crate::Error;
    use serde_json::json;
    use std::collections::{HashMap, HashSet};

    #[derive(Default)]
    pub struct Fake {
        pub targets: Vec<Target>,
        /// Resources open to everybody.
        pub shared: HashSet<String>,
        /// Project to address; the empty project is the instance-wide route.
        pub routes: HashMap<String, String>,
        pub missing_projects: HashSet<String>,
        pub conversations: HashMap<String, Conversation>,
        pub sent: Vec<Inbound>,
        pub mails: Vec<Mail>,
        pub connected: Vec<String>,
        /// Conversations whose last item has not been read.
        pub unread: HashSet<String>,
        pub amended: Vec<Map<String, Value>>,
        pub takes_follow_ups: bool,
        pub follow_ups: Vec<(String, String)>,
        pub replies: Vec<Value>,
        /// Errors for the next calls of `inbound`, `follow_up` and `deliver`.
        pub errors: Vec<Error>,
        /// Extra members of the next `inbound` results.
        pub result: Value,
    }

    impl Fake {
        /// Like the real one, it takes an address as it is given.
        pub fn resolve(&self, to: &str) -> Result<String> {
            if to.contains(':') {
                return Ok(to.into());
            }
            let hit = self.targets.iter().find(|t| t.address == to || t.slugs.iter().any(|s| s == to));
            hit.map(|t| t.address.clone()).ok_or_else(|| Error::not_found(format!("no target '{to}'")))
        }

        pub fn route(&self, project: Option<&str>) -> Option<Route> {
            let own = project.and_then(|p| self.routes.get(p)).map(|to| Route { to: to.clone(), of_project: true });
            own.or_else(|| self.routes.get("").map(|to| Route { to: to.clone(), of_project: false }))
        }

        fn keep(&mut self, handle: Option<String>, owner: &str, origin: Value) -> String {
            let handle = handle.unwrap_or_else(conversations::new_handle);
            let conversation = self.conversations.entry(handle.clone()).or_insert_with(|| Conversation {
                handle: handle.clone(),
                owner: owner.trim_start_matches("agent:").into(),
                destination: "mailbox".into(),
                status: "delivered".into(),
                ..Conversation::default()
            });
            conversation.origin = origin;
            handle
        }

        pub fn deliver(&mut self, mail: Mail) -> Result<Value> {
            if !self.errors.is_empty() {
                return Err(self.errors.remove(0));
            }
            let handle = self.keep(mail.handle.clone(), &mail.to, mail.origin.clone());
            self.mails.push(mail);
            Ok(json!({"handle": handle, "delivered": true}))
        }

        pub fn inbound(&mut self, message: Inbound) -> Result<Value> {
            if !self.errors.is_empty() {
                return Err(self.errors.remove(0));
            }
            let handle = self.keep(message.handle.clone(), &message.to, message.origin.clone());
            let mut out = json!({"handle": handle, "to": message.to, "delivered": true, "woke": true});
            if let (Some(out), Some(more)) = (out.as_object_mut(), self.result.as_object()) {
                out.extend(more.clone());
            }
            self.sent.push(message);
            Ok(out)
        }
    }
}

//! `connect`: setup as a list of steps, for every kind of app, agent, chat service and webhook
//! (docs/spec/20-http-auth.md section 15), and `report_issue`.
//!
//! A call returns what is done and what comes next. Whatever changes the instance goes through a page that the owner
//! opens: approvals turn a block on or change its settings, claim links take credentials. Both are
//! [`claims`](super::claims) links. An approval names `connect` as its owner and carries `{block, settings}`; saving it
//! calls the hidden tool `__claimed` here, which passes them to [`config::save_block`]. A credential link names the
//! block that uses it, so the block can check the value.
//!
//! Choices without a place in a block's own configuration are saved as block settings too:
//! `blocks.local.apps.<app> = {approved, companion?, session?}` and
//! `blocks.cloud-session.cursor.<agent> = {account?}`.

use crate::{
    Error, Result,
    app::SharedApp,
    blocks::Block,
    config,
    core::{
        audit,
        claims::{self, Field, Kind, Then},
        pairing,
    },
    http::oauth,
    types::*,
};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::sync::Arc;

mod chat;
mod clients;
mod cloud;
mod guides;
pub mod issue;
mod local;
mod work;

/// Tables of this module; idempotent.
pub const SCHEMA: &str = issue::SCHEMA;

pub const TOOLS: &[&str] = &["connect", "report_issue"];

pub use clients::{coding_agents, is_coding_agent};
pub use guides::guides;
pub use local::drivers as local_drivers;
pub use work::claude_routine_steps;

#[derive(Deserialize)]
struct Args {
    what: String,
    project: Option<String>,
    choose: Option<Map<String, Value>>,
}

pub async fn call(app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<ToolOutput> {
    match tool {
        "connect" => connect(app, who, crate::types::args(args)?).await.map(Into::into),
        "report_issue" => issue::draft(app, who, crate::types::args(args)?).map(Into::into),
        // Only the claim page, which has checked the owner's sign-in, calls this.
        "__claimed" if who.auth == AuthKind::Internal => approved(app, &args["data"]).map(Into::into),
        _ => Err(Error::not_found(format!("Unknown tool: {tool}"))),
    }
}

/// Saves the settings behind an approval.
fn approved(app: &SharedApp, data: &Value) -> Result<Value> {
    let (Some(block), Some(_)) = (data["block"].as_str(), data["settings"].as_object()) else { return Ok(json!({})) };
    config::save_block(app, block, data["settings"].clone())?;
    Ok(json!({"block": block}))
}

/// One request, with its names normalised.
struct Setup<'a> {
    app: &'a SharedApp,
    who: &'a Caller,
    what: String,
    project: Option<String>,
    choose: Map<String, Value>,
    /// Public address without a trailing slash.
    base: Option<String>,
}

/// The answer in the making.
#[derive(Default)]
struct Plan {
    done: Vec<String>,
    next: Vec<Step>,
    more: Map<String, Value>,
}

impl Plan {
    fn done(&mut self, text: impl Into<String>) {
        self.done.push(text.into());
    }
    fn next(&mut self, step: Step) {
        self.next.push(step);
    }
    fn one(step: Step) -> Self {
        Self { next: vec![step], ..Self::default() }
    }
}

struct Step(Value);

impl Step {
    /// Something the calling agent does itself.
    fn you(text: impl Into<String>) -> Self {
        Self(json!({"by": "you", "do": text.into()}))
    }
    /// Something a person has to do.
    fn person(text: impl Into<String>) -> Self {
        Self(json!({"by": "person", "do": text.into()}))
    }
    fn set(mut self, key: &str, value: impl Into<Value>) -> Self {
        self.0[key] = value.into();
        self
    }
    fn call(self, tool: &str, arguments: Value) -> Self {
        self.set("call", json!({"tool": tool, "arguments": arguments}))
    }
    /// Calls `connect` again with this choice.
    fn again(self, setup: &Setup, choose: Value) -> Self {
        let mut arguments = json!({"what": setup.what});
        if let Some(project) = &setup.project {
            arguments["project"] = json!(project);
        }
        let mut all = setup.choose.clone();
        all.extend(choose.as_object().cloned().unwrap_or_default());
        arguments["choose"] = Value::Object(all);
        self.call("connect", arguments)
    }
    fn link(self, url: impl Into<String>) -> Self {
        self.set("link", url.into())
    }
    fn snippet(self, text: impl Into<String>) -> Self {
        self.set("snippet", text.into())
    }
    fn optional(self) -> Self {
        self.set("optional", true)
    }
    fn is_optional(&self) -> bool {
        self.0["optional"] == true
    }
}

async fn connect(app: &SharedApp, who: &Caller, args: Args) -> Result<Value> {
    let clean = |s: &str| s.trim().to_lowercase();
    let mut choose = args.choose.unwrap_or_default();
    let what = canonical(&clean(&args.what), &mut choose);
    let project = args.project.or_else(|| choose.get("project")?.as_str().map(str::to_string));
    let project = project.map(|p| clean(p.trim().trim_start_matches("project:"))).filter(|p| !p.is_empty());
    let base = app.cfg.public_url().map(|u| u.trim_end_matches('/').to_string());
    // A project is a place for memory. An agent that connects works in all of them.
    let has_project = guides::kind(&what).is_some_and(|k| k.choose.contains(&"project"));
    let project = project.filter(|_| has_project);
    let setup = Setup { app, who, what, project, choose, base };
    let Some(kind) = guides::kind(&setup.what) else { return Ok(unknown()) };
    setup.check_choices(kind.choose)?;

    if !(who.owner && !who.limits.any()) {
        return setup.finish(setup.for_others()?, kind);
    }
    let plan = setup.plan().await;
    let entry = audit::Entry::by(who, "crabwire", &format!("connect_{}", setup.what.replace('-', "_")));
    let entry = entry.target(setup.project.clone().unwrap_or_default());
    audit::record(
        app,
        match &plan {
            Ok(_) => entry,
            Err(e) => entry.outcome("failed", if e.status == 500 { "internal error" } else { &e.message }),
        },
    );
    setup.finish(plan?, kind)
}

/// Other names for the same thing. The name of a coding agent is short for `coding-agent` with that choice.
fn canonical(what: &str, choose: &mut Map<String, Value>) -> String {
    let same = match what {
        "claude-routine" | "routine" => "claude-project",
        "grok-routine" => "grok-bot",
        "wake-webhook" | "listen" => "wake",
        "capy" | "captain" => "capy-captain",
        "feishu" => "lark",
        "dot" => "dots",
        "claude-ai" | "claude.ai" => "claude",
        "muse-ai" => "muse",
        "gemini-cli" => "antigravity-cli",
        _ => what,
    };
    if same != "amp" && clients::is_coding_agent(same) {
        choose.insert("agent".into(), json!(same));
        return "coding-agent".into();
    }
    same.into()
}

fn unknown() -> Value {
    json!({
        "what": "unknown",
        "kinds": guides::KINDS.iter().map(|k| k.name).collect::<Vec<_>>(),
        "guides": guides::KINDS.iter().map(|k| format!("setup-{}", k.name)).collect::<Vec<_>>(),
    })
}

impl Setup<'_> {
    async fn plan(&self) -> Result<Plan> {
        match self.what.as_str() {
            "chatgpt" | "claude" | "grok" | "muse" => self.app_sign_in(),
            "mcp-client" => self.mcp_client().await,
            "coding-agent" => self.coding_agent().await,
            "slack" | "discord" | "telegram" | "matrix" | "lark" | "wechat" | "imessage" => self.chat().await,
            "webhook" => self.webhook().await,
            "github" => self.github(),
            "claude-project" => self.claude_project().await,
            "grok-bot" => self.grok_bot(),
            "wake" => self.wake(),
            "capy-captain" => self.capy_captain().await,
            "dots" => self.dots(),
            "cursor" => self.cursor(),
            "amp-cloud" | "antigravity-cloud" => self.managed_agent(),
            "amp" if self.text("delivery")?.as_deref() == Some("cloud") => {
                Setup { what: "amp-cloud".into(), choose: Map::new(), ..self.copy() }.managed_agent()
            }
            "cloud-session" => Ok(self.cloud_session()),
            "cloudflare" => Ok(self.cloudflare()),
            _ => self.agent_tool().await,
        }
    }

    fn copy(&self) -> Self {
        Self {
            app: self.app,
            who: self.who,
            what: self.what.clone(),
            project: self.project.clone(),
            choose: self.choose.clone(),
            base: self.base.clone(),
        }
    }

    /// Names every choice that this kind does not have. The value is left out: it may be a pasted secret.
    fn check_choices(&self, allowed: &[&str]) -> Result<()> {
        let odd = self.choose.keys().filter(|k| !allowed.contains(&k.as_str())).count();
        if odd == 0 {
            return Ok(());
        }
        let has = if allowed.is_empty() { "nothing".into() } else { allowed.join(", ") };
        Err(Error::invalid(format!(
            "choose for {} takes {has}. Never pass a token or secret; it goes into the private link.",
            self.what
        )))
    }

    /// A choice given as text, trimmed. Empty is the same as absent.
    fn text(&self, key: &str) -> Result<Option<String>> {
        match self.choose.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(s)) if s.len() <= 2000 => Ok(Some(s.trim().to_string()).filter(|s| !s.is_empty())),
            Some(Value::Number(n)) => Ok(Some(n.to_string())),
            Some(_) => Err(Error::invalid(format!("choose.{key} must be text."))),
        }
    }
    /// [`Self::text`] in lower case, one of `values`.
    fn one_of(&self, key: &str, values: &[&str]) -> Result<Option<String>> {
        let Some(value) = self.text(key)?.map(|v| v.to_lowercase()) else { return Ok(None) };
        if values.contains(&value.as_str()) {
            return Ok(Some(value));
        }
        Err(Error::invalid(format!("choose.{key} must be one of: {}.", values.join(", "))))
    }
    fn flag(&self, key: &str) -> Result<Option<bool>> {
        match self.choose.get(key) {
            None | Some(Value::Null) => Ok(None),
            Some(Value::Bool(b)) => Ok(Some(*b)),
            Some(_) => Err(Error::invalid(format!("choose.{key} must be true or false."))),
        }
    }

    /// Public address for text and snippets.
    fn base(&self) -> &str {
        self.base.as_deref().unwrap_or("<public_url>")
    }
    fn mcp_url(&self) -> String {
        format!("{}/mcp", self.base())
    }

    /// The first enabled block of a type.
    fn block(&self, kind: &str) -> Option<&Arc<dyn Block>> {
        self.app.blocks().values().find(|b| b.cfg().kind == kind)
    }

    /// A private page that takes credentials for a block. `fields` are `(name, label, kind)`.
    fn claim(&self, block: &str, title: &str, fields: &[(&str, &str, Kind)], data: Value) -> Result<String> {
        let fields = fields
            .iter()
            .map(|(name, label, kind)| Field { name: name.to_string(), label: label.to_string(), kind: *kind })
            .collect();
        private_page(self.app, title, fields, Then { owner: block.into(), data })
    }

    /// A page where the owner allows a change of block settings. `settings` is merged into what is saved.
    fn approval(&self, block: &str, title: &str, settings: Value) -> Result<String> {
        let name = format!("connect_{}", block.replace(|c: char| !c.is_ascii_alphanumeric(), "_"));
        let field = Field { name, label: title.into(), kind: Kind::Approval };
        let then = Then { owner: "connect".into(), data: json!({"block": block, "settings": settings}) };
        private_page(self.app, title, vec![field], then)
    }

    /// The approval that turns a block on, for a block that is not configured or is disabled.
    fn enable(&self, block: &str, title: &str, mut settings: Value) -> Result<Step> {
        settings["enabled"] = json!(true);
        let link = self.approval(block, &format!("Turn on {title}"), settings)?;
        Ok(Step::person(format!(
            "Open this link and approve turning on {title}. The server reloads; then call connect again."
        ))
        .link(link))
    }

    /// True when `agent` has any credential of its own: a key from the configuration, a paired key or a sign-in.
    fn has_credential(&self, agent: &str) -> Result<bool> {
        Ok(self.app.cfg.static_keys().contains_key(agent)
            || pairing::agents(self.app)?.iter().any(|a| a == agent)
            || self.signed_in(agent)?)
    }
    /// True when `agent` has a live OAuth sign-in.
    fn signed_in(&self, agent: &str) -> Result<bool> {
        Ok(oauth::clients(self.app)?.iter().any(|c| c["agent"] == agent))
    }

    /// What anyone but the unrestricted owner sees: their own sign-in, or whom to ask.
    fn for_others(&self) -> Result<Plan> {
        let own = if self.what == "wake" { &self.who.agent } else { &self.what };
        let agent = self.text("agent")?.map(|a| a.to_lowercase()).unwrap_or_else(|| own.clone());
        if agent == self.who.agent {
            let mut plan = Plan {
                done: vec![format!("You are signed in as {}.", super::agents::label(self.app, &agent))],
                ..Plan::default()
            };
            if matches!(self.what.as_str(), "grok-bot" | "wake") {
                plan.next(Step::person(format!(
                    "No webhook wakes you yet. Setting one up needs owner access: ask the owner to turn it on for you, \
                     then call connect(what=\"{}\") again. Until then, listen through MCP events, else keep calling wait.",
                    self.what
                )));
            }
            return Ok(plan);
        }
        Ok(Plan::one(Step::person(format!(
            "Ask the owner to set this up: the owner, or an agent with owner access, calls connect(what=\"{}\").",
            self.what
        ))))
    }

    fn finish(&self, plan: Plan, kind: &guides::KindInfo) -> Result<Value> {
        let complete = plan.next.iter().all(Step::is_optional);
        let mut out = json!({"what": self.what, "complete": complete});
        if complete {
            out["state"] = json!("connected");
        }
        out["guide"] =
            json!({"prompt": format!("setup-{}", kind.name), "resource": format!("crabwire://setup/{}", kind.name)});
        out["done"] = json!(plan.done);
        out["next"] = plan.next.into_iter().map(|s| s.0).collect();
        for (key, value) in plan.more {
            out[key] = value;
        }
        let secrets = claims::waiting_for(self.app, &self.who.agent)?;
        if !secrets.is_empty() {
            out["secrets"] = json!(secrets);
        }
        Ok(out)
    }
}

#[cfg(not(test))]
fn private_page(app: &SharedApp, title: &str, fields: Vec<Field>, then: Then) -> Result<String> {
    Ok(claims::create_link(app, title, fields, then)?.0)
}

/// Shows what a link would do instead of making one, so tests can look at it.
#[cfg(test)]
fn private_page(_: &SharedApp, _: &str, fields: Vec<Field>, then: Then) -> Result<String> {
    let fields: Vec<_> = fields.into_iter().map(|f| f.name).collect();
    Ok(json!({"fields": fields, "owner": then.owner, "data": then.data}).to_string())
}

/// A mailbox name as typed by a person or a model.
fn agent_name(text: &str) -> Result<String> {
    let name = text.trim().trim_start_matches("agent:").to_lowercase();
    if super::agents::valid_name(&name) && name != "owner" {
        return Ok(name);
    }
    Err(Error::invalid("The agent name must be 1 to 40 lowercase letters, digits or hyphens, and not a reserved name."))
}

/// `CLAUDE_APP` for `claude-app`.
fn env_part(name: &str) -> String {
    name.to_uppercase().replace(|c: char| !c.is_ascii_alphanumeric(), "_")
}

#[cfg(test)]
mod tests;

//! The `github_*` tools: who may write where, and the writes themselves.

use super::{Hub, api::Writer, config, ledger::Echo};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{
        access, audit,
        conversations::{self, Conversation},
        messaging, modes, projects,
    },
    types::*,
};
use reqwest::Method;
use serde::Deserialize;
use serde_json::{Value, json};

/// Tool names without the prefix.
pub const TOOLS: &[&str] =
    &["status", "sink_secret", "label", "comment", "open_issue", "link_duplicate", "notify_owner", "reply"];

/// Audit actions that count against `daily_cap`.
const CAPPED: &[&str] = &[
    "label",
    "comment",
    "open_issue",
    "link_duplicate",
    "reply",
    "triage.label",
    "triage.comment",
    "triage.open_issue",
    "triage.link_duplicate",
    "triage.reply",
];
const ISSUES: &[&str] = &["issues"];
/// Why a duplicate is closed.
pub const DUPLICATE_REASON: &str = "not_planned";
const MAX_BODY: usize = 65_536;
const MAX_TITLE: usize = 256;
const MAX_NOTE: usize = 4000;

#[derive(Deserialize)]
struct Label {
    repo: String,
    number: i64,
    labels: Vec<String>,
    handle: Option<String>,
}

#[derive(Deserialize)]
struct Comment {
    repo: String,
    number: i64,
    body: String,
    handle: Option<String>,
}

#[derive(Deserialize)]
struct OpenIssue {
    repo: String,
    title: String,
    #[serde(default)]
    body: String,
    #[serde(default)]
    labels: Option<Vec<String>>,
    handle: Option<String>,
}

#[derive(Deserialize)]
struct Duplicate {
    repo: String,
    number: i64,
    duplicate_of: i64,
    handle: Option<String>,
}

#[derive(Deserialize)]
struct Answer {
    text: String,
    handle: String,
}

fn repo(text: &str) -> Result<String> {
    config::repo_name(text.trim()).ok_or_else(|| Error::invalid("repo must look like owner/repo."))
}

fn number(n: i64) -> Result<i64> {
    if n > 0 { Ok(n) } else { Err(Error::invalid("The number must be 1 or higher.")) }
}

fn sized(text: &str, what: &str, max: usize) -> Result<()> {
    if text.trim().is_empty() {
        return Err(Error::invalid(format!("{what} is empty.")));
    }
    if text.chars().count() > max {
        return Err(Error::invalid(format!("{what} has more than {max} characters. Shorten it.")));
    }
    Ok(())
}

fn labels(list: &[String], least: usize) -> Result<()> {
    if !(least..=20).contains(&list.len()) || list.iter().any(|l| l.trim().is_empty() || l.chars().count() > 50) {
        return Err(Error::invalid("Pass 1 to 20 labels of 1 to 50 characters."));
    }
    Ok(())
}

/// Result of a write. A link that does not lead to GitHub is left out.
fn done(repo: &str, number: Option<i64>, answer: &Value) -> Value {
    let mut out = json!({"ok": true, "repo": repo});
    if let Some(id) = config::id(&answer["id"]) {
        out["id"] = id.into();
    }
    if let Some(n) = number.or_else(|| config::id(&answer["number"])) {
        out["number"] = n.into();
    }
    if let Some(url) = answer["html_url"].as_str().filter(|u| u.starts_with("https://github.com/")) {
        out["url"] = url.into();
    }
    out
}

/// Folds the alias `conversation` into `handle`.
fn one_handle(mut args: Value) -> Result<Value> {
    let Some(map) = args.as_object_mut() else { return Ok(args) };
    let Some(other) = map.shift_remove("conversation").filter(|v| !v.is_null()) else { return Ok(args) };
    match map.get("handle").filter(|v| !v.is_null()) {
        Some(handle) if *handle != other => Err(Error::invalid("handle and conversation differ. Pass only one.")),
        _ => {
            map.insert("handle".into(), other);
            Ok(args)
        }
    }
}

/// A write that was allowed, for the audit log.
struct Permit {
    action: &'static str,
    /// Conversation it belongs to; none when the owner acts directly.
    conversation: Option<Conversation>,
}

impl Hub {
    pub async fn call(&self, app: &SharedApp, who: &Caller, tool: &str, args: Value) -> Result<Value> {
        let args = one_handle(args)?;
        match tool {
            "status" => self.status_tool(app, who).await,
            "sink_secret" => self.sink_secret(app, who, args),
            "label" => self.label(app, who, crate::types::args(args)?).await,
            "comment" => self.comment(app, who, crate::types::args(args)?).await,
            "open_issue" => self.open_issue(app, who, crate::types::args(args)?).await,
            "link_duplicate" => self.link_duplicate(app, who, crate::types::args(args)?).await,
            "notify_owner" => self.notify_owner(app, who, crate::types::args(args)?).await,
            "reply" => self.reply(app, who, crate::types::args(args)?).await,
            _ => Err(Error::not_found(format!("Unknown tool: {tool}"))),
        }
    }

    // ---- Permission ----

    /// The caller's own conversation, if its mode allows the action.
    fn conversation(&self, app: &SharedApp, who: &Caller, action: &str, handle: &str) -> Result<Conversation> {
        let c = conversations::readable(app, who, handle.trim())?;
        if c.owner != who.agent || !who.in_scope(c.project.as_deref()) {
            return Err(Error::not_found("Conversation not found."));
        }
        // The stored mode decides, however long ago the wake was.
        let mode = c.origin["mode"].as_str().unwrap_or_default();
        let listed = c.origin["actions"].as_array().is_some_and(|l| l.iter().any(|a| a == action));
        let allowed = match mode {
            "assist" | "listen" => action == "reply",
            "triage" => listed,
            "watch" => false,
            _ => true,
        };
        if !allowed {
            return Err(Error::forbidden(format!("The {mode} mode of this conversation does not allow {action}.")));
        }
        modes::check_action(app, who, self.name(), action, Some(&c.handle))?;
        Ok(c)
    }

    /// Decides whether the caller may change `repo`. With a handle the repository must belong to that conversation;
    /// without one only the owner may write, and only to a registered repository.
    fn permit(
        &self,
        app: &SharedApp,
        who: &Caller,
        action: &'static str,
        handle: Option<&str>,
        repo: &str,
    ) -> Result<Permit> {
        let conversation = match handle.filter(|h| !h.trim().is_empty()) {
            Some(handle) => {
                let c = self.conversation(app, who, action, handle)?;
                if c.origin["repo"] != repo && !self.is_linked(app, repo, c.project.as_deref())? {
                    return Err(Error::forbidden(format!("{repo} does not belong to this conversation's project.")));
                }
                Some(c)
            }
            None => {
                access::require_owner(who)
                    .map_err(|_| Error::forbidden("Pass the handle of the GitHub conversation you were given."))?;
                modes::check_action(app, who, self.name(), action, None)?;
                if !self.settings.is_registered(app, repo)? {
                    return Err(Error::forbidden(format!("{repo} is not registered. Link it to a project first.")));
                }
                None
            }
        };
        self.check_cap(app)?;
        Ok(Permit { action, conversation })
    }

    fn is_linked(&self, app: &SharedApp, repo: &str, project: Option<&str>) -> Result<bool> {
        let Some(project) = project else { return Ok(false) };
        if projects::by_repo(app, repo)?.iter().any(|p| p == project) {
            return Ok(true);
        }
        let placed = self.settings.registered(app)?;
        Ok(placed.iter().any(|p| p.repo == repo && p.project.as_deref() == Some(project)))
    }

    fn check_cap(&self, app: &SharedApp) -> Result<()> {
        if let Some(cap) = self.cfg.raw["daily_cap"].as_u64()
            && audit::count_today(app, self.name(), CAPPED)? >= cap
        {
            return Err(Error::rate_limited(format!("GitHub reached its daily_cap of {cap} writes.")));
        }
        Ok(())
    }

    /// One audit row for a write, whatever came of it.
    fn audited<T>(
        &self,
        app: &SharedApp,
        who: &Caller,
        permit: &Permit,
        target: String,
        result: Result<T>,
    ) -> Result<T> {
        let origin = permit.conversation.as_ref().map(|c| &c.origin);
        let triage = origin.is_some_and(|o| o["mode"] == "triage");
        let action = if triage { format!("triage.{}", permit.action) } else { permit.action.to_string() };
        let mut entry = audit::Entry::by(who, self.name(), &action).target(target);
        entry.ref_ = origin.and_then(|o| o["permalink"].as_str()).unwrap_or_default().into();
        entry.conversation = permit.conversation.as_ref().map(|c| c.handle.clone());
        if let Err(e) = &result {
            entry = entry.outcome("failed", e.code);
        }
        audit::record(app, entry);
        result
    }

    // ---- Tools ----

    async fn label(&self, app: &SharedApp, who: &Caller, a: Label) -> Result<Value> {
        let (repo, n) = (repo(&a.repo)?, number(a.number)?);
        labels(&a.labels, 1)?;
        let permit = self.permit(app, who, "label", a.handle.as_deref(), &repo)?;
        let write = async {
            let writer = self.writer(app, &repo, ISSUES).await?;
            let answer = add_labels(&writer, n, &a.labels).await?;
            Ok(done(&repo, Some(n), &answer))
        };
        self.audited(app, who, &permit, format!("{repo}#{n}"), write.await)
    }

    async fn comment(&self, app: &SharedApp, who: &Caller, a: Comment) -> Result<Value> {
        let (repo, n) = (repo(&a.repo)?, number(a.number)?);
        sized(&a.body, "body", MAX_BODY)?;
        let permit = self.permit(app, who, "comment", a.handle.as_deref(), &repo)?;
        let write = async {
            let writer = self.writer(app, &repo, ISSUES).await?;
            Ok(done(&repo, Some(n), &add_comment(&writer, n, &a.body).await?))
        };
        self.audited(app, who, &permit, format!("{repo}#{n}"), write.await)
    }

    async fn open_issue(&self, app: &SharedApp, who: &Caller, a: OpenIssue) -> Result<Value> {
        let repo = repo(&a.repo)?;
        sized(&a.title, "title", MAX_TITLE)?;
        if a.body.chars().count() > MAX_BODY {
            return Err(Error::invalid(format!("body has more than {MAX_BODY} characters. Shorten it.")));
        }
        let names = a.labels.unwrap_or_default();
        labels(&names, 0)?;
        let permit = self.permit(app, who, "open_issue", a.handle.as_deref(), &repo)?;
        let write = async {
            let writer = self.writer(app, &repo, ISSUES).await?;
            let mut body = json!({"title": a.title, "body": a.body});
            if !names.is_empty() {
                body["labels"] = json!(names);
            }
            let answer = writer.send(Method::POST, "issues", &body).await?;
            if let Some(id) = config::id(&answer["id"]) {
                writer.expect(Echo::Created { event: "issues", id })?;
            }
            if let Some(number) = config::id(&answer["number"]) {
                expect_labels(&writer, number, &names)?;
            }
            Ok(done(&repo, None, &answer))
        };
        self.audited(app, who, &permit, repo.clone(), write.await)
    }

    async fn link_duplicate(&self, app: &SharedApp, who: &Caller, a: Duplicate) -> Result<Value> {
        let (repo, n, original) = (repo(&a.repo)?, number(a.number)?, number(a.duplicate_of)?);
        if n == original {
            return Err(Error::invalid("An issue cannot be a duplicate of itself."));
        }
        let permit = self.permit(app, who, "link_duplicate", a.handle.as_deref(), &repo)?;
        let write = async {
            let writer = self.writer(app, &repo, ISSUES).await?;
            add_comment(&writer, n, &format!("Duplicate of #{original}")).await?;
            add_labels(&writer, n, &["duplicate".to_string()]).await?;
            let body = json!({"state": "closed", "state_reason": DUPLICATE_REASON});
            let answer = writer.send(Method::PATCH, &format!("issues/{n}"), &body).await?;
            if let Some(account) = writer.account {
                writer.expect(Echo::Close { number: n, reason: DUPLICATE_REASON, account })?;
            }
            Ok(done(&repo, Some(n), &answer))
        };
        self.audited(app, who, &permit, format!("{repo}#{n}"), write.await)
    }

    async fn notify_owner(&self, app: &SharedApp, who: &Caller, a: Answer) -> Result<Value> {
        sized(&a.text, "text", MAX_NOTE)?;
        let c = conversations::readable(app, who, a.handle.trim())?;
        if c.origin["mode"] != "triage" {
            return Err(Error::forbidden("Notes to the owner are for triage conversations. Use reply here."));
        }
        let c = self.conversation(app, who, "notify_owner", &c.handle)?;
        let target = c.origin["permalink"].as_str().unwrap_or_default().to_string();
        let note = json!({"conversation": c.handle, "text": a.text, "to_owner": true});
        let sent = messaging::reply(app, who, note).await;
        self.audited(app, who, &Permit { action: "notify_owner", conversation: Some(c) }, target, sent)
    }

    async fn reply(&self, app: &SharedApp, who: &Caller, a: Answer) -> Result<Value> {
        let c = self.conversation(app, who, "reply", &a.handle)?;
        let origin = &c.origin;
        let place = (origin["repo"].as_str().and_then(config::repo_name), config::id(&origin["number"]));
        let (Some(repo), Some(n)) = place else {
            return Err(Error::invalid("This conversation did not start in a GitHub issue or pull request."));
        };
        if c.origin_block() != Some(self.name()) {
            return Err(Error::invalid("This conversation did not start in a GitHub issue or pull request."));
        }
        let assist = origin["mode"] == "assist";
        sized(&a.text, "text", if assist { modes::assist_limit(app) } else { MAX_BODY })?;
        self.check_still_allowed(app, &c, &repo)?;
        self.check_cap(app)?;
        messaging::count_turn(app, origin["turn_key"].as_str().unwrap_or(c.root()))?;

        let review = config::id(&origin["review_comment"]);
        let (path, event, permissions): (_, _, &[&str]) = match review {
            Some(id) => (format!("pulls/{n}/comments/{id}/replies"), "pull_request_review_comment", &["pull_requests"]),
            None if origin["pull_request"] == true => {
                (format!("issues/{n}/comments"), "issue_comment", &["issues", "pull_requests"])
            }
            None => (format!("issues/{n}/comments"), "issue_comment", ISSUES),
        };
        let write = async {
            let writer = self.writer(app, &repo, permissions).await?;
            let answer = writer.send(Method::POST, &path, &json!({"body": a.text})).await?;
            if let Some(id) = config::id(&answer["id"]) {
                writer.expect(Echo::Created { event, id })?;
            }
            Ok(done(&repo, Some(n), &answer))
        };
        let result = write.await;
        let permit = Permit { action: "reply", conversation: Some(c) };
        self.audited(app, who, &permit, format!("{repo}#{n}"), result)
    }

    /// The owner may have closed the channel since the wake.
    fn check_still_allowed(&self, app: &SharedApp, c: &Conversation, repo: &str) -> Result<()> {
        if !matches!(c.origin["mode"].as_str(), Some("assist" | "triage")) {
            return Ok(());
        }
        let now = match self.settings.place(app, repo)? {
            config::Placement::At(p) => modes::effective(app, self.name(), &p.space, &p.names(), p.project.as_deref())?,
            _ => modes::Mode::default(),
        };
        if now.is_restricted() && now.allows("reply") {
            return Ok(());
        }
        Err(Error::forbidden(format!("The mode of {repo} no longer allows a reply.")))
    }
}

fn expect_labels(writer: &Writer<'_>, number: i64, names: &[String]) -> Result<()> {
    let Some(account) = writer.account else { return Ok(()) };
    names.iter().try_for_each(|name| writer.expect(Echo::Label { number, name, account }))
}

async fn add_labels(writer: &Writer<'_>, n: i64, names: &[String]) -> Result<Value> {
    let answer = writer.send(Method::POST, &format!("issues/{n}/labels"), &json!({"labels": names})).await?;
    expect_labels(writer, n, names)?;
    Ok(answer)
}

async fn add_comment(writer: &Writer<'_>, n: i64, body: &str) -> Result<Value> {
    let answer = writer.send(Method::POST, &format!("issues/{n}/comments"), &json!({"body": body})).await?;
    if let Some(id) = config::id(&answer["id"]) {
        writer.expect(Echo::Created { event: "issue_comment", id })?;
    }
    Ok(answer)
}

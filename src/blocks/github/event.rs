//! The parts of a webhook payload that are kept, and who wrote each of them.

use super::config;
use crate::util;
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const SUPPORTED: &[&str] = &[
    "issues",
    "issue_comment",
    "pull_request",
    "pull_request_review",
    "pull_request_review_comment",
    "pull_request_review_thread",
    "push",
    "check_run",
    "check_suite",
    "workflow_run",
];

const ACTIONS: &[&str] = &[
    "assigned",
    "auto_merge_disabled",
    "auto_merge_enabled",
    "closed",
    "completed",
    "converted_to_draft",
    "created",
    "deleted",
    "demilestoned",
    "dequeued",
    "dismissed",
    "edited",
    "enqueued",
    "in_progress",
    "labeled",
    "locked",
    "milestoned",
    "opened",
    "pinned",
    "ready_for_review",
    "reopened",
    "requested",
    "requested_action",
    "rerequested",
    "resolved",
    "review_request_removed",
    "review_requested",
    "submitted",
    "synchronize",
    "transferred",
    "typed",
    "unassigned",
    "unlabeled",
    "unlocked",
    "unpinned",
    "unresolved",
    "untyped",
];

const CONCLUSIONS: &[&str] = &[
    "action_required",
    "cancelled",
    "failure",
    "neutral",
    "skipped",
    "stale",
    "startup_failure",
    "success",
    "timed_out",
];

const TEXT: usize = 240;
const URL: usize = 1024;
const BODY: usize = 500;

/// Account behind an event or a text.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct Author {
    pub id: Option<i64>,
    pub bot: bool,
}

impl Author {
    fn of(user: &Value) -> Self {
        Self { id: config::id(&user["id"]), bot: user["type"] == "Bot" }
    }
}

/// What an event is about, for the echo check.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Change {
    /// Id of the issue or comment this event says was created.
    pub created: Option<i64>,
    pub label: Option<String>,
    pub state_reason: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Event {
    pub delivery: String,
    pub event: String,
    pub action: Option<String>,
    pub repo: Option<String>,
    pub number: Option<i64>,
    pub title: Option<String>,
    pub url: Option<String>,
    pub actor: Option<String>,
    pub sender: Author,
    pub state: Option<String>,
    pub merged: Option<bool>,
    pub draft: Option<bool>,
    pub head_sha: Option<String>,
    pub base_ref: Option<String>,
    pub head_ref: Option<String>,
    pub check: Option<String>,
    pub conclusion: Option<String>,
    pub review_state: Option<String>,
    pub git_ref: Option<String>,
    pub commits: Option<u64>,
    pub body: Option<String>,
    pub issue_body: Option<String>,
    pub pull_request_body: Option<String>,

    pub title_author: Option<Author>,
    pub body_author: Option<Author>,
    pub parent_author: Option<Author>,
    /// The sender changed the title or `body` with this event, so its author alone no longer answers for the words.
    #[serde(default)]
    pub title_edited: bool,
    #[serde(default)]
    pub body_edited: bool,
    pub pull_request: bool,
    /// Review comment that an answer belongs under.
    pub review_comment: Option<i64>,
    pub change: Change,
}

fn text(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.trim().is_empty()).map(|s| util::clip(s, TEXT))
}

fn body(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.trim().is_empty()).map(|s| util::clip(s.trim(), BODY))
}

/// A shortened address would lead elsewhere, so a long one is left out.
fn url(v: &Value) -> Option<String> {
    v.as_str().filter(|s| !s.is_empty() && s.chars().count() <= URL).map(str::to_string)
}

fn first<T>(options: impl IntoIterator<Item = Option<T>>) -> Option<T> {
    options.into_iter().flatten().next()
}

pub fn is_check(event: &str) -> bool {
    matches!(event, "check_run" | "check_suite" | "workflow_run")
}

impl Event {
    pub fn read(event: &str, delivery: &str, p: &Value) -> Self {
        let mut out = Self {
            delivery: delivery.into(),
            event: event.into(),
            action: text(&p["action"]),
            repo: p["repository"]["full_name"].as_str().and_then(config::repo_name),
            actor: text(&p["sender"]["login"]),
            sender: Author::of(&p["sender"]),
            ..Self::default()
        };
        match event {
            "push" => out.read_push(p),
            _ if is_check(event) => out.read_check(p, &p[event]),
            _ => out.read_item(p),
        }
        out
    }

    fn read_push(&mut self, p: &Value) {
        self.url = url(&p["compare"]);
        self.git_ref = text(&p["ref"]);
        self.head_sha = text(&p["after"]);
        self.base_ref = text(&p["base_ref"]);
        self.commits = p["size"].as_u64().or_else(|| p["commits"].as_array().map(|c| c.len() as u64));
    }

    fn read_check(&mut self, p: &Value, check: &Value) {
        self.number = config::id(&p["number"]);
        self.check = text(&check["name"]);
        self.title = first([text(&check["display_title"]), self.check.clone()]);
        self.url = url(&check["html_url"]);
        self.state = text(&check["status"]);
        self.conclusion = text(&check["conclusion"]);
        self.head_sha = text(&check["head_sha"]);
        self.head_ref = text(&check["head_branch"]);
    }

    fn read_item(&mut self, p: &Value) {
        let is_issue = p["issue"].is_object();
        let item = if is_issue { &p["issue"] } else { &p["pull_request"] };
        let remark = match self.event.as_str() {
            "pull_request_review" => &p["review"],
            "pull_request_review_thread" => &p["thread"]["comments"][0],
            _ => &p["comment"],
        };
        let author = Author::of(&item["user"]);
        self.pull_request = !is_issue || item["pull_request"].is_object();
        self.number = first([config::id(&item["number"]), config::id(&p["number"])]);
        self.title = text(&item["title"]);
        self.title_author = self.title.as_ref().map(|_| author);
        self.url = first([url(&remark["html_url"]), url(&item["html_url"])]);
        self.state = text(&item["state"]);
        self.merged = item["merged"].as_bool();
        self.draft = item["draft"].as_bool();
        self.head_sha = text(&item["head"]["sha"]);
        self.head_ref = text(&item["head"]["ref"]);
        self.base_ref = text(&item["base"]["ref"]);
        self.review_state = text(&p["review"]["state"]);

        let parent = body(&item["body"]);
        if let Some(remark_body) = body(&remark["body"]) {
            self.body = Some(remark_body);
            self.body_author = Some(Author::of(&remark["user"]));
            self.parent_author = parent.as_ref().map(|_| author);
            *(if is_issue { &mut self.issue_body } else { &mut self.pull_request_body }) = parent;
        } else {
            self.body_author = parent.as_ref().map(|_| author);
            self.body = parent;
        }

        let edited = |part: &str| self.action.as_deref() == Some("edited") && !p["changes"][part].is_null();
        (self.title_edited, self.body_edited) = (edited("title"), edited("body"));

        let remark_id = config::id(&remark["id"]);
        if matches!(self.event.as_str(), "pull_request_review_comment" | "pull_request_review_thread") {
            // Answers go under the comment that opened the thread.
            self.review_comment = first([config::id(&remark["in_reply_to_id"]), remark_id]);
        }
        self.change = Change {
            created: match (self.event.as_str(), self.action.as_deref()) {
                ("issues", Some("opened")) => config::id(&item["id"]),
                ("issue_comment" | "pull_request_review_comment", Some("created")) => remark_id,
                _ => None,
            },
            label: p["label"]["name"].as_str().map(str::to_string),
            state_reason: text(&item["state_reason"]),
        };
    }

    /// False for a check that is still running.
    pub fn is_finished(&self) -> bool {
        !is_check(&self.event) || self.state.as_deref() == Some("completed")
    }
    /// Somebody could be asked to do something about it.
    pub fn is_actionable(&self) -> bool {
        self.number.is_some() && !is_check(&self.event) && self.event != "push"
    }
    pub fn known_action(&self) -> Option<&str> {
        self.action.as_deref().filter(|a| ACTIONS.contains(a))
    }
    pub fn known_conclusion(&self) -> Option<&str> {
        self.conclusion.as_deref().filter(|c| CONCLUSIONS.contains(c))
    }
    /// Address of the item on GitHub, when it can stand outside a frame.
    pub fn permalink(&self) -> Option<&str> {
        let odd = |c: char| c.is_whitespace() || matches!(c, '[' | '<' | '>');
        self.url.as_deref().filter(|u| u.starts_with("https://github.com/") && !u.contains(odd))
    }
}

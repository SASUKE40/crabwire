//! Telling the owner about a write that waits: a direct message with two buttons, or a notice when that fails.

use super::{
    Slack, api,
    api::{Failure, Limits},
    config::{Identity, is_channel_id, is_ts},
    gate::{self, Action, Request, refusal},
    intake,
    workspace::Live,
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::notices,
    http::{guard, login::Owner},
    types::*,
    util,
};
use axum::{
    extract::{Path, RawForm, State},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Redirect, Response},
};
use rusqlite::{OptionalExtension, params};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};

const APPROVE: &str = "switchboard_approve";
const REJECT: &str = "switchboard_reject";
const ATTEMPTS: u32 = 3;
const MAX_PAUSE_S: f64 = 5.0;
const LIMITS: Limits = Limits { timeout: Duration::from_secs(10), repeats: 0, max_pause: 0.0 };
const CARD_TEXT: usize = 2900;
const SWEEP: Duration = Duration::from_secs(5);
/// Pause before a card that could not be updated is tried again, and how long that goes on.
const CARD_RETRY_S: f64 = 60.0;
const CARD_GIVE_UP_S: f64 = 86_400.0;
const NOTICES: [&str; 3] = ["open", "close", "response"];

fn notice_key(id: &str, what: &str) -> String {
    format!("slack:approval:{id}:{what}")
}

/// Raises a notice unless it is open already. True when it is open now.
fn raise(app: &SharedApp, id: &str, what: &str, text: &str) -> bool {
    let key = notice_key(id, what);
    let is_open = || notices::open(app).is_ok_and(|all| all.iter().any(|n| n["key"] == key.as_str()));
    if !is_open() {
        notices::raise(app, &key, text, json!({"request_id": id}));
    }
    is_open()
}

/// The message with the buttons.
struct Card {
    workspace: String,
    channel: String,
    ts: String,
}

/// Up to three attempts. `repeat_unknown` says whether a call that may have worked is made again.
async fn attempts<T, F: Future<Output = Result<T, Failure>>>(
    repeat_unknown: bool,
    mut call: impl FnMut() -> F,
) -> Result<T, Failure> {
    let mut pause = 0.25;
    for attempt in 1.. {
        let failure = match call().await {
            Ok(done) => return Ok(done),
            Err(failure) => failure,
        };
        let refused = failure.is_terminal() || matches!(failure, Failure::Refused(_));
        if attempt >= ATTEMPTS || refused || (failure.is_unknown() && !repeat_unknown) {
            return Err(failure);
        }
        let wait = if let Failure::RateLimited(s) = failure { s.min(MAX_PAUSE_S) } else { pause };
        pause *= 2.0;
        tokio::time::sleep(Duration::from_secs_f64(wait)).await;
    }
    Err(Failure::Unknown)
}

impl Slack {
    /// Workspace and user id of the person who decides about writes in a workspace.
    pub fn approver(&self, workspace: &str) -> Option<(&Arc<Live>, &str)> {
        let own = self.live(workspace).ok()?;
        let approvals = &self.set.approvals;
        if let Some(user) = own.ws.approver.as_deref().filter(|_| own.ws.has_bot()) {
            return Some((own, user));
        }
        let user = approvals.approver_user_id.as_deref().or(own.ws.approver.as_deref())?;
        let notify = approvals.notify_workspace.as_deref().and_then(|label| self.live(label).ok());
        Some((notify.or_else(|| Some(own).filter(|w| w.ws.has_bot()))?, user))
    }

    /// Sends the card in the background.
    pub fn announce(&self, app: &SharedApp, id: &str) {
        let Some(slack) = self.me.upgrade() else { return };
        let (app, id) = (app.clone(), id.to_string());
        tokio::spawn(async move {
            if let Err(e) = slack.send_card(&app, &id).await {
                tracing::error!(id, "approval card: {e}");
            }
        });
    }

    /// Updates the card in the background once the request is settled.
    pub fn close_card(&self, app: &SharedApp, id: &str) {
        for what in ["open", "response"] {
            notices::clear(app, &notice_key(id, what));
        }
        let Some(slack) = self.me.upgrade() else { return };
        let (app, id) = (app.clone(), id.to_string());
        tokio::spawn(async move {
            if let Err(e) = slack.update_card(&app, &id).await {
                tracing::error!(id, "approval card: {e}");
            }
        });
    }

    async fn send_card(&self, app: &SharedApp, id: &str) -> Result<()> {
        // Only one task sends a card, and an interrupted one is never repeated: a second card would confuse.
        let sql = "UPDATE slack_requests SET card_state='sending' WHERE id=?1 AND card_state='new'";
        if app.store.with(|c| Ok(c.execute(sql, [id])?))? == 0 {
            return Ok(());
        }
        let Some(request) = gate::get(app, id)? else { return Ok(()) };
        let sent = match self.approver(&request.write.workspace) {
            Some((live, user)) => self.post_card(app, live, user, &request).await.map(|(channel, ts)| Card {
                workspace: live.label().into(),
                channel,
                ts,
            }),
            None => Err(Failure::Unreachable),
        };
        match sent {
            Ok(card) => {
                app.store.with(|c| {
                    let sql = "UPDATE slack_requests SET card_state='sent', card_workspace=?2, card_channel=?3,
                               card_ts=?4 WHERE id=?1";
                    Ok(c.execute(sql, params![id, card.workspace, card.channel, card.ts])?)
                })?;
                // It may have been decided in the console while the card was on its way.
                if gate::get(app, id)?.is_some_and(|r| r.status != "pending") {
                    self.update_card(app, id).await?;
                }
            }
            Err(_) => {
                let sql = "UPDATE slack_requests SET card_state='failed' WHERE id=?1";
                app.store.with(|c| Ok(c.execute(sql, [id])?))?;
                self.notify(app, &request)?;
            }
        }
        Ok(())
    }

    /// The notice that stands in for a card. It does not hold the text of the write.
    fn notify(&self, app: &SharedApp, request: &Request) -> Result<()> {
        if gate::get(app, &request.id)?.is_some_and(|r| r.status == "pending" && !r.is_expired()) {
            let w = &request.write;
            let who = if w.label.is_empty() { &w.agent } else { &w.label };
            let text = format!(
                "{who} wants to write in Slack ({}). Decide in the inbox: request {}.",
                w.workspace, request.id
            );
            raise(app, &request.id, "open", &text);
        }
        Ok(())
    }

    async fn post_card(
        &self,
        app: &SharedApp,
        live: &Live,
        user: &str,
        request: &Request,
    ) -> Result<(String, String), Failure> {
        let Some(bot) = live.account(Identity::Bot) else { return Err(Failure::Unreachable) };
        let channel = attempts(true, || self.open_dm(app, &bot.token, user, LIMITS)).await?;
        let mut params = json!({
            "channel": channel, "text": summary(request), "blocks": blocks(request), "unfurl_links": false,
        });
        if let (Some(params), Ok(dress)) = (params.as_object_mut(), self.dress(app, &live.ws, None)) {
            params.extend(dress);
        }
        let post = || self.api.call_with(app, &bot.token, "chat.postMessage", &params, LIMITS);
        let answer = attempts(false, post).await?.body;
        let ts = answer["ts"].as_str().filter(|ts| is_ts(ts)).ok_or(Failure::Unknown)?;
        Ok((answer["channel"].as_str().unwrap_or(&channel).into(), ts.into()))
    }

    /// Channel of the bot's direct conversation with a person.
    pub async fn open_dm(&self, app: &SharedApp, token: &str, user: &str, limits: Limits) -> Result<String, Failure> {
        let answer = self.api.call_with(app, token, "conversations.open", &json!({"users": user}), limits).await?.body;
        let id = answer["channel"]["id"].as_str().filter(|id| is_channel_id(id));
        id.map(str::to_string).ok_or(Failure::Unknown)
    }

    /// Takes the buttons off the card of a settled request and shows how it ended.
    async fn update_card(&self, app: &SharedApp, id: &str) -> Result<()> {
        let sql = "UPDATE slack_requests SET card_due=?2 WHERE id=?1 AND card_state='sent' AND status!='pending'
                   AND status!='approved' AND COALESCE(card_due, 0)<=?3
                   RETURNING card_workspace, card_channel, card_ts";
        let now = util::now();
        let card = app.store.with(|c| {
            let read = |r: &rusqlite::Row| Ok(Card { workspace: r.get(0)?, channel: r.get(1)?, ts: r.get(2)? });
            Ok(c.query_row(sql, params![id, now + CARD_RETRY_S, now], read).optional()?)
        })?;
        let (Some(card), Some(request)) = (card, gate::get(app, id)?) else { return Ok(()) };
        let text = ending(&request);
        let params = json!({
            "channel": card.channel, "ts": card.ts, "text": text,
            "blocks": [{"type": "section", "text": {"type": "mrkdwn", "text": text}}],
        });
        let bot = self.live(&card.workspace).ok().and_then(|live| live.account(Identity::Bot));
        let updated = match &bot {
            Some(bot) => {
                attempts(true, || self.api.call_with(app, &bot.token, "chat.update", &params, LIMITS)).await.is_ok()
            }
            None => false,
        };
        if updated {
            let sql = "UPDATE slack_requests SET card_state='closed' WHERE id=?1";
            app.store.with(|c| Ok(c.execute(sql, [id])?))?;
            NOTICES.iter().for_each(|what| notices::clear(app, &notice_key(id, what)));
        } else {
            let text =
                format!("The Slack message about request {id} still shows its buttons. They no longer do anything.");
            raise(app, id, "close", &text);
        }
        Ok(())
    }

    /// Expires requests and catches up on cards and notices.
    pub async fn sweep(&self, app: &SharedApp) -> Result<()> {
        self.expire(app)?;
        let ids = |filter: &str| -> Result<Vec<String>> {
            let sql = format!("SELECT id FROM slack_requests WHERE block=?1 AND {filter}");
            app.store.with(|c| {
                let mut q = c.prepare(&sql)?;
                Ok(q.query_map(params![self.cfg.name, util::now()], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?)
            })
        };
        for id in ids("status='pending' AND card_state='new' AND created_at<?2-30")? {
            self.send_card(app, &id).await?;
        }
        for id in ids("status='pending' AND card_state='failed' AND expires_at>?2")? {
            if let Some(request) = gate::get(app, &id)? {
                self.notify(app, &request)?;
            }
        }
        let open = format!(
            "status NOT IN ('pending','approved') AND card_state='sent' AND COALESCE(card_due,0)<=?2
             AND MAX(expires_at, COALESCE(decided_at,0))>?2-{CARD_GIVE_UP_S}"
        );
        for id in ids(&open)? {
            self.update_card(app, &id).await?;
        }
        Ok(())
    }

    /// Sweeps every five seconds until the process ends.
    pub async fn keep_sweeping(self: Arc<Self>, app: SharedApp) {
        loop {
            if let Err(e) = self.sweep(&app).await {
                tracing::warn!("Slack requests: {e}");
            }
            tokio::time::sleep(SWEEP).await;
        }
    }

    /// After a restart it is unknown whether a card that was being sent arrived, so the owner gets a notice.
    pub fn recover_cards(&self, app: &SharedApp) -> Result<()> {
        let sql = "UPDATE slack_requests SET card_state='failed' WHERE block=?1 AND card_state='sending'";
        app.store.with(|c| Ok(c.execute(sql, [&self.cfg.name])?)).map(drop)
    }
}

fn mrkdwn(text: &str) -> Value {
    json!({"type": "mrkdwn", "text": text})
}

/// Who wants to do what and where, for people. Holds no message text.
fn summary(request: &Request) -> String {
    let w = &request.write;
    let who = api::escape(if w.label.is_empty() { &w.agent } else { &w.label });
    let place = match w.channel.starts_with('D') {
        true => "a direct message".to_string(),
        false => format!("<#{}>", w.channel),
    };
    let what = match &w.action {
        Action::Post { thread_ts: Some(_), .. } => format!("answer in a thread in {place}"),
        Action::Post { .. } => format!("post in {place}"),
        Action::React { name, .. } => format!("react with :{name}: in {place}"),
    };
    let identity = if w.identity == Identity::User { "with your account" } else { "with the bot" };
    let reason = request.reason.as_ref().map(|r| format!("\n{}", api::escape(r))).unwrap_or_default();
    format!("*{who}* wants to {what} ({}) {identity}.{reason}", w.workspace)
}

fn blocks(request: &Request) -> Value {
    let button = |text: &str, action: &str, style: &str| {
        json!({"type": "button", "action_id": action, "style": style, "value": request.id,
               "text": {"type": "plain_text", "text": text}})
    };
    let mut out = vec![json!({"type": "section", "text": mrkdwn(&summary(request))})];
    if let Action::Post { text, .. } = &request.write.action {
        let text = util::clip(text, CARD_TEXT);
        out.push(json!({"type": "section", "text": {"type": "plain_text", "text": text, "emoji": false}}));
    }
    let buttons = [button("Approve", APPROVE, "primary"), button("Reject", REJECT, "danger")];
    out.push(json!({"type": "actions", "elements": buttons}));
    let at = request.expires_at;
    let fallback = api::escape(&util::iso(at)).replace('|', "");
    let expiry = format!("Expires <!date^{}^{{date_short_pretty}} {{time}}|{fallback}>", at as i64);
    out.push(json!({"type": "context", "elements": [mrkdwn(&expiry)]}));
    out.into()
}

fn ending(request: &Request) -> String {
    let end = match request.status.as_str() {
        "sent" => match request.result["permalink"].as_str() {
            Some(link) => format!("Approved and sent: <{link}|open in Slack>"),
            None => "Approved and sent.".into(),
        },
        "failed" => {
            let error = request.result["error"].as_str().unwrap_or("unknown error");
            format!("Approved, but it failed: {}", api::escape(error))
        }
        "rejected" => "Rejected.".into(),
        _ => "Expired.".into(),
    };
    format!("{}\n{end}", summary(request))
}

/// A click on one of the buttons.
pub async fn clicked(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, payload: &Value) {
    if payload["team"]["id"] != live.ws.team_id.as_str() {
        return;
    }
    let user = payload["user"]["id"].as_str().unwrap_or_default();
    for action in payload["actions"].as_array().into_iter().flatten() {
        let approve = match action["action_id"].as_str() {
            Some(APPROVE) => true,
            Some(REJECT) => false,
            _ => continue,
        };
        let id = action["value"].as_str().unwrap_or_default();
        let Err(e) = decide_by_button(slack, app, live, user, id, approve).await else { continue };
        let url = payload["response_url"].as_str().unwrap_or_default();
        let answered = intake::respond(slack, app, live, url, &e.message).await;
        if let Err(code) = answered {
            live.note_error("approval answer", &code);
            if gate::get(app, id).ok().flatten().is_some_and(|r| r.status == "pending" && !r.is_expired()) {
                let text = format!("Slack could not show the answer to a click on request {id}. It is still open.");
                raise(app, id, "response", &text);
            }
        }
    }
}

async fn decide_by_button(
    slack: &Slack,
    app: &SharedApp,
    live: &Live,
    user: &str,
    id: &str,
    approve: bool,
) -> Result<Value> {
    let request = gate::get(app, id)?.filter(|r| r.block == slack.cfg.name);
    let request = request.ok_or_else(|| Error::not_found("There is no such request."))?;
    let actor = format!("slack:{user}");
    let expected = slack.approver(&request.write.workspace);
    if !expected.is_some_and(|(place, approver)| place.label() == live.label() && approver == user) {
        slack.refuse_decision(app, &request, &actor, "not the approver");
        return Err(Error::forbidden("Only the approver can decide this."));
    }
    slack.settle(app, id, approve, &actor).await
}

/// Decision of the signed-in owner. Everybody else is refused, and the request stays open.
pub async fn decide(slack: &Slack, app: &SharedApp, who: &Caller, id: &str, approve: bool) -> Result<Value> {
    let request = gate::get(app, id)?.filter(|r| r.block == slack.cfg.name);
    let request = request.ok_or_else(|| Error::not_found("There is no such request."))?;
    if !matches!(who.auth, AuthKind::OwnerSession | AuthKind::Internal) {
        slack.refuse_decision(app, &request, &format!("agent:{}", who.agent), "not the owner");
        return Err(refusal("only the owner can decide"));
    }
    slack.settle(app, id, approve, &format!("admin:{}", admin(who))).await
}

fn admin(who: &Caller) -> &str {
    who.client_id.strip_prefix("admin:").unwrap_or("owner")
}

/// `POST /slack/requests/{id}/{approve|reject}`: the same decision from a plain HTML form.
pub async fn form(
    State(app): State<SharedApp>,
    Path((id, verb)): Path<(String, String)>,
    parts: Parts,
    RawForm(body): RawForm,
) -> Response {
    let approve = match verb.as_str() {
        "approve" => true,
        "reject" => false,
        _ => return StatusCode::NOT_FOUND.into_response(),
    };
    let fields = crate::http::login::form_fields(&body);
    let csrf = fields.get("csrf").map(String::as_str).unwrap_or_default();
    let owner: Owner = match guard::form_owner(&app, &parts, csrf).await {
        Ok(owner) => owner,
        Err(refused) => return refused,
    };
    let to = match super::decide(&app, &owner.caller(), &id, approve).await {
        Ok(done) if done["status"] == "failed" => "/inbox?notice=send-failed",
        Ok(_) => "/inbox",
        Err(_) => "/inbox?notice=decide-refused",
    };
    Redirect::to(to).into_response()
}

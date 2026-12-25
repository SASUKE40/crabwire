//! Socket Mode: events, button clicks and `/crabwire` over one WebSocket.

use super::{
    Slack,
    api::Failure,
    approvals, intake,
    workspace::{Backoff, IntakeState, Live},
};
use crate::{app::SharedApp, core::claims};
use futures::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::{sync::Arc, time::Duration};
use tokio::time::{Instant, interval, timeout};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use url::Url;

const CONNECT: Duration = Duration::from_secs(15);
const CHECK: Duration = Duration::from_secs(10);
/// Without any frame for this long, not even an answer to a ping, the connection is dead.
const SILENT: Duration = Duration::from_secs(35);

/// Why a connection ended.
enum End {
    /// Slack asked for a new one.
    Refresh,
    /// It was lost after it had worked.
    Lost,
}

pub async fn run(slack: Arc<Slack>, app: SharedApp, live: Arc<Live>) {
    let mut backoff = Backoff::default();
    loop {
        live.set_intake(IntakeState::Retrying);
        match session(&slack, &app, &live).await {
            Ok(End::Refresh) => {
                backoff = Backoff::default();
                continue;
            }
            Ok(End::Lost) => backoff = Backoff::default(),
            Err(e) => {
                live.note_error("Socket Mode", &e.code());
                if e.is_terminal() {
                    tracing::warn!(space = live.label(), code = e.code(), "Slack refused the app token");
                    live.set_intake(IntakeState::Unavailable);
                    return;
                }
            }
        }
        live.set_intake(IntakeState::Retrying);
        tokio::time::sleep(backoff.next()).await;
    }
}

/// Address of a new connection. It holds a ticket, so it is never logged.
async fn open(slack: &Slack, app: &SharedApp, live: &Live) -> Result<Url, Failure> {
    let env = live.ws.app_token_env.as_deref().unwrap_or_default();
    let Some(token) = claims::secret(app, env) else { return Err(Failure::Refused("not_authed")) };
    let answer = slack.api.call(app, &token, "apps.connections.open", &json!({})).await?;
    let url = answer.body["url"].as_str().and_then(|u| Url::parse(u).ok()).ok_or(Failure::Unknown)?;
    let slack_host = url.host_str().is_some_and(|h| h.ends_with(".slack.com"));
    let trusted = (url.scheme() == "wss" && slack_host) || slack.api.is_stand_in_host(&url);
    if trusted { Ok(url) } else { Err(Failure::Unknown) }
}

async fn session(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>) -> Result<End, Failure> {
    let url = open(slack, app, live).await?;
    let opened = timeout(CONNECT, connect_async(url.as_str())).await;
    let Ok(Ok((mut socket, _))) = opened else { return Err(Failure::Unreachable) };
    let mut check = interval(CHECK);
    let mut heard = Instant::now();
    live.set_intake(IntakeState::Connected);
    loop {
        let frame = tokio::select! {
            frame = socket.next() => frame,
            _ = check.tick() => {
                if heard.elapsed() > SILENT || socket.send(Message::Ping(vec![].into())).await.is_err() {
                    return Ok(End::Lost);
                }
                continue;
            }
        };
        heard = Instant::now();
        let text = match frame {
            Some(Ok(Message::Text(text))) => text,
            Some(Ok(Message::Close(_)) | Err(_)) | None => return Ok(End::Lost),
            Some(Ok(_)) => continue,
        };
        let Ok(mut envelope) = serde_json::from_str::<Value>(&text) else { continue };
        if envelope["type"] == "disconnect" {
            return Ok(End::Refresh);
        }
        // Slack sends an envelope again when it is not confirmed at once, so the work comes later.
        if let Some(id) = envelope["envelope_id"].as_str() {
            let ack = json!({"envelope_id": id}).to_string();
            if socket.send(Message::Text(ack.into())).await.is_err() {
                return Ok(End::Lost);
            }
            let (slack, app, live) = (slack.clone(), app.clone(), live.clone());
            let kind = envelope["type"].as_str().unwrap_or_default().to_string();
            let payload = envelope["payload"].take();
            tokio::spawn(async move { receive(&slack, &app, &live, &kind, payload).await });
        }
    }
}

pub async fn receive(slack: &Arc<Slack>, app: &SharedApp, live: &Arc<Live>, kind: &str, payload: Value) {
    match kind {
        "events_api" if payload["team_id"] == live.ws.team_id.as_str() => {
            live.note_event();
            let event = &payload["event"];
            match event["type"].as_str() {
                Some("user_change" | "team_join") => {
                    let id = event["user"]["id"].as_str().unwrap_or_default();
                    live.forget_user(id, super::workspace::user_label(&event["user"]));
                    app.bus.emit(crate::bus::Event::Changed { topic: "slack_users" });
                }
                _ => intake::event(slack, app, live, event).await,
            }
        }
        "interactive" if payload["type"] == "block_actions" => approvals::clicked(slack, app, live, &payload).await,
        "slash_commands" if payload["command"] == "/crabwire" => intake::slash(slack, app, live, &payload).await,
        _ => {}
    }
}

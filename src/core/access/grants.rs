//! One-off approval links: an agent without owner access asks for one owner-only tool, the owner decides on a page.

use crate::{
    Error, Result,
    app::SharedApp,
    core::{agents, audit},
    http::guard::{self, escape},
    types::Caller,
    util,
};
use axum::{
    Router,
    body::Bytes,
    extract::{Path, State},
    http::{StatusCode, request::Parts},
    response::{IntoResponse, Response},
    routing::get,
};
use rusqlite::{OptionalExtension, params};

const REQUEST_TTL: f64 = 900.0;
const ONCE_TTL: f64 = 600.0;
const MAX_OPEN: i64 = 3;

/// An undecided request.
#[derive(Debug, Clone, PartialEq)]
struct Pending {
    agent: String,
    client_id: String,
    tool: String,
}

/// Creates a link for `tool`, or refuses when the agent has too many open ones.
pub fn request(app: &SharedApp, who: &Caller, tool: &str) -> Result<String> {
    let base = app.cfg.public_url().ok_or_else(|| Error::forbidden("Approval links need a public URL."))?;
    let (token, now) = (util::token(32), util::now());
    app.store.tx(|tx| {
        tx.execute("DELETE FROM owner_grants WHERE expires_at < ?1", [now - 86_400.0])?;
        let open: i64 = tx.query_row(
            "SELECT count(*) FROM owner_grants WHERE agent=?1 AND status='open' AND expires_at>=?2",
            params![who.agent, now],
            |r| r.get(0),
        )?;
        if open >= MAX_OPEN {
            let text = format!("{MAX_OPEN} approval links are already open. Ask the owner to decide on one of them first.");
            return Err(Error::forbidden(text));
        }
        tx.execute(
            "INSERT INTO owner_grants (hash, agent, client_id, tool, created_at, expires_at) VALUES (?1,?2,?3,?4,?5,?6)",
            params![util::sha256_hex(&token), who.agent, who.client_id, tool, now, now + REQUEST_TTL],
        )?;
        Ok(())
    })?;
    audit::record(app, audit::Entry::by(who, "crabwire", "owner_grant_requested").target(tool).outcome("pending", ""));
    Ok(format!("{base}/grant/{token}"))
}

/// Uses up a one-time approval for exactly this credential and tool.
pub fn consume(app: &SharedApp, who: &Caller, tool: &str) -> Result<bool> {
    app.store.with(|c| {
        let used = c.execute(
            "UPDATE owner_grants SET status='used' WHERE hash = (
               SELECT hash FROM owner_grants
               WHERE agent=?1 AND client_id=?2 AND tool=?3 AND status='once' AND expires_at>=?4 LIMIT 1)",
            params![who.agent, who.client_id, tool, util::now()],
        )?;
        Ok(used > 0)
    })
}

fn pending(app: &SharedApp, token: &str) -> Result<Option<Pending>> {
    app.store.with(|c| {
        Ok(c.query_row(
            "SELECT agent, client_id, tool FROM owner_grants WHERE hash=?1 AND status='open' AND expires_at>=?2",
            params![util::sha256_hex(token), util::now()],
            |r| Ok(Pending { agent: r.get(0)?, client_id: r.get(1)?, tool: r.get(2)? }),
        )
        .optional()?)
    })
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Decision {
    Once,
    Always,
    Deny,
}

impl Decision {
    fn parse(text: &str) -> Option<Self> {
        match text {
            "once" => Some(Self::Once),
            "always" => Some(Self::Always),
            "deny" => Some(Self::Deny),
            _ => None,
        }
    }
    fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Always => "always",
            Self::Deny => "deny",
        }
    }
}

/// Settles an open request. `None` when somebody else was faster or it ran out.
fn decide(app: &SharedApp, token: &str, decision: Decision, by: &str) -> Result<Option<Pending>> {
    let Some(request) = pending(app, token)? else { return Ok(None) };
    let now = util::now();
    let settled = app.store.with(|c| {
        Ok(c.execute(
            "UPDATE owner_grants SET status=?2, decided_by=?3, expires_at=?4
             WHERE hash=?1 AND status='open' AND expires_at>=?5",
            params![util::sha256_hex(token), decision.as_str(), by, now + ONCE_TTL, now],
        )? > 0)
    })?;
    if !settled {
        return Ok(None);
    }
    if decision == Decision::Always {
        super::store_owner_access(app, &request.agent, Some(true), by)?;
    }
    let (action, outcome) = match decision {
        Decision::Deny => ("owner_grant_denied", "refused"),
        _ => ("owner_grant_approved", "ok"),
    };
    let entry = audit::Entry::by(&super::owner_session(by), "crabwire", action);
    audit::record(app, entry.target(format!("{}:{}", request.agent, request.tool)).outcome(outcome, decision.as_str()));
    Ok(Some(request))
}

/// `/grant/{token}`; merged into the application by `http::oauth::routes`.
pub fn routes() -> Router<SharedApp> {
    Router::new().route("/grant/{token}", get(show).post(submit))
}

fn gone(app: &SharedApp) -> Response {
    let text = "This link was used, has run out or never existed. Let the agent call the tool again to get a new one.";
    guard::message(app, StatusCode::GONE, "This link no longer works", text)
}

async fn show(State(app): State<SharedApp>, Path(token): Path<String>, parts: Parts) -> Result<Response> {
    let Some(request) = pending(&app, &token)? else { return Ok(gone(&app)) };
    let Some(owner) = guard::page_owner(&app, &parts).await else { return Ok(guard::sign_in_first(&parts.uri)) };
    Ok(ask(&app, &request, &guard::csrf_field(&app, &owner)))
}

fn ask(app: &SharedApp, request: &Pending, csrf: &str) -> Response {
    let agent = escape(&agents::label(app, &request.agent));
    let always = if super::always_offered(app, &request.agent) {
        "<button class=\"quiet\" name=\"decision\" value=\"always\">Always allow</button>"
    } else {
        ""
    };
    let note = if always.is_empty() {
        String::new()
    } else {
        format!(
            " <strong>Always</strong> gives {agent} every owner tool until you switch that off in its access settings."
        )
    };
    let body = format!(
        "<p><strong>{agent}</strong> wants to use a tool that is reserved for you.</p>\
         <dl><dt>Agent</dt><dd><code>agent:{}</code></dd><dt>Tool</dt><dd><code>{}</code></dd>\
         <dt>Signed in as</dt><dd><code>{}</code></dd></dl>\
         <p class=\"note\"><strong>Once</strong> allows one call of this tool within 10 minutes.{note}</p>\
         <form method=\"post\"><input type=\"hidden\" name=\"csrf\" value=\"{csrf}\">\
         <button name=\"decision\" value=\"once\">Allow once</button>{always}\
         <button class=\"quiet\" name=\"decision\" value=\"deny\">Deny</button></form>",
        escape(&request.agent),
        escape(&request.tool),
        escape(&request.client_id),
    );
    guard::page(app, StatusCode::OK, "Allow an owner tool?", &body, "'self'")
}

async fn submit(
    State(app): State<SharedApp>,
    Path(token): Path<String>,
    parts: Parts,
    body: Bytes,
) -> Result<Response, Response> {
    let form = guard::Form::parse(&body);
    let owner = guard::form_owner(&app, &parts, form.get("csrf")).await?;
    settle(&app, &token, form.get("decision"), &owner.label).map_err(IntoResponse::into_response)
}

fn settle(app: &SharedApp, token: &str, decision: &str, by: &str) -> Result<Response> {
    let Some(request) = pending(app, token)? else { return Ok(gone(app)) };
    let decision =
        Decision::parse(decision).filter(|d| *d != Decision::Always || super::always_offered(app, &request.agent));
    let Some(decision) = decision else {
        let text = "Go back and choose one of the buttons.";
        return Ok(guard::message(app, StatusCode::BAD_REQUEST, "Unknown choice", text));
    };
    let Some(request) = decide(app, token, decision, by)? else { return Ok(gone(app)) };
    let agent = agents::label(app, &request.agent);
    let (title, text) = match decision {
        Decision::Once => ("Allowed once", format!("{agent} can call {} once in the next 10 minutes.", request.tool)),
        Decision::Always => ("Allowed", format!("{agent} now has owner access.")),
        Decision::Deny => ("Denied", format!("{agent} was not given {}.", request.tool)),
    };
    Ok(guard::message(app, StatusCode::OK, title, &format!("{text} You can close this page and tell the agent.")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config::test_config, types::AuthKind};
    use serde_json::json;

    fn setup(auth: serde_json::Value) -> (SharedApp, Caller) {
        let app = App::for_tests(test_config(json!({"auth": auth})));
        let who = crate::core::access::agent_caller(&app, "claude", AuthKind::Key, "key:claude").unwrap();
        (app, who)
    }

    fn token(link: &str) -> &str {
        link.strip_prefix("https://crabwire.example.com/grant/").unwrap()
    }

    #[test]
    fn once_covers_one_call_of_one_tool() {
        let (app, who) = setup(json!({"agent_owner_access": false}));
        let link = request(&app, &who, "login_link").unwrap();
        assert_eq!(token(&link).len(), 43);
        assert!(!consume(&app, &who, "login_link").unwrap());
        assert_eq!(settle(&app, token(&link), "once", "session:1").unwrap().status(), 200);
        assert_eq!(settle(&app, token(&link), "once", "session:1").unwrap().status(), 410);
        assert!(!consume(&app, &who, "project_create").unwrap());
        assert!(!consume(&app, &Caller { client_id: "other".into(), ..who.clone() }, "login_link").unwrap());
        assert!(consume(&app, &who, "login_link").unwrap());
        assert!(!consume(&app, &who, "login_link").unwrap());
    }

    #[test]
    fn a_once_approval_runs_out() {
        let (app, who) = setup(json!({"agent_owner_access": false}));
        let link = request(&app, &who, "login_link").unwrap();
        settle(&app, token(&link), "once", "session:1").unwrap();
        app.store.with(|c| Ok(c.execute("UPDATE owner_grants SET expires_at=?1", [util::now() - 1.0])?)).unwrap();
        assert!(!consume(&app, &who, "login_link").unwrap());
    }

    #[test]
    fn at_most_three_open_links() {
        let (app, who) = setup(json!({"agent_owner_access": false}));
        let first = request(&app, &who, "login_link").unwrap();
        request(&app, &who, "login_link").unwrap();
        request(&app, &who, "project_create").unwrap();
        assert_eq!(request(&app, &who, "project_create").unwrap_err().status, 403);
        settle(&app, token(&first), "deny", "session:1").unwrap();
        assert!(request(&app, &who, "project_create").is_ok());
    }

    #[test]
    fn always_is_stored_unless_the_file_forbids_it() {
        let (app, who) = setup(json!({"agent_owner_access": false}));
        let link = request(&app, &who, "login_link").unwrap();
        assert_eq!(settle(&app, token(&link), "maybe", "x").unwrap().status(), 400);
        settle(&app, token(&link), "always", "session:1").unwrap();
        assert!(crate::core::access::agent_caller(&app, "claude", AuthKind::Key, "key:claude").unwrap().owner);

        let (app, who) = setup(json!({"scoped_agents": ["claude"]}));
        let link = request(&app, &who, "login_link").unwrap();
        assert_eq!(settle(&app, token(&link), "always", "x").unwrap().status(), 400);
        assert!(pending(&app, token(&link)).unwrap().is_some());
    }

    #[tokio::test]
    async fn page_escapes_and_offers_choices() {
        let (app, _) = setup(json!({}));
        let request = Pending { agent: "claude".into(), client_id: "<b>".into(), tool: "login_link".into() };
        let res = ask(&app, &request, "tok");
        assert!(res.headers()["content-security-policy"].to_str().unwrap().contains("default-src 'none'"));
        let html = axum::body::to_bytes(res.into_body(), 1 << 20).await.unwrap();
        let html = String::from_utf8_lossy(&html);
        assert!(html.contains("&lt;b&gt;") && !html.contains("<b>") && html.contains("value=\"always\""));
    }
}

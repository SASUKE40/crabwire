//! `report_issue`: a cleaned draft that the owner reviews and files. Nothing here talks to GitHub.

use crate::{Error, Result, app::SharedApp, types::Caller, util};
use regex::Regex;
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::VecDeque,
    fmt::Write as _,
    sync::{LazyLock, Mutex, PoisonError},
};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS issue_drafts (
    id TEXT PRIMARY KEY,
    agent TEXT NOT NULL,
    created_at REAL NOT NULL,
    fields TEXT NOT NULL
);
";

const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
const MAX_URL: usize = 8000;
const MAX_FIELD: usize = 4000;
const MAX_NOTICE: usize = 200;
const MAX_DRAFTS: i64 = 20;
const LOG_LINES: usize = 40;

/// What a report says. Every member is optional for the console; `report_issue` requires the first three.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Fields {
    pub title: String,
    pub what_happened: String,
    pub expected: String,
    pub steps: String,
    pub summary: String,
    pub notes: String,
    pub notice: Option<String>,
}

impl Fields {
    fn cleaned(self) -> Self {
        let clean = |s: String| util::clip(redact(s.trim()).trim(), MAX_FIELD);
        Self {
            title: util::clip(&redact(&self.title).split_whitespace().collect::<Vec<_>>().join(" "), 200),
            what_happened: clean(self.what_happened),
            expected: clean(self.expected),
            steps: clean(self.steps),
            summary: clean(self.summary),
            notes: clean(self.notes),
            notice: self.notice.map(|n| util::clip(redact(n.trim()).trim(), MAX_NOTICE)).filter(|n| !n.is_empty()),
        }
    }
}

/// A saved draft.
#[derive(Debug, Clone, Serialize)]
pub struct Draft {
    pub id: String,
    pub agent: String,
    pub created_at: f64,
    #[serde(flatten)]
    pub fields: Fields,
}

/// A prefilled issue form.
#[derive(Debug, Clone, Serialize)]
pub struct Form {
    pub url: String,
    pub trimmed: bool,
    pub diagnostics: String,
    pub fields: Fields,
}

pub(super) fn draft(app: &SharedApp, who: &Caller, fields: Fields) -> Result<Value> {
    if [&fields.title, &fields.what_happened, &fields.expected].iter().any(|f| f.trim().is_empty()) {
        return Err(Error::invalid("title, what_happened and expected must not be empty."));
    }
    let form = form(app, fields);
    let id = util::new_id("ir_", 12);
    let saved = serde_json::to_string(&form.fields)?;
    let stored = app.store.tx(|tx| {
        let open: i64 = tx.query_row("SELECT count(*) FROM issue_drafts", [], |r| r.get(0))?;
        if open >= MAX_DRAFTS {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO issue_drafts (id, agent, created_at, fields) VALUES (?1,?2,?3,?4)",
            params![id, who.agent, util::now(), saved],
        )?;
        Ok(true)
    })?;
    if !stored {
        return Err(Error::conflict(format!(
            "{MAX_DRAFTS} drafts are waiting already. Ask the owner to file or close some of them in the settings."
        )));
    }
    app.bus.emit(crate::bus::Event::Changed { topic: "issue_drafts" });
    let base = app.cfg.public_url().map(|b| b.trim_end_matches('/').to_string());
    Ok(json!({
        "draft_id": id,
        "issue_url": form.url,
        "review_url": base.map(|b| format!("{b}/settings?report={id}")),
        "trimmed": form.trimmed,
        "fields": form.fields,
        "diagnostics": form.diagnostics,
        "next": "Nothing has been sent. Give the owner review_url. They read the draft there, change what they want, and \
                 file it on GitHub under their own account.",
    }))
}

/// Open drafts, newest first.
pub fn drafts(app: &SharedApp) -> Result<Vec<Draft>> {
    let rows: Vec<(String, String, f64, String)> = app.store.with(|c| {
        let mut q = c.prepare("SELECT id, agent, created_at, fields FROM issue_drafts ORDER BY created_at DESC, id")?;
        let rows = q.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    })?;
    rows.into_iter()
        .map(|(id, agent, created_at, f)| Ok(Draft { id, agent, created_at, fields: serde_json::from_str(&f)? }))
        .collect()
}

pub fn exists(app: &SharedApp, id: &str) -> Result<bool> {
    app.store
        .with(|c| Ok(c.query_row("SELECT 1 FROM issue_drafts WHERE id=?1", [id], |_| Ok(())).optional()?.is_some()))
}

/// Removes a draft. False when there is none.
pub fn close(app: &SharedApp, id: &str) -> Result<bool> {
    let closed = app.store.with(|c| Ok(c.execute("DELETE FROM issue_drafts WHERE id=?1", [id])? > 0))?;
    if closed {
        app.bus.emit(crate::bus::Event::Changed { topic: "issue_drafts" });
    }
    Ok(closed)
}

/// Version and platform, types of the enabled blocks, and the last log lines. Names given by the owner stay out.
pub fn diagnostics(app: &SharedApp) -> String {
    build_diagnostics(app, &log_tail())
}

fn build_diagnostics(app: &SharedApp, log: &[String]) -> String {
    let mut kinds: Vec<String> = app.blocks().values().map(|b| b.cfg().kind.clone()).collect();
    kinds.sort_unstable();
    kinds.dedup();
    let mut out = format!(
        "crabwire {} on {} {}\nblocks: {}\npublic address: {}",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::OS,
        std::env::consts::ARCH,
        kinds.join(", "),
        if app.cfg.public_url().is_some() { "set" } else { "not set" },
    );
    if !log.is_empty() {
        let _ = write!(out, "\nlog:\n{}", log.join("\n"));
    }
    out
}

/// Cleans the texts and builds the address of a prefilled GitHub form, at most 8000 characters. The log is
/// shortened first, then the longest text.
pub fn form(app: &SharedApp, fields: Fields) -> Form {
    form_with(app, fields, log_tail())
}

fn form_with(app: &SharedApp, fields: Fields, mut log: Vec<String>) -> Form {
    let fields = fields.cleaned();
    let mut shown = fields.clone();
    let mut trimmed = false;
    loop {
        let diagnostics = build_diagnostics(app, &log);
        let url = issue_url(&shown, &diagnostics);
        if url.len() <= MAX_URL {
            return Form { url, trimmed, diagnostics, fields };
        }
        trimmed = true;
        if !log.is_empty() {
            // The end of the log is nearest to the problem.
            log.drain(..log.len().div_ceil(4));
            continue;
        }
        let texts =
            [&mut shown.what_happened, &mut shown.expected, &mut shown.steps, &mut shown.summary, &mut shown.notes];
        let Some(longest) = texts.into_iter().max_by_key(|t| t.len()).filter(|t| !t.is_empty()) else {
            return Form { url: format!("{REPOSITORY}/issues/new"), trimmed, diagnostics, fields };
        };
        let keep = longest.chars().count() * 3 / 4;
        *longest = if keep < 8 { String::new() } else { util::clip(longest, keep) };
    }
}

fn issue_url(fields: &Fields, diagnostics: &str) -> String {
    let mut body = String::new();
    for (heading, text) in [
        ("Summary", fields.summary.as_str()),
        ("What happened", &fields.what_happened),
        ("What should have happened", &fields.expected),
        ("Steps", &fields.steps),
        ("Notes", &fields.notes),
        ("Notice", fields.notice.as_deref().unwrap_or_default()),
    ] {
        if !text.is_empty() {
            let _ = write!(body, "## {heading}\n\n{text}\n\n");
        }
    }
    // A longer fence than any in the log, so that the log cannot end it.
    let _ = write!(body, "## Diagnostics\n\n`````text\n{}\n`````\n", diagnostics.replace("`````", "''''"));
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("title", &fields.title)
        .append_pair("body", &body)
        .finish();
    format!("{REPOSITORY}/issues/new?{query}")
}

/// Takes out what looks like a credential or names a person: keys and tokens, private keys, secrets in addresses,
/// email addresses, phone numbers and home directories.
pub fn redact(text: &str) -> String {
    static RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"(?s)-----BEGIN [A-Z ]*PRIVATE KEY-----.*?(?:-----END [A-Z ]*PRIVATE KEY-----|\z)", "[private key]"),
            (r"(?i)\b(bearer|basic)\s+[A-Za-z0-9._~+/=-]{8,}", "$1 [secret]"),
            (r"(?i)\b([a-z][a-z0-9+.-]*://)[^/\s:@]*:[^/\s@]+@", "$1[secret]@"),
            (r"(?i)(/(?:claim|claims/[a-z0-9_-]+|routines/claim|grant|hooks/[a-z0-9_-]+)/)[A-Za-z0-9_-]{8,}", "$1[secret]"),
            (
                r#"(?i)\b([a-z0-9_-]*(?:password|passwd|secret|token|api[_-]?key|authorization|cookie)[a-z0-9_-]*["']?\s*[=:]\s*["']?)[^\s"'&,;\[]{4,}"#,
                "$1[secret]",
            ),
            (
                r"\b(?:crabwire_|sk-|sk_|pk_|rk_|xox[a-z]-|xapp-|xoxe\.|gh[pousr]_|github_pat_|glpat-|capy_|whsec_|AKIA|AIza|ya29\.|npm_|hf_)[A-Za-z0-9._-]{8,}",
                "[secret]",
            ),
            (r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{4,}\.[A-Za-z0-9_-]*", "[secret]"),
            (r"\b[0-9]{5,16}:[A-Za-z0-9_-]{30,}", "[secret]"),
            (r"[A-Za-z0-9._%+-]+@[A-Za-z0-9-]+(?:\.[A-Za-z0-9-]+)+", "[email]"),
            (r"(?i)(/(?:home|Users)/|[A-Z]:\\Users\\)[^/\\\s:]+", "$1[user]"),
            (r"\+[1-9][0-9 ().-]{6,18}[0-9]\b", "[phone]"),
            // Anything else that long and that mixed is more likely a key than a word.
            (r"\b[A-Fa-f0-9]{40,}\b", "[secret]"),
            (r"\b[A-Za-z0-9_-]{43,}\b", "[secret]"),
        ]
        .into_iter()
        .filter_map(|(pattern, with)| Some((Regex::new(pattern).ok()?, with)))
        .collect()
    });
    let mut out = text.to_string();
    for (pattern, with) in RULES.iter() {
        out = pattern.replace_all(&out, *with).into_owned();
    }
    out
}

static LOG: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());

/// The last warnings and errors, cleaned.
fn log_tail() -> Vec<String> {
    LOG.lock().unwrap_or_else(PoisonError::into_inner).iter().cloned().collect()
}

/// Keeps the last warnings and errors for issue reports. Add it to the subscriber at start.
pub struct LogTail;

impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for LogTail {
    fn on_event(&self, event: &tracing::Event<'_>, _: tracing_subscriber::layer::Context<'_, S>) {
        struct Text(String);
        impl tracing::field::Visit for Text {
            fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn std::fmt::Debug) {
                let _ = match field.name() {
                    "message" => write!(self.0, " {value:?}"),
                    name => write!(self.0, " {name}={value:?}"),
                };
            }
        }
        let meta = event.metadata();
        if *meta.level() > tracing::Level::WARN {
            return;
        }
        let mut text = Text(format!("{} {} {}:", util::iso(util::now()), meta.level(), meta.target()));
        event.record(&mut text);
        let line = util::clip(&redact(&text.0).replace(['\n', '\r'], " "), 300);
        let mut log = LOG.lock().unwrap_or_else(PoisonError::into_inner);
        if log.len() == LOG_LINES {
            log.pop_front();
        }
        log.push_back(line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, config};

    fn app() -> SharedApp {
        App::for_tests(config::test_config(json!({})))
    }
    fn fields() -> Fields {
        Fields {
            title: "Send\nfails".into(),
            what_happened: "Error 500".into(),
            expected: "It is sent".into(),
            ..Fields::default()
        }
    }

    #[test]
    fn redacts_secrets_and_people() {
        for (text, gone) in [
            ("key crabwire_AbCdEf0123456789xyz", "AbCdEf"),
            ("Authorization: Bearer abc.def-ghi_jkl", "ghi_jkl"),
            (concat!("SLACK_BOT_TOKEN=xoxb-", "1-2-abcdefgh"), "abcdefgh"),
            ("{\"password\": \"hunter2hunter2\"}", "hunter2"),
            ("https://me:pa55word@example.org/x", "pa55word"),
            ("https://crabwire.example.com/claim/AbC123_def-456", "AbC123"),
            ("mail jo.doe@example.org now", "jo.doe"),
            ("call +49 170 1234567", "1234567"),
            ("/home/jodoe/.config and C:\\Users\\jodoe\\x", "jodoe"),
            (concat!("bot 123456:", "AAbbCCddEEffGGhhIIjjKKllMMnnOOppQQ"), "AAbbCC"),
            ("-----BEGIN PRIVATE KEY-----\nMIIabc\n", "MIIabc"),
        ] {
            let out = redact(text);
            assert!(!out.contains(gone), "{out}");
        }
        let plain =
            "Error executing tool send: no such target 'agent:codex' (h_0f3a9c1be27d4456) at 2026-01-05T09:00:00";
        assert_eq!(redact(plain), plain);
    }

    #[test]
    fn drafts_are_saved_and_closed() {
        let app = app();
        let who = Caller::system("test");
        let out = draft(&app, &who, fields()).unwrap();
        let id = out["draft_id"].as_str().unwrap();
        assert!(id.starts_with("ir_"));
        assert_eq!(out["review_url"], format!("https://crabwire.example.com/settings?report={id}"));
        assert_eq!((&out["fields"]["title"], &out["trimmed"]), (&json!("Send fails"), &json!(false)));
        let url = url::Url::parse(out["issue_url"].as_str().unwrap()).unwrap();
        assert!(url.query_pairs().any(|(k, v)| k == "title" && v == "Send fails"));
        assert_eq!(drafts(&app).unwrap()[0].fields.expected, "It is sent");
        assert!(exists(&app, id).unwrap() && close(&app, id).unwrap());
        assert!(!close(&app, id).unwrap());
        assert!(draft(&app, &who, Fields { expected: " ".into(), ..fields() }).is_err());
    }

    #[test]
    fn at_most_twenty_drafts() {
        let app = app();
        let who = Caller::system("test");
        for _ in 0..20 {
            draft(&app, &who, fields()).unwrap();
        }
        assert_eq!(draft(&app, &who, fields()).unwrap_err().status, 409);
    }

    #[test]
    fn long_reports_lose_the_log_first() {
        let app = app();
        let log: Vec<String> = (0..40).map(|n| format!("line {n} {}", "x ".repeat(100))).collect();
        let short = form_with(&app, fields(), log.clone());
        assert!(short.trimmed && short.url.len() <= MAX_URL);
        assert!(short.url.contains("Error+500") && !short.url.contains("line+0+") && short.url.contains("line+39+"));

        let long = Fields { what_happened: "\u{e4} ".repeat(5000), steps: "one step".into(), ..fields() };
        let long = form_with(&app, long, log);
        assert!(long.trimmed && long.url.len() <= MAX_URL);
        assert!(long.url.contains("one+step") && !long.diagnostics.contains("log:"));
        assert!(long.fields.what_happened.chars().count() <= MAX_FIELD);
    }
}

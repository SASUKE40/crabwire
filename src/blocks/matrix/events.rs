//! Reading room messages.

use serde_json::Value;

/// A message somebody wrote, without markup of the protocol.
#[derive(Debug, Default, PartialEq)]
pub(super) struct Incoming {
    pub id: String,
    pub sender: String,
    pub text: String,
    /// Root event of its thread.
    pub thread: Option<String>,
    pub reply_to: Option<String>,
    pub mentioned: bool,
    pub at: f64,
}

/// `None` for the bot's own messages, edits and everything that is not text.
pub(super) fn read(event: &Value, bot: &str, bot_name: Option<&str>) -> Option<Incoming> {
    let text = |v: &Value| v.as_str().filter(|s| !s.is_empty()).map(str::to_string);
    let (id, sender, content) = (text(&event["event_id"])?, text(&event["sender"])?, &event["content"]);
    let relation = &content["m.relates_to"];
    if event["type"] != "m.room.message"
        || sender == bot
        || !matches!(content["msgtype"].as_str(), Some("m.text" | "m.emote"))
        || relation["rel_type"] == "m.replace"
    {
        return None;
    }
    let replied = text(&relation["m.in_reply_to"]["event_id"]);
    let body = content["body"].as_str()?;
    let body = if replied.is_some() { without_quote(body) } else { body };
    let listed = content["m.mentions"]["user_ids"].as_array().is_some_and(|ids| ids.iter().any(|id| id == bot));
    let after = after_mention(body, bot, bot_name);
    Some(Incoming {
        id,
        sender,
        text: after.unwrap_or(body).to_string(),
        thread: if relation["rel_type"] == "m.thread" { text(&relation["event_id"]) } else { None },
        reply_to: replied.filter(|_| relation["is_falling_back"] != true),
        mentioned: listed || after.is_some(),
        at: event["origin_server_ts"].as_f64().unwrap_or(0.0) / 1000.0,
    })
}

/// Drops the copy of the answered message that clients put in front: `> <@user:server> ...`, then an empty line.
fn without_quote(body: &str) -> &str {
    if !body.starts_with("> <@") && !body.starts_with("> * <@") {
        return body;
    }
    let mut rest = body;
    while rest.starts_with('>') {
        rest = rest.split_once('\n').map_or("", |(_, after)| after);
    }
    rest.strip_prefix('\n').unwrap_or(rest)
}

/// Text after the bot's id or name, when the message starts with one.
fn after_mention<'a>(body: &'a str, bot: &str, bot_name: Option<&str>) -> Option<&'a str> {
    let body = body.trim_start();
    let name = bot_name.map(str::trim).filter(|n| !n.is_empty());
    let at_name = name.map(|n| format!("@{n}"));
    [Some(bot), at_name.as_deref(), name].into_iter().flatten().find_map(|name| {
        let rest = after_name(body, name)?;
        let ends = rest.is_empty() || rest.starts_with([',', ':']) || rest.starts_with(char::is_whitespace);
        ends.then(|| rest.strip_prefix([',', ':']).unwrap_or(rest).trim_start())
    })
}

/// `text` without the leading `name`, in any case.
fn after_name<'a>(text: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = text.chars();
    for wanted in name.chars() {
        let found = rest.next()?;
        if found != wanted && !found.to_lowercase().eq(wanted.to_lowercase()) {
            return None;
        }
    }
    Some(rest.as_str())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const BOT: &str = "@crabwire:m.example";

    fn read_with(content: Value) -> Option<Incoming> {
        let event = json!({"type": "m.room.message", "event_id": "$e", "sender": "@dana:m.example",
                           "origin_server_ts": 1500, "content": content});
        read(&event, BOT, Some("Crab Wire"))
    }

    fn text_of(body: &str) -> (String, bool) {
        let m = read_with(json!({"msgtype": "m.text", "body": body})).unwrap();
        (m.text, m.mentioned)
    }

    #[test]
    fn mentions_at_the_start_are_removed() {
        for (body, text) in
            [("@crabwire:m.example: hi", "hi"), ("crab wire, hi", "hi"), ("@Crab WIRE  hi", "hi"), ("Crab Wire", "")]
        {
            assert_eq!(text_of(body), (text.into(), true), "{body}");
        }
        for body in ["Crab Wired pass", "ask Crab Wire", "@crabwire:m.example.org hi", "hi"] {
            assert_eq!(text_of(body), (body.into(), false), "{body}");
        }
        let listed = json!({"msgtype": "m.text", "body": "do it, crabwire", "m.mentions": {"user_ids": [BOT]}});
        let m = read_with(listed).unwrap();
        assert!(m.mentioned);
        assert_eq!((m.text.as_str(), m.at), ("do it, crabwire", 1.5));
    }

    #[test]
    fn relations() {
        let reply = json!({"msgtype": "m.emote", "body": "> <@a:b> old\n> more\n\nnew\n> kept",
                           "m.relates_to": {"m.in_reply_to": {"event_id": "$old"}}});
        let m = read_with(reply).unwrap();
        assert_eq!((m.text.as_str(), m.reply_to.as_deref(), m.thread), ("new\n> kept", Some("$old"), None));

        let thread = json!({"msgtype": "m.text", "body": "> own quote", "m.relates_to": {
            "rel_type": "m.thread", "event_id": "$root", "is_falling_back": true, "m.in_reply_to": {"event_id": "$x"}}});
        let m = read_with(thread).unwrap();
        assert_eq!((m.text.as_str(), m.thread.as_deref(), m.reply_to), ("> own quote", Some("$root"), None));

        let edit = json!({"msgtype": "m.text", "body": "* x", "m.relates_to": {"rel_type": "m.replace"}});
        assert_eq!(read_with(edit), None);
        assert_eq!(read_with(json!({"msgtype": "m.notice", "body": "x"})), None);
        assert_eq!(read_with(json!({})), None);
        let own = json!({"type": "m.room.message", "event_id": "$e", "sender": BOT,
                         "content": {"msgtype": "m.text", "body": "x"}});
        assert_eq!(read(&own, BOT, None), None);
    }
}

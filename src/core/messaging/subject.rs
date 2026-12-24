//! One-line subjects, titles and wake texts (docs/spec/10-core.md 5.2, docs/spec/30 B.2).

use crate::types::Trust;
use regex::Regex;
use std::sync::LazyLock;

pub const TITLE_CHARS: usize = 80;
pub const SUBJECT_CHARS: usize = 159;
const SENDER_CHARS: usize = 44;
const PLACE_CHARS: usize = 45;
const EXCERPT_CHARS: usize = 90;

/// Pattern and replacement, applied in order.
static MARKUP: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
    [
        (r"(?m)^\s*(```|~~~)[\w+-]*\s*$", " "),
        (r"!?\[([^\]\n]*)\]\([^)\s]*(?:\s[^)\n]*)?\)", "$1"),
        (r"<(?:https?|mailto):[^|>\s]+\|([^>\n]*)>", "$1"),
        (r"<#[A-Z0-9]+\|([^>\n]*)>", "#$1"),
        (r"<[@!#][^>\n]*>", " "),
        (r"<?\bhttps?://[^\s<>]+>?", " "),
        (r"\bh_[0-9a-f]{16}\b", " "),
        (r"</?[A-Za-z][^<>\n]*>", " "),
        (r"(?m)^\s*(?:(?:>|#{1,6}\s|[-*+]\s|\d+[.)]\s)\s*)+", ""),
        (r"\*{1,3}([^*\n]+)\*{1,3}", "$1"),
        (r"~~([^~\n]+)~~", "$1"),
        (r"(^|\W)_{1,3}([^_\n]+)_{1,3}(\W|$)", "$1$2$3"),
        (r"`+", ""),
        (r"(^|\s)@(\w)", "$1$2"),
        (r"&nbsp;", " "),
        (r"&lt;", "<"),
        (r"&gt;", ">"),
        (r"&quot;", "\""),
        (r"&#0*39;|&apos;", "'"),
        (r"&amp;", "&"),
    ]
    .into_iter()
    .map(|(pattern, with)| (Regex::new(pattern).unwrap(), with))
    .collect()
});

/// Plain text on one line: no markup, links, mentions, handles or control characters.
pub fn clean(text: &str) -> String {
    let mut out = text.replace("\r\n", "\n");
    for (pattern, with) in MARKUP.iter() {
        out = pattern.replace_all(&out, *with).into_owned();
    }
    let out: String = out.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cuts at a word boundary when there is one. The limit includes the closing `...`.
pub fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let head: String = text.chars().take(max.saturating_sub(3)).collect();
    let on_boundary = text[head.len()..].starts_with(char::is_whitespace);
    let kept = match head.rfind(char::is_whitespace) {
        Some(at) if !on_boundary && at > 0 => &head[..at],
        _ => &head,
    };
    format!("{}...", kept.trim_end())
}

/// `<sender>[ (<trust>)][ <place>][ <verb>]: <text>`. The owner's own agents carry no trust label either.
pub fn line(sender: &str, trust: &str, place: &str, verb: &str, text: &str) -> String {
    let mut prefix = cut(&clean(sender), SENDER_CHARS);
    if !matches!(trust, "" | "system") && !Trust::parse(trust).is_owner_level() {
        prefix = format!("{prefix} ({trust})");
    }
    for part in [cut(&clean(place), PLACE_CHARS).as_str(), verb] {
        if !part.is_empty() {
            prefix = format!("{prefix} {part}");
        }
    }
    let room = SUBJECT_CHARS.saturating_sub(prefix.chars().count() + 2).min(EXCERPT_CHARS);
    match cut(&clean(text), room) {
        rest if rest.is_empty() => prefix,
        rest => format!("{prefix}: {rest}"),
    }
}

/// First usable of an authored title, the first line of the body, and a fallback.
pub fn display(title: Option<&str>, body: &str, fallback: &str) -> String {
    let lines = title.into_iter().chain(body.lines());
    let found = lines.map(clean).find(|l| !l.is_empty()).unwrap_or_else(|| clean(fallback));
    cut(&found, TITLE_CHARS)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleaning_leaves_plain_words() {
        for (raw, want) in [
            ("# Fix **the** `retry` _now_", "Fix the retry now"),
            ("see [the docs](https://x.example/a) and https://y.example", "see the docs and"),
            ("<@U123> look at <https://x.example|this>\n> quoted\n- item", "look at this quoted item"),
            ("answer h_0123456789abcdef please", "answer please"),
            ("keep snake_case_names and a@b.example", "keep snake_case_names and a@b.example"),
            ("@codex a &lt;b&gt; &amp;amp;\u{7}", "codex a <b> &amp;"),
            ("h_0123456789abcdef", ""),
        ] {
            assert_eq!(clean(raw), want, "{raw}");
        }
    }

    #[test]
    fn cuts_at_words_inside_the_limit() {
        assert_eq!(cut("one two three", 13), "one two three");
        assert_eq!(cut("one two three four", 13), "one two...");
        assert_eq!(cut("one two thr four", 14), "one two thr...");
        assert_eq!(cut("ééééééééééé", 8), "ééééé...");
        assert_eq!(cut("abc", 2), "...");
    }

    #[test]
    fn subject_lines() {
        assert_eq!(line("Claude", "owner-agent", "", "asks", "by bare name"), "Claude asks: by bare name");
        assert_eq!(line("Dana", "external", "in Slack #ops", "asks", "x"), "Dana (external) in Slack #ops asks: x");
        assert_eq!(line("Codex", "agent", "", "replies", ""), "Codex (agent) replies");
        let long = line(&"s ".repeat(60), "external", &"p ".repeat(60), "asks", &"word ".repeat(100));
        assert!(long.chars().count() <= SUBJECT_CHARS, "{long}");
    }

    #[test]
    fn titles() {
        assert_eq!(display(None, "\n\nh_0123456789abcdef\n## Real title\nx", "f"), "Real title");
        assert_eq!(display(Some(" "), "", "Webhook event"), "Webhook event");
    }
}

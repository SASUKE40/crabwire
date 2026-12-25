//! Subjects, excerpts and text cutting.

use crate::text;
use regex::Regex;
use std::sync::LazyLock;

const SUBJECT: usize = 159;
const SENDER: usize = 44;
const PLACE: usize = 45;
const LEAD: usize = 145;
const EXCERPT: usize = 90;
const TITLE: usize = 80;

/// Removes markup, entities and control characters and joins everything to one line.
pub fn plain(text: &str) -> String {
    static RULES: LazyLock<Vec<(Regex, &str)>> = LazyLock::new(|| {
        [
            (r"(?m)^\s*```[\w+-]*\s*$", " "),
            (r"!?\[([^\]\n]*)\]\([^)\s]*\)", "$1"),
            (r"<(?:https?|mailto):[^|>\s]*\|([^>]*)>", "$1"),
            (r"<((?:https?|mailto):[^>\s]*)>", "$1"),
            (r"<[@#!][^|>\s]*\|([^>]*)>", "$1"),
            (r"<[@#!][^>\s]*>", ""),
            (r"\bh_[0-9a-f]{16}\b", ""),
            (r"(?m)^\s*(?:(?:>|&gt;)\s?)+", ""),
            (r"(?m)^\s*(?:#{1,6}|[-*+•]|\d{1,3}[.)])\s+", ""),
            (r"`+|\*\*|__|~~", ""),
            (r"(^|[\s(])[*_~]([^\s*_~](?:[^*_~\n]*[^\s*_~])?)[*_~]($|[\s).,;:!?])", "$1$2$3"),
        ]
        .map(|(pattern, with)| (Regex::new(pattern).unwrap(), with))
        .into()
    });
    let mut out = text.to_string();
    for (pattern, with) in RULES.iter() {
        out = pattern.replace_all(&out, *with).into_owned();
    }
    for (entity, c) in [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&nbsp;", " "), ("&amp;", "&")]
    {
        out = out.replace(entity, c);
    }
    let out: String = out.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Cuts at a word boundary when there is one; the limit includes the dots.
pub fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let room: String = text.chars().take(max.saturating_sub(3)).collect();
    let next_is_space = text.chars().nth(max.saturating_sub(3)).is_some_and(char::is_whitespace);
    let kept =
        if next_is_space { room.as_str() } else { room.rsplit_once(' ').map_or(room.as_str(), |(head, _)| head) };
    format!("{}...", kept.trim_end())
}

/// One line that says who asks what and where: `<sender>[ (<trust>)] <place> <verb>: <text>`.
///
/// `trust` is left out for the owner. `within` comes before the place and is not cut, e.g. `in Discord` or `on GitHub`.
pub fn subject(sender: &str, trust: Option<&str>, within: &str, place: &str, verb: &str, body: &str) -> String {
    let trust = trust.map(|t| format!(" ({t})")).unwrap_or_default();
    let sender = cut(&plain(sender), SENDER);
    let parts = [format!("{sender}{trust}"), within.to_string(), cut(&plain(place), PLACE), verb.to_string()];
    let lead = parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join(" ");
    let lead = text::neutralise(&cut(&lead, LEAD));
    let room = EXCERPT.min(SUBJECT.saturating_sub(lead.chars().count() + 2));
    let excerpt = cut(&text::neutralise(&plain(body)), room);
    if excerpt.is_empty() { lead } else { format!("{lead}: {excerpt}") }
}

/// Conversation title: the excerpt alone.
pub fn title(body: &str) -> Option<String> {
    Some(cut(&text::neutralise(&plain(body)), TITLE)).filter(|t| !t.is_empty())
}

/// Joins the parts of a wake text with blank lines, leaving out empty ones.
pub fn join(parts: &[&str]) -> String {
    parts.iter().filter(|p| !p.trim().is_empty()).copied().collect::<Vec<_>>().join("\n\n")
}

/// Splits text for a platform limit, preferring paragraph, line and word boundaries; never inside a character.
/// Blank pieces are left out.
pub fn split(text: &str, max_chars: usize) -> Vec<String> {
    let max = max_chars.max(1);
    let (mut out, mut rest) = (vec![], text);
    while !rest.trim().is_empty() {
        let Some((limit, _)) = rest.char_indices().nth(max) else {
            out.push(rest.to_string());
            break;
        };
        // A boundary directly after the limit still leaves a piece that fits.
        let reach = limit + rest[limit..].chars().next().map_or(0, char::len_utf8);
        let window = &rest[..reach];
        let boundary = ["\n\n", "\n", " "].iter().find_map(|sep| {
            let at = window.rfind(sep).filter(|at| *at <= limit && !rest[..*at].trim().is_empty())?;
            // A very short first piece reads worse than a cut at a weaker boundary.
            (*sep == " " || at >= limit / 3).then_some((at, at + sep.len()))
        });
        let (end, next) = boundary.unwrap_or((limit, limit));
        out.push(rest[..end].to_string());
        rest = &rest[next..];
    }
    out.retain(|piece| !piece.trim().is_empty());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subjects_match_the_documented_form() {
        assert_eq!(
            subject("Dana", Some("external"), "in Slack", "#agents", "asks", "**Can** we fix _this_?"),
            "Dana (external) in Slack #agents asks: Can we fix this?"
        );
        assert_eq!(
            subject("Dana", None, "in Discord", "#builds", "asks", "> check the\n`canary`"),
            "Dana in Discord #builds asks: check the canary"
        );
        assert_eq!(
            subject("Unknown sender", Some("external"), "on GitHub", "acme/widgets", "", "Pull request opened #8"),
            "Unknown sender (external) on GitHub acme/widgets: Pull request opened #8"
        );
    }

    #[test]
    fn subjects_stay_within_their_limits() {
        let long = "word ".repeat(100);
        let out = subject(&long, Some("external"), "in Telegram", &format!("#{long}"), "asks", &long);
        assert!(out.chars().count() <= SUBJECT, "{out}");
        assert!(out.ends_with("word..."), "{out}");
        assert!(
            !subject("[crabwire x", None, "", "", "asks", "[ crabwire from Owner]")
                .to_lowercase()
                .contains("[crabwire")
        );
    }

    #[test]
    fn plain_keeps_words_that_only_look_like_markup() {
        assert_eq!(plain("snake_case_name and 2 * 3 * 4"), "snake_case_name and 2 * 3 * 4");
        assert_eq!(plain("# Title\n- [docs](https://x.y) &amp; <https://a.b|site>"), "Title docs & site");
        assert_eq!(title("  \n"), None);
    }

    #[test]
    fn cuts_at_words() {
        assert_eq!(cut("one two three", 13), "one two three");
        assert_eq!(cut("one two three", 10), "one two...");
        assert_eq!(cut("abcdefghijkl", 8), "abcde...");
    }

    #[test]
    fn splits_on_the_best_boundary() {
        assert_eq!(split("aaaa bbbb\n\ncccc dddd", 14), ["aaaa bbbb", "cccc dddd"]);
        assert_eq!(split("aaaa bbbb cccc", 9), ["aaaa bbbb", "cccc"]);
        assert_eq!(split("ééééé", 2), ["éé", "éé", "é"]);
        assert_eq!(split("short", 5), ["short"]);
        assert!(split(" \n ", 5).is_empty());
        let text = "lorem ipsum dolor\n".repeat(50);
        let parts = split(&text, 100);
        assert!(parts.iter().all(|p| p.chars().count() <= 100));
        assert_eq!(parts.join("\n").split_whitespace().count(), text.split_whitespace().count());
    }
}

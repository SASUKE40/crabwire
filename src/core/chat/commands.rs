//! In-chat commands: what a person typed, before anybody checks whether they may.

use regex::Regex;
use std::sync::LazyLock;

#[derive(Debug, Clone, PartialEq)]
pub enum Command {
    /// `/use name`; empty when the name is missing.
    Use(String),
    UseDefault,
    Who,
    Agents,
    Help,
    /// `@name rest`
    OneOff {
        name: String,
        rest: String,
    },
    /// Text to pass on as it stands, without looking for a target in it.
    Literal(String),
}

/// Reads a command from an addressed message. `slash` tells whether `/use` and the like are commands in plain text;
/// Slack has its own slash command instead.
pub fn parse(text: &str, slash: bool) -> Option<Command> {
    static ONE_OFF: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?s)^\s*@([^\s@:,]+)[:,]?\s(.*)$").unwrap());
    let trimmed = text.trim_start();
    if slash {
        if let Some(rest) = trimmed.strip_prefix("//") {
            return Some(Command::Literal(format!("/{rest}")));
        }
        if let Some(rest) = trimmed.strip_prefix('/') {
            return words(rest);
        }
    }
    let found = ONE_OFF.captures(text)?;
    (!found[2].trim().is_empty()).then(|| Command::OneOff { name: found[1].into(), rest: found[2].into() })
}

/// Reads a native command: `use codex`, `who`, `agents` or `send /text`, with or without a leading slash.
pub fn parse_native(text: &str) -> Command {
    let text = text.trim();
    let text = text.strip_prefix('/').unwrap_or(text);
    if let Some((verb, rest)) = text.split_once(char::is_whitespace)
        && verb.eq_ignore_ascii_case("send")
        && rest.trim_start().starts_with('/')
    {
        return Command::Literal(rest.trim_start().to_string());
    }
    words(text).unwrap_or(Command::Help)
}

fn words(text: &str) -> Option<Command> {
    let (verb, rest) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    let rest = rest.trim();
    match (verb.to_ascii_lowercase().as_str(), rest) {
        ("use", rest) if rest.eq_ignore_ascii_case("default") => Some(Command::UseDefault),
        ("use", rest) => Some(Command::Use(rest.strip_prefix('@').unwrap_or(rest).to_string())),
        ("who", "") => Some(Command::Who),
        ("agents", "") => Some(Command::Agents),
        _ => None,
    }
}

/// The first word when it could be a slug, and the text after it and its separator.
pub fn leading_word(text: &str) -> Option<(&str, &str)> {
    static WORD: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\s*([A-Za-z0-9][A-Za-z0-9-]{0,39})(?:[:,]\s*|\s+|$)").unwrap());
    let found = WORD.captures(text)?;
    Some((found.get(1)?.as_str(), &text[found.get(0)?.end()..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slash_commands() {
        let p = |t| parse(t, true);
        assert_eq!(p("/use CI Deploy"), Some(Command::Use("CI Deploy".into())));
        assert_eq!(p("/USE default"), Some(Command::UseDefault));
        assert_eq!(p("/who"), Some(Command::Who));
        assert_eq!(p("/Agents "), Some(Command::Agents));
        for text in ["/who now", "/use_more", "/use@otherbot x", "some /who", "/deploy app"] {
            assert_eq!(p(text), None, "{text}");
        }
        assert_eq!(p("//use  keeps "), Some(Command::Literal("/use  keeps ".into())));
        assert_eq!(parse("/who", false), None);
    }

    #[test]
    fn one_offs_keep_their_whitespace() {
        let one = |name: &str, rest: &str| Some(Command::OneOff { name: name.into(), rest: rest.into() });
        assert_eq!(parse("@codex  a  b\n c ", true), one("codex", " a  b\n c "));
        assert_eq!(parse("@codex: go", false), one("codex", "go"));
        assert_eq!(parse("@codex", true), None);
    }

    #[test]
    fn native_commands() {
        assert_eq!(parse_native("use codex"), Command::Use("codex".into()));
        assert_eq!(parse_native("/who"), Command::Who);
        assert_eq!(parse_native("send /deploy now"), Command::Literal("/deploy now".into()));
        assert_eq!(parse_native("send hello"), Command::Help);
        assert_eq!(parse_native(""), Command::Help);
    }

    #[test]
    fn leading_words() {
        assert_eq!(leading_word("helper: check  this"), Some(("helper", "check  this")));
        assert_eq!(leading_word("helper"), Some(("helper", "")));
        assert_eq!(leading_word("don't"), None);
    }
}

//! Who can answer: the target list as chat sees it, and matching the names people type.

use super::ports;
use crate::{Result, app::SharedApp, config::BlockCfg, core::targets, types::*};
use std::collections::BTreeMap;

/// Targets in rank order, with the block's own aliases.
#[derive(Default)]
pub struct Directory {
    pub rows: Vec<Target>,
    aliases: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub enum Match {
    One(Box<Target>),
    /// Up to five names to choose from.
    Many(Vec<String>),
    None,
}

/// What `captain` on its own means.
pub enum Captain {
    One(Box<Target>),
    Ambiguous,
    /// No Captain exists, so the word means nothing special.
    Unknown,
}

impl Directory {
    pub async fn load(app: &SharedApp, cfg: &BlockCfg) -> Result<Self> {
        let rows = ports::targets(app).await?.into_iter().filter(|t| t.block != cfg.name).collect();
        let aliases = cfg.raw["target_aliases"].as_object().into_iter().flatten();
        let aliases = aliases.filter_map(|(k, v)| Some((k.to_lowercase(), v.as_str()?.to_lowercase()))).collect();
        Ok(Self { rows, aliases })
    }

    /// Only what the caller may know about.
    pub fn shown_to(mut self, app: &SharedApp, who: &Caller) -> Result<Self> {
        let mut rows = vec![];
        for row in self.rows {
            if targets::is_shown(app, who, &row)? {
                rows.push(row);
            }
        }
        self.rows = rows;
        Ok(self)
    }

    /// Exact slug; the block's aliases win. The first row wins a contested slug.
    pub fn by_slug(&self, slug: &str) -> Option<&Target> {
        let slug = slug.to_lowercase();
        if slug == "captain" {
            return None;
        }
        let own = |s: &str| self.rows.iter().find(|t| t.slugs.iter().any(|x| x == s));
        match self.aliases.get(&slug) {
            Some(to) => self.rows.iter().find(|t| t.address.eq_ignore_ascii_case(to)).or_else(|| own(to)),
            None => own(&slug),
        }
    }

    /// A stored or configured target: an address or a slug.
    pub fn lookup(&self, target: &str) -> Option<&Target> {
        self.rows.iter().find(|t| t.address.eq_ignore_ascii_case(target)).or_else(|| self.by_slug(target))
    }

    pub fn captain(&self, app: &SharedApp) -> Result<Captain> {
        let mut captains = self.rows.iter().filter(|t| t.kind == "captain");
        let Some(first) = captains.next() else { return Ok(Captain::Unknown) };
        if captains.next().is_none() {
            return Ok(Captain::One(Box::new(first.clone())));
        }
        let default = ports::route(app, None)?.and_then(|r| self.lookup(&r.to));
        Ok(default.filter(|t| t.kind == "captain").map_or(Captain::Ambiguous, |t| Captain::One(Box::new(t.clone()))))
    }

    /// Finds a target by the name a person typed: exact slug, exact name, prefix, then similarity.
    pub fn resolve(&self, query: &str, visible: impl Fn(&Target) -> bool) -> Match {
        if let Some(target) = self.by_slug(query).filter(|t| visible(t)) {
            return Match::One(Box::new(target.clone()));
        }
        let query = fold(query);
        if query.is_empty() {
            return Match::None;
        }
        let rows: Vec<&Target> = self.rows.iter().filter(|t| visible(t)).collect();
        let slug = |t: &Target, test: &dyn Fn(&str) -> bool| t.slugs.iter().any(|s| test(&fold(s)));
        let long = query.chars().count() >= 2;
        let steps: [&dyn Fn(&Target) -> bool; 4] = [
            &|t| slug(t, &|s| s == query),
            &|t| fold(&t.name) == query,
            &|t| long && (slug(t, &|s| s.starts_with(&query)) || fold(&t.name).starts_with(&query)),
            &|t| slug(t, &|s| similarity(s, &query) >= 0.75) || similarity(&fold(&t.name), &query) >= 0.75,
        ];
        for step in steps {
            let mut hits: Vec<&Target> = vec![];
            for &t in rows.iter().filter(|t| step(t)) {
                if !hits.iter().any(|h| h.address == t.address) {
                    hits.push(t);
                }
            }
            match hits.as_slice() {
                [] => {}
                [one] => return Match::One(Box::new((*one).clone())),
                many => return Match::Many(labels(&many[..many.len().min(5)])),
            }
        }
        Match::None
    }

    /// Up to three slugs that a mistyped word may have meant.
    pub fn near(&self, word: &str) -> Vec<String> {
        let word = word.to_lowercase();
        let len = word.chars().count();
        if len < 4 {
            return vec![];
        }
        let allowed = (len / 4).clamp(1, 2);
        let slugs = self.rows.iter().flat_map(|t| &t.slugs);
        let mut near: Vec<(usize, &String)> = slugs.map(|s| (distance(&word, s), s)).collect();
        near.retain(|(d, _)| (1..=allowed).contains(d));
        near.sort();
        near.dedup();
        near.into_iter().take(3).map(|(_, s)| s.clone()).collect()
    }
}

/// Display names, or slugs where two of them have the same name.
fn labels(rows: &[&Target]) -> Vec<String> {
    let twice = |name: &str| rows.iter().filter(|t| display(t) == name).count() > 1;
    rows.iter().map(|t| if twice(&display(t)) { slug_of(t) } else { display(t) }).collect()
}

/// Name shown to people.
pub fn display(target: &Target) -> String {
    [&target.name, &target.id].into_iter().find(|s| !s.is_empty()).unwrap_or(&target.address).clone()
}

pub fn slug_of(target: &Target) -> String {
    target.slugs.first().unwrap_or(&target.id).clone()
}

fn fold(text: &str) -> String {
    text.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect()
}

/// 2 x matching characters / total length, matching the longest common block first and then both sides of it.
fn similarity(a: &str, b: &str) -> f64 {
    fn matching(a: &[char], b: &[char]) -> usize {
        let (mut best, mut at) = (0, (0, 0));
        let mut run = vec![0; b.len() + 1];
        for (i, x) in a.iter().enumerate() {
            let mut diagonal = 0;
            for (j, y) in b.iter().enumerate() {
                let above = run[j + 1];
                run[j + 1] = if x == y { diagonal + 1 } else { 0 };
                if run[j + 1] > best {
                    (best, at) = (run[j + 1], (i + 1, j + 1));
                }
                diagonal = above;
            }
        }
        if best == 0 {
            return 0;
        }
        best + matching(&a[..at.0 - best], &b[..at.1 - best]) + matching(&a[at.0..], &b[at.1..])
    }
    // Names are short; a longer query cannot be one and would only cost time.
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().take(200).collect(), b.chars().take(200).collect());
    if a.is_empty() || b.is_empty() { 0.0 } else { 2.0 * matching(&a, &b) as f64 / (a.len() + b.len()) as f64 }
}

fn distance(a: &str, b: &str) -> usize {
    let b: Vec<char> = b.chars().collect();
    let mut row: Vec<usize> = (0..=b.len()).collect();
    for (i, x) in a.chars().enumerate() {
        let mut diagonal = std::mem::replace(&mut row[0], i + 1);
        for (j, y) in b.iter().enumerate() {
            let cost = (diagonal + usize::from(x != *y)).min(row[j] + 1).min(row[j + 1] + 1);
            diagonal = std::mem::replace(&mut row[j + 1], cost);
        }
    }
    row[b.len()]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(address: &str, name: &str, slugs: &[&str]) -> Target {
        let id = address.rsplit(':').next().unwrap().to_string();
        let slugs = slugs.iter().map(|s| s.to_string()).collect();
        Target { address: address.into(), kind: "agent".into(), id, name: name.into(), slugs, ..Target::default() }
    }

    fn directory() -> Directory {
        let rows = vec![
            target("agent:deploy", "CI Deploy", &["deploy"]),
            target("agent:builds", "Build Runner", &["ci-build", "runner"]),
            target("agent:documentation", "documentation", &["documentation"]),
        ];
        Directory { rows, aliases: BTreeMap::from([("docs".into(), "agent:documentation".into())]) }
    }

    #[test]
    fn names_resolve_in_order() {
        let d = directory();
        let find = |q: &str| match d.resolve(q, |_| true) {
            Match::One(t) => t.address,
            Match::Many(names) => names.join("|"),
            Match::None => "none".into(),
        };
        assert_eq!(find("ci"), "CI Deploy|Build Runner");
        assert_eq!(find("documntation"), "agent:documentation");
        assert_eq!(find("build runner"), "agent:builds");
        assert_eq!(find("CI-BUILD"), "agent:builds");
        assert_eq!(find("docs"), "agent:documentation");
        assert_eq!((find("b"), find("zzz")), ("none".into(), "none".into()));
    }

    #[test]
    fn hidden_targets_do_not_match() {
        let d = directory();
        let hit = d.resolve("ci", |t| t.id != "deploy");
        assert!(matches!(hit, Match::One(t) if t.address == "agent:builds"));
    }

    #[test]
    fn ratio_and_distance() {
        assert!((similarity("abcd", "bcde") - 0.75).abs() < 1e-9);
        assert_eq!(distance("kitten", "sitting"), 3);
        assert_eq!(directory().near("deplyo"), Vec::<String>::new());
        assert_eq!(directory().near("documentatoin"), ["documentation"]);
        assert_eq!(directory().near("deploi"), ["deploy"]);
        assert!(directory().near("dep").is_empty());
    }
}

//! What the block reports about itself: `github_status`, health, the places of `modes_status`, project matching.

use super::{Hub, dispatch, ledger};
use crate::{
    Result,
    app::SharedApp,
    core::{
        chat,
        modes::{self, Place, Places},
    },
    types::*,
    util,
};
use serde_json::{Map, Value, json};

impl Hub {
    /// `github_status`: looks at the installations again and shows everything.
    pub async fn status_tool(&self, app: &SharedApp, who: &Caller) -> Result<Value> {
        if !who.owner {
            let configured = self.is_configured(app);
            return Ok(json!({"configured": configured, "modes": modes::block_status(app, who, self.name())?}));
        }
        self.refresh(app).await?;
        let mut out = self.status(app)?;
        out["pat_capabilities"] = self.pat_capabilities(app);
        Ok(out)
    }

    pub fn is_configured(&self, app: &SharedApp) -> bool {
        self.webhook_secret(app).is_some()
    }

    /// Status for the owner.
    pub fn status(&self, app: &SharedApp) -> Result<Value> {
        let configured = self.is_configured(app);
        let checks = self.checks();
        let [routes, sink_routes, spaces, bound] = self.settings.counts();
        let sinks = self.settings.sinks.values().map(|s| Ok((s.name.clone(), self.sink_status(app, s)?)));
        let mut out = json!({
            "configured": configured,
            "state": if configured { "connected" } else { "not_configured" },
            "secret_present": configured,
            "routes": routes,
            "repository_spaces": spaces,
            "bound_repositories": bound,
            "sink_routes": sink_routes,
            "dropped": chat::drops(app, self.name())?.0,
            "refused": ledger::refused(app)?,
            "sinks": sinks.collect::<Result<Map<_, _>>>()?,
            "credential": self.credential(app).0.map(|c| c.kind()),
            "credential_problem": self.credential_problem(app),
            "installation": self.common_permissions(),
            "checked_at": checks.at.unwrap_or(app.started_at),
            "installations": checks.installations,
            "missing_installations": checks.missing,
            "installation_problem": checks.problem,
            "token_scopes": self.token_scopes(app),
            "modes": modes::block_status(app, &self.settings.caller(), self.name())?,
            "repository_problems": dispatch::problems(app, self.name())?,
        });
        let unrouted = self.unrouted(app)?;
        if !unrouted.is_empty() {
            out["unrouted"] = json!(unrouted);
        }
        Ok(out)
    }

    /// Repositories whose latest event had no place and that still have none, newest first.
    fn unrouted(&self, app: &SharedApp) -> Result<Vec<String>> {
        let mut out = vec![];
        for repo in ledger::unrouted(app)? {
            if !self.settings.is_registered(app, &repo)? {
                out.push(repo);
            }
        }
        Ok(out)
    }

    /// Permissions that every installation has, at the lowest level any of them grants.
    fn common_permissions(&self) -> Value {
        let rank = |v: &Value| ["read", "write", "admin"].iter().position(|l| v == l);
        let installations = self.checks().installations;
        let mut all = installations.values().map(|i| i["permissions"].as_object().cloned().unwrap_or_default());
        let first = all.next().unwrap_or_default();
        let common = all.fold(first, |common, other| {
            let least = |(name, level): (String, Value)| {
                let theirs = other.get(&name)?;
                let level = if rank(theirs) < rank(&level) { theirs.clone() } else { level };
                Some((name, level))
            };
            common.into_iter().filter_map(least).collect()
        });
        common.into()
    }

    pub fn health(&self, app: &SharedApp, owner: bool) -> Result<Value> {
        let configured = self.is_configured(app);
        let next_step = (!configured).then_some("Call connect(what=\"github\") to save the webhook secret.");
        let mut out = if owner { self.status(app)? } else { json!({"configured": configured}) };
        let mut problems: Vec<String> = vec![];
        if owner {
            problems.extend(out["credential_problem"].as_str().map(str::to_string));
            let sinks = out["sinks"].as_object().into_iter().flatten();
            problems.extend(sinks.filter_map(|(name, s)| Some(format!("Sink {name}: {}", s["problem"].as_str()?))));
            let repos = out["repository_problems"].as_object().into_iter().flatten();
            problems.extend(repos.filter_map(|(_, p)| p["text"].as_str().map(str::to_string)));
        }
        out["online"] = configured.into();
        out["next_step"] = json!(next_step);
        out["problems"] = json!(problems);
        Ok(out)
    }

    /// Repositories this block knows whose name is the project's slug or name, for a project without any.
    pub fn match_project(&self, app: &SharedApp, project: &Value) -> Result<Option<Value>> {
        if project["links"]["repos"].as_array().is_some_and(|r| !r.is_empty()) {
            return Ok(None);
        }
        let slug = project["slug"].as_str().unwrap_or_default();
        let link = |repo: &str, by: &str| json!({"link": {"repos": {"value": [repo], "name": repo, "matched_by": by}}});
        let registered = self.settings.registered(app)?;
        if let Some(place) = registered.iter().find(|p| p.project.as_deref() == Some(slug)) {
            return Ok(Some(link(&place.repo, "configuration")));
        }
        let names = [slug.to_string(), util::slugify(project["name"].as_str().unwrap_or_default())];
        let mut known: Vec<String> = registered.into_iter().map(|p| p.repo).chain(ledger::seen(app)?).collect();
        known.sort();
        known.dedup();
        known.retain(|r| r.split_once('/').is_some_and(|(_, name)| names.contains(&util::slugify(name))));
        Ok(match known.as_slice() {
            [] => None,
            [one] => Some(link(one, "repository name")),
            many => Some(json!({"candidates": {"repos": many}})),
        })
    }

    /// For the owner: what is wrong with the repositories of a project, or with any.
    pub fn context(&self, app: &SharedApp, who: &Caller, project: Option<&str>) -> Result<Option<String>> {
        if !who.owner {
            return Ok(None);
        }
        let open = dispatch::problems(app, self.name())?;
        let mut lines = vec![];
        for place in self.settings.registered(app)? {
            if project.is_none_or(|p| place.project.as_deref() == Some(p))
                && let Some(text) = open.get(&place.repo).and_then(|p| p["text"].as_str())
            {
                lines.push(format!("- {text}"));
            }
        }
        Ok((!lines.is_empty()).then(|| format!("## GitHub: needs attention\n{}", lines.join("\n"))))
    }
}

/// Repositories for `modes_status`.
pub struct Repositories(pub std::sync::Arc<Hub>);

impl Places for Repositories {
    fn places(&self, app: &SharedApp) -> Result<Vec<Place>> {
        let checks = self.0.checks();
        let mut problems = dispatch::problems(app, self.0.name())?;
        let places = self.0.settings.registered(app)?.into_iter().map(|p| {
            let open = problems.remove(&p.repo).and_then(|v| v["problem"].as_str().map(str::to_string));
            Place {
                block: self.0.name().into(),
                space: p.space,
                channel: p.repo.clone(),
                parent: p.key,
                problems: open.into_iter().chain(checks.missing.get(&p.repo).cloned()).collect(),
                name: p.repo,
                kind: "repo".into(),
                project: p.project,
            }
        });
        Ok(places.collect())
    }

    fn extra(&self, app: &SharedApp) -> Option<(&'static str, Value)> {
        let checks = self.0.checks();
        let row = |i: &Value| {
            json!({
                "block": self.0.name(), "permissions": i["permissions"], "repositories": i["repositories"],
                "permissions_url": i["permissions_url"],
            })
        };
        let extra = json!({
            "installation": self.0.common_permissions(),
            "checked_at": checks.at.unwrap_or(app.started_at),
            "installations": checks.installations.values().map(row).collect::<Vec<_>>(),
        });
        Some(("github", extra))
    }
}

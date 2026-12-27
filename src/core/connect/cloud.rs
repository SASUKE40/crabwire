//! Agents that run at a provider: Capy, dots, Cursor, Amp and Antigravity in the cloud, Conductor, and Cloudflare.

use super::*;
use crate::core::{agents, projects, routes};

impl Setup<'_> {
    /// Adds the page for `env` unless the credential is there. True when it is.
    fn credential(&self, plan: &mut Plan, block: &str, env: &str, title: &str, how: &str) -> Result<bool> {
        if claims::secret(self.app, env).is_some() {
            plan.done(format!("The {title} is saved."));
            return Ok(true);
        }
        let link = self.claim(block, title, &[(env, title, Kind::Token)], json!({}))?;
        plan.next(Step::person(format!("{how} Paste it on this page.")).link(link));
        Ok(false)
    }

    pub(super) async fn capy_captain(&self) -> Result<Plan> {
        let project = self.project.as_deref().map(|p| projects::require(self.app, p)).transpose()?;
        let Some(block) = self.block("capy") else {
            return Ok(Plan::one(self.enable("capy", "Capy", json!({"use": "capy"}))?));
        };
        let name = block.cfg().name.clone();
        let mut plan = Plan::default();
        if !self.credential(&mut plan, &name, "CAPY_API_KEY", "Capy API key", "In Capy, create an API key.")? {
            return Ok(plan);
        }

        let route = routes::resolve(self.app, None, project.as_deref(), Some(&name))?;
        let place = project.as_deref().map_or("all projects".to_string(), |p| format!("project {p}"));
        let wanted = self.text("captain")?;
        match route.to.filter(|to| wanted.is_none() && to.starts_with(&format!("{name}:captain:"))) {
            Some(to) => plan.done(format!("Work for {place} goes to {to}.")),
            None => {
                let rows = block.targets(self.app).await?;
                let captains: Vec<&Target> = rows.iter().filter(|t| t.kind == "captain").collect();
                if captains.is_empty() {
                    plan.next(Step::person(
                        "Capy shows no Captain for this key. Create one in Capy, then call connect again.",
                    ));
                    return Ok(plan);
                }
                let names = || captains.iter().map(|t| t.name.clone()).collect::<Vec<_>>();
                let chosen = match &wanted {
                    Some(w) => {
                        let same = |t: &&&Target| {
                            t.id.eq_ignore_ascii_case(w)
                                || t.name.eq_ignore_ascii_case(w)
                                || t.slugs.iter().any(|s| s.eq_ignore_ascii_case(w))
                        };
                        let found: Vec<_> = captains.iter().filter(same).collect();
                        match found[..] {
                            [one] => Some(*one),
                            _ => {
                                let list = names().join(", ");
                                return Err(Error::invalid(format!("choose.captain must name one of: {list}.")));
                            }
                        }
                    }
                    None => self.likely_captain(&captains, project.as_deref())?,
                };
                match chosen {
                    None => {
                        plan.next(
                            Step::you(format!("Ask which Captain should take the work for {place}."))
                                .again(self, json!({"captain": "<name>"}))
                                .set("choices", names()),
                        );
                        return Ok(plan);
                    }
                    Some(captain) => {
                        let mut arguments = json!({
                            "target": format!("{name}:captain:{}", captain.id), "defaults": {"mode": "captain_thread"},
                        });
                        if let Some(p) = &project {
                            arguments["project"] = json!(p);
                        }
                        if self.who.owner {
                            routes::set(self.app, self.who, arguments)?;
                            plan.done(format!("Work for {place} goes to {}.", captain.name));
                        } else {
                            let to = &arguments["target"];
                            plan.next(Step::you(format!("Send work for {place} to {} with to={to}.", captain.name)));
                        }
                    }
                }
            }
        }
        if block.cfg().str("identity") != Some("personal") {
            let env = block.cfg().str("send_key_env").unwrap_or("CAPY_API_KEY_SERVICE");
            let how = "Agents write to Capy with a key of their own. In Capy, create a service key.";
            self.credential(&mut plan, &name, env, "Capy service key", how)?;
        }
        Ok(plan)
    }

    /// Same repositories as the project, else its name, else the only one.
    fn likely_captain<'a>(&self, all: &[&'a Target], project: Option<&str>) -> Result<Option<&'a Target>> {
        if let Some(row) = project.map(|p| projects::get(self.app, p)).transpose()?.flatten() {
            let repos = |v: &Value| {
                let mut list: Vec<String> =
                    v.as_array().into_iter().flatten().filter_map(|r| Some(r.as_str()?.to_lowercase())).collect();
                list.sort_unstable();
                list
            };
            let own = repos(&row["links"]["repos"]);
            if let Some(t) =
                all.iter().find(|t| !own.is_empty() && repos(t.extra.get("repos").unwrap_or(&Value::Null)) == own)
            {
                return Ok(Some(t));
            }
            let same = |t: &&&Target| {
                let name = crate::util::slugify(&t.name);
                row["slug"] == name.as_str() || row["name"].as_str().is_some_and(|n| crate::util::slugify(n) == name)
            };
            if let Some(t) = all.iter().find(same) {
                return Ok(Some(t));
            }
        }
        Ok(if let [only] = all { Some(only) } else { None })
    }

    pub(super) fn dots(&self) -> Result<Plan> {
        let mailbox = self.text("mailbox")?.map(|m| agent_name(&m)).transpose()?;
        let Some(dot) = self.text("dot")? else { return self.dot_candidates(mailbox.as_deref()) };
        let slug: String = crate::util::slugify(&dot).chars().take(40).collect();
        if slug.is_empty() {
            return Err(Error::invalid("choose.dot must contain a letter or digit."));
        }
        let mut plan = Plan::default();
        let saved = self.block("dots").and_then(|b| b.cfg().get(&format!("dots.{slug}")).cloned());
        let mailbox = match (&saved, mailbox) {
            (Some(row), None) => row["mailbox"].as_str().unwrap_or("chatgpt").to_string(),
            (_, Some(mailbox)) => mailbox,
            (None, None) if agents::is_known(self.app, &slug)? => slug.clone(),
            (None, None) => "chatgpt".into(),
        };
        let settings = json!({"dots": {&slug: {"name": crate::util::clip(&dot, 80), "mailbox": mailbox}}});
        match self.block("dots") {
            None => {
                let mut settings = settings;
                settings["use"] = json!("dots");
                settings["delivery"] = json!("mailbox");
                plan.next(self.enable("dots", "ChatGPT dots", settings)?);
            }
            Some(block) => {
                if saved.is_none_or(|row| row["mailbox"] != mailbox.as_str()) {
                    config::save_block(self.app, &block.cfg().name, settings)?;
                }
                plan.done(format!("The dot {slug} reads the mailbox {mailbox}."));
                plan.more.insert("target".into(), json!(format!("{}:dot:{slug}", block.cfg().name)));
            }
        }
        if !self.has_credential(&mailbox)? {
            plan.next(
                Step::person(
                    "At https://chatgpt.com/plugins, add crabwire with this address and sign in as the owner.",
                )
                .link("https://chatgpt.com/plugins")
                .snippet(self.mcp_url()),
            );
        }
        Ok(plan)
    }

    /// Without a chosen dot: the agents that could be one.
    fn dot_candidates(&self, mailbox: Option<&str>) -> Result<Plan> {
        let block = self.block("dots");
        let rows = block.and_then(|b| b.cfg().get("dots")).and_then(Value::as_object);
        let taken: Vec<&str> =
            rows.into_iter().flatten().map(|(_, r)| r["mailbox"].as_str().unwrap_or("chatgpt")).collect();
        let mut names = vec![self.who.agent.clone()];
        for agent in agents::known(self.app)? {
            if self.has_credential(&agent)? {
                names.push(agent);
            }
        }
        names.retain(|n| agents::valid_name(n) && n != "owner" && !taken.contains(&n.as_str()));
        let mut seen = std::collections::BTreeSet::new();
        names.retain(|n| seen.insert(n.clone()));
        let candidates: Vec<Value> = names
            .iter()
            .map(
                |n| json!({"dot": n, "name": agents::label(self.app, n), "mailbox": n, "caller": *n == self.who.agent}),
            )
            .collect();
        let mut plan = Plan::default();
        plan.more.insert("candidates".into(), json!(candidates));
        if !taken.is_empty() {
            plan.done(format!("{} {} set up.", taken.len(), if taken.len() == 1 { "dot is" } else { "dots are" }));
        }
        let in_mailbox_mode = block.is_none_or(|b| b.cfg().str("delivery") == Some("mailbox"));
        let first = names.iter().find(|n| *n == "chatgpt").or(names.iter().find(|n| **n == self.who.agent));
        if let Some(first) = first.filter(|_| in_mailbox_mode && taken.is_empty()) {
            let label = agents::label(self.app, first);
            let mailbox = mailbox.unwrap_or(first);
            let settings = json!({
                "use": "dots", "enabled": true, "delivery": "mailbox",
                "dots": {first: {"name": label, "mailbox": mailbox}},
            });
            let name = block.map_or("dots", |b| b.cfg().name.as_str());
            let link = self.approval(name, &format!("Use {label} as a ChatGPT dot"), settings)?;
            plan.next(Step::person(format!("Open this link to use {label} as a dot.")).link(link));
        }
        let step =
            Step::you("To set up another dot, call connect with its name.").again(self, json!({"dot": "<name>"}));
        plan.next(if plan.next.is_empty() && taken.is_empty() { step } else { step.optional() });
        Ok(plan)
    }

    pub(super) fn cursor(&self) -> Result<Plan> {
        let agent = self.text("agent")?.map_or(Ok("cursor".into()), |a| agent_name(&a))?;
        let account = self.text("account")?.map(|a| a.to_lowercase());
        if let Some(a) = &account
            && !a.strip_prefix("bc-").is_some_and(uuid)
        {
            return Err(Error::invalid(
                "choose.account must be a Cursor project id: bc- followed by a lowercase UUID.",
            ));
        }
        let env = match &account {
            Some(a) => format!("CURSOR_API_KEY_{}", env_part(a)),
            None => "CURSOR_API_KEY".into(),
        };
        let block = self.block("cloud-session").map_or("cloud-session", |b| b.cfg().name.as_str());
        let mut plan = Plan::default();
        let how = "At https://cursor.com/dashboard, under Integrations, create an API key.";
        if !self.credential(&mut plan, block, &env, "Cursor API key", how)? {
            return Ok(plan);
        }
        let entry = json!({"account": account});
        let saved = self.block("cloud-session").and_then(|b| b.cfg().get(&format!("cursor.{agent}")).cloned());
        if saved.is_none_or(|s| s["account"].as_str() != account.as_deref()) {
            config::save_block(self.app, block, json!({"cursor": {&agent: entry}}))?;
        }
        plan.done(format!("Mail for {agent} starts a Cursor cloud agent."));
        plan.next(
            Step::you("Send a short test task.")
                .call("send", json!({"to": format!("agent:{agent}"), "task": "Reply with one word: ready."}))
                .optional(),
        );
        Ok(plan)
    }

    pub(super) fn managed_agent(&self) -> Result<Plan> {
        let (title, env, link, how) = match self.what.as_str() {
            "amp-cloud" => {
                ("Amp", "AMP_API_KEY", "Amp API key", "At https://ampcode.com/settings, create an access token.")
            }
            _ => (
                "Antigravity",
                "GEMINI_API_KEY",
                "Gemini API key",
                "At https://aistudio.google.com/api-keys, create an API key.",
            ),
        };
        let kind = self.what.as_str();
        let Some(block) = self.block(kind) else {
            return Ok(Plan::one(self.enable(kind, &format!("{title} in the cloud"), json!({"use": kind}))?));
        };
        let name = &block.cfg().name;
        let mut plan = Plan::default();
        if self.credential(&mut plan, name, env, link, how)? {
            let to = format!("{name}:session:cloud");
            plan.next(
                Step::you("Send a short test task.")
                    .call("send", json!({"to": to, "task": "Reply with one word: ready."}))
                    .optional(),
            );
        }
        Ok(plan)
    }

    /// The Conductor app signs in with a key; its cloud projects need the API key as well.
    pub(super) fn conductor_cloud(&self, plan: &mut Plan) -> Result<()> {
        let name = self.block("conductor").map(|b| b.cfg().name.clone());
        if claims::secret(self.app, "CONDUCTOR_API_KEY").is_some() {
            plan.done("The Conductor API key is saved.");
            return Ok(());
        }
        let step = match name {
            None => self.enable("conductor", "Conductor in the cloud", json!({"use": "conductor"}))?,
            Some(name) => Step::person("In Conductor, create an API key for its cloud and paste it on this page.")
                .link(self.claim(
                    &name,
                    "Conductor API key",
                    &[("CONDUCTOR_API_KEY", "API key", Kind::Token)],
                    json!({}),
                )?),
        };
        plan.next(step.optional());
        Ok(())
    }

    pub(super) fn cloud_session(&self) -> Plan {
        Plan::one(
            Step::you(
                "From inside the cloud session, register it, so that mail wakes it. session is the id of this session; some \
                 apps need account, url, workspace or mention as well.",
            )
            .call("cloud_session_register", json!({"app": "<app>", "session": "<session id>"}))
            .set(
                "choices",
                json!(["devin", "tembo", "factory", "github-copilot", "hoplite", "multica", "boxes", "paradev", "bb"]),
            ),
        )
    }

    pub(super) fn cloudflare(&self) -> Plan {
        Plan::one(
            Step::person(
                "Publish the server through a Cloudflare Tunnel, and protect its console with an Access application if you \
                 want sign-in through Cloudflare. Set public_url to the new address and restart.",
            )
            .link("https://developers.cloudflare.com/cloudflare-one/connections/connect-networks/"),
        )
    }
}

fn uuid(text: &str) -> bool {
    let parts: Vec<&str> = text.split('-').collect();
    parts.iter().map(|p| p.len()).eq([8, 4, 4, 4, 12])
        && text.bytes().all(|b| b == b'-' || b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

#[cfg(test)]
#[test]
fn uuids() {
    assert!(uuid("0f3a9c1b-e27d-4456-8a1b-0123456789ab"));
    assert!(!uuid("0F3A9C1B-e27d-4456-8a1b-0123456789ab"));
    assert!(!uuid("0f3a9c1be27d44568a1b0123456789ab"));
}

//! The owner's `webhook_*` tools (docs/spec/30 C.10).

use super::{
    Hub, dispatch, intake, message, outbound, sample,
    store::{self, Hook, Inbound, Kind, Outbound, Signing},
    verify::{self, Scheme},
};
use crate::{
    Error, Result,
    app::SharedApp,
    core::{access, agents, audit, claims, conversations, projects, targets, targets::Address, visibility},
    types::*,
    util,
};
use axum::{body::Bytes, http::HeaderName};
use serde::{Deserialize, Deserializer};
use serde_json::{Map, Value, json};
use std::{collections::BTreeSet, sync::Arc};

const MAX_GRACE: i64 = 604_800;
const MAX_TOLERANCE: i64 = 3600;
const MAX_FIELDS: usize = 20;
const MAX_TEMPLATE: usize = 300;
const MIN_SECRET: usize = 32;
const MIN_DISTINCT: usize = 10;
const FORBIDDEN_HEADERS: [&str; 6] =
    ["content-length", "content-type", "host", "cookie", "transfer-encoding", "connection"];

pub async fn call(app: &SharedApp, hub: &Arc<Hub>, who: &Caller, action: &str, raw: Value) -> Result<Value> {
    access::require_owner(who)?;
    match action {
        "create" => create(app, hub, who, args(raw)?).await,
        "list" => list(app, args(raw)?),
        "rotate" => rotate(app, hub, who, args(raw)?),
        "revoke" => revoke(app, hub, who, args(raw)?),
        _ => test(app, hub, who, args(raw)?).await,
    }
}

fn valid_name(name: &str) -> Result<String> {
    let name = name.trim().to_lowercase();
    let fits = (1..=40).contains(&name.len())
        && !name.starts_with('-')
        && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
    match fits {
        true => Ok(name),
        false => Err(Error::invalid(
            "A webhook name has 1 to 40 lower-case letters, digits and dashes, and does not start with a dash.",
        )),
    }
}

fn active(app: &SharedApp, name: &str) -> Result<Hook> {
    let name = valid_name(name)?;
    store::active(app, &name)?.ok_or_else(|| Error::not_found(format!("There is no active webhook '{name}'.")))
}

fn note(app: &SharedApp, hub: &Hub, who: &Caller, action: &str, hook: &str) {
    audit::record(app, audit::Entry::by(who, &hub.block, &format!("webhook_{action}")).target(hook));
}

/// Refuses options that belong to the other direction or another scheme.
fn refuse_options(given: &[(&str, bool)], place: &str) -> Result<()> {
    let names: Vec<&str> = given.iter().filter(|(_, set)| *set).map(|(name, _)| *name).collect();
    match names.is_empty() {
        true => Ok(()),
        false => Err(Error::invalid(format!("Leave out {}: {place}.", names.join(", ")))),
    }
}

// ---- Create ----

#[derive(Deserialize, Default, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Direction {
    #[default]
    In,
    Out,
}

#[derive(Deserialize, Clone, Copy, PartialEq)]
#[serde(rename_all = "lowercase")]
enum Encoding {
    Hex,
    Base64,
}

/// What an owner may choose; `dual` exists only for older hooks.
fn chosen_signing<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Signing>, D::Error> {
    let signing = Option::<Signing>::deserialize(d)?;
    match signing {
        Some(Signing::Dual) => Err(serde::de::Error::custom("use v1a or v1")),
        other => Ok(other),
    }
}

/// Settings of an outgoing hook.
#[derive(Deserialize, Default)]
struct OutOptions {
    allow_private: Option<bool>,
    senders: Option<Vec<String>>,
    url: Option<String>,
    #[serde(default, deserialize_with = "chosen_signing")]
    signing: Option<Signing>,
}

impl OutOptions {
    fn refuse(&self) -> Result<()> {
        let given = [
            ("allow_private", self.allow_private.is_some()),
            ("senders", self.senders.is_some()),
            ("url", self.url.is_some()),
            ("signing", self.signing.is_some()),
        ];
        refuse_options(&given, "only outgoing webhooks have it")
    }
}

#[derive(Deserialize)]
struct CreateArgs {
    name: String,
    #[serde(default)]
    direction: Direction,
    verify: Option<String>,
    to: Option<String>,
    project: Option<String>,
    header: Option<String>,
    prefix: Option<String>,
    encoding: Option<Encoding>,
    tolerance_s: Option<i64>,
    fields: Option<Vec<String>>,
    template: Option<String>,
    event_field: Option<String>,
    #[serde(flatten)]
    out: OutOptions,
}

async fn create(app: &SharedApp, hub: &Hub, who: &Caller, a: CreateArgs) -> Result<Value> {
    let name = valid_name(&a.name)?;
    let taken = || Error::conflict(format!("An active webhook is already called '{name}'."));
    if store::active(app, &name)?.is_some() {
        return Err(taken());
    }
    let mut hook = match a.direction {
        Direction::In => incoming(app, hub, who, name.clone(), a).await?,
        Direction::Out => outgoing(app, name.clone(), a)?,
    };
    let issued = issue(app, hub, &mut hook)?;
    if !store::insert(app, &hook).inspect_err(|_| forget(app, &hook))? {
        forget(app, &hook);
        return Err(taken());
    }
    note(app, hub, who, "create", &name);
    let mut out = view(app, &hook);
    if hook.inbound().is_some() {
        let channel = dispatch::channel(&name);
        if !has_rule(app, &channel)? {
            visibility::put(app, &channel, Some("shared".into()))?;
        }
        out.insert("next".into(), next_steps(app, hub, &hook, &issued).await?.into());
    } else {
        targets::invalidate(app);
    }
    if let Issued::Secret(secret) = issued {
        out.insert("signing_secret".into(), secret.into());
    }
    Ok(out.into())
}

/// Takes back the secret of a hook that was not saved.
fn forget(app: &SharedApp, hook: &Hook) {
    if let Err(e) = hook.delete_secrets(app) {
        tracing::error!("webhook secret left behind: {e}");
    }
}

fn has_rule(app: &SharedApp, resource: &str) -> Result<bool> {
    let listed = app.cfg.get("visibility.resources").and_then(Value::as_object);
    let configured = listed.into_iter().flatten().any(|(name, _)| name.trim().eq_ignore_ascii_case(resource));
    Ok(configured || visibility::overrides(app)?.iter().any(|(name, _)| name == resource))
}

async fn incoming(app: &SharedApp, hub: &Hub, who: &Caller, name: String, a: CreateArgs) -> Result<Hook> {
    a.out.refuse()?;
    if app.cfg.public_url().is_none() {
        return Err(Error::invalid("Set public_url first: providers need an address to call."));
    }
    let verify = a.verify.as_deref().filter(|v| !v.trim().is_empty());
    let verify = verify.ok_or_else(|| Error::invalid("Choose how requests prove their origin: pass verify."))?;
    let verify = Scheme::parse(verify).ok_or_else(|| {
        Error::invalid(
            "Use one of these for verify: stripe, linear, sentry, standard, hmac-sha256, hmac-sha1, bearer, path.",
        )
    })?;
    let to = a.to.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let to = to.ok_or_else(|| Error::invalid("Name who gets the events: pass to."))?;
    let address = targets::resolve(app, who, to).await?;
    let mut project = a.project.as_deref().map(str::trim).filter(|p| !p.is_empty());
    match &address {
        Address::Block { block, .. } if *block == hub.block => {
            return Err(Error::invalid("A webhook cannot lead to another webhook. Choose a different target."));
        }
        Address::Project { slug } if project.is_some_and(|p| p != slug) => {
            return Err(Error::invalid("The target is a project itself. Leave out project, or name the same one."));
        }
        Address::Project { slug } => project = Some(slug),
        Address::Agent { project: Some(p), .. } => project = project.or(Some(p)),
        _ => {}
    }
    let project = project.map(|p| projects::require(app, p)).transpose()?;
    let settings = Inbound {
        verify,
        to: address.text(),
        fields: fields(a.fields)?,
        template: a.template.map(template).transpose()?,
        event_field: a.event_field.map(|path| dotted(&path)).transpose()?,
        tolerance_s: tolerance(verify, a.tolerance_s)?,
        ..signature(verify, a.header, a.prefix, a.encoding)?
    };
    Ok(Hook::new(name, project, Kind::In(settings)))
}

/// Header, prefix and encoding of a plain body signature.
fn signature(
    verify: Scheme,
    header: Option<String>,
    prefix: Option<String>,
    encoding: Option<Encoding>,
) -> Result<Inbound> {
    let mut out = Inbound {
        verify,
        to: String::new(),
        header: None,
        prefix: None,
        base64: encoding == Some(Encoding::Base64),
        tolerance_s: None,
        fields: vec![],
        template: None,
        event_field: None,
    };
    if !verify.is_generic() {
        let given = [("header", header.is_some()), ("prefix", prefix.is_some()), ("encoding", encoding.is_some())];
        refuse_options(&given, "only hmac-sha256 and hmac-sha1 use it")?;
        return Ok(out);
    }
    let header = header.map_or_else(|| verify::DEFAULT_HEADER.to_string(), |h| h.trim().to_string());
    let usable = HeaderName::from_bytes(header.as_bytes()).is_ok_and(|h| !FORBIDDEN_HEADERS.contains(&h.as_str()));
    if !usable {
        return Err(Error::invalid(format!("'{header}' cannot be the header that carries a signature.")));
    }
    let prefix = prefix.unwrap_or_default();
    if prefix.len() > 32 || !prefix.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(Error::invalid("A prefix has at most 32 visible ASCII characters and no spaces."));
    }
    (out.header, out.prefix) = (Some(header), Some(prefix));
    Ok(out)
}

fn tolerance(verify: Scheme, given: Option<i64>) -> Result<Option<i64>> {
    match (verify.tolerance(), given) {
        (None, Some(_)) => {
            refuse_options(&[("tolerance_s", true)], "only stripe, linear and standard sign a time").map(|()| None)
        }
        (_, Some(s)) if !(1..=MAX_TOLERANCE).contains(&s) => {
            Err(Error::invalid(format!("Use a tolerance_s from 1 to {MAX_TOLERANCE}.")))
        }
        (default, given) => Ok(given.or(default)),
    }
}

fn dotted(path: &str) -> Result<String> {
    match message::valid_path(path.trim()) {
        true => Ok(path.trim().to_string()),
        false => Err(Error::invalid(format!(
            "'{}' is not a path into a payload. Join up to 8 names with dots, as in data.object.id.",
            util::clip(path, 80)
        ))),
    }
}

fn fields(given: Option<Vec<String>>) -> Result<Vec<String>> {
    let Some(given) = given else { return Ok(vec![]) };
    let mut out: Vec<String> = vec![];
    for path in given {
        let path = dotted(&path)?;
        if !out.contains(&path) {
            out.push(path);
        }
    }
    match (1..=MAX_FIELDS).contains(&out.len()) {
        true => Ok(out),
        false => Err(Error::invalid(format!("Pick 1 to {MAX_FIELDS} fields, or leave fields out."))),
    }
}

fn template(text: String) -> Result<String> {
    let line = !text.chars().any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'));
    match line && !text.trim().is_empty() && text.chars().count() <= MAX_TEMPLATE {
        true => Ok(text),
        false => Err(Error::invalid(format!("A template is one line of 1 to {MAX_TEMPLATE} characters."))),
    }
}

fn outgoing(app: &SharedApp, name: String, a: CreateArgs) -> Result<Hook> {
    let given = [
        ("verify", a.verify.is_some()),
        ("to", a.to.is_some()),
        ("project", a.project.is_some()),
        ("header", a.header.is_some()),
        ("prefix", a.prefix.is_some()),
        ("encoding", a.encoding.is_some()),
        ("tolerance_s", a.tolerance_s.is_some()),
        ("fields", a.fields.is_some()),
        ("template", a.template.is_some()),
        ("event_field", a.event_field.is_some()),
    ];
    refuse_options(&given, "only incoming webhooks have it")?;
    let url = a.out.url.ok_or_else(|| Error::invalid("Give the address of the receiver: pass url."))?;
    let settings = Outbound {
        allow_private: a.out.allow_private.unwrap_or_default(),
        senders: senders(app, a.out.senders.unwrap_or_default())?,
        signing: a.out.signing.unwrap_or(Signing::V1a),
    };
    outbound::check_receiver(app, url.trim(), settings.allow_private)?;
    let mut hook = Hook::new(name, None, Kind::Out(settings));
    hook.seal_url(app, url.trim());
    Ok(hook)
}

fn senders(app: &SharedApp, given: Vec<String>) -> Result<Vec<String>> {
    let mut out = vec![];
    for sender in given {
        let sender = sender.trim().to_lowercase();
        let agent = sender.strip_prefix("agent:").filter(|name| agents::valid_name(name));
        let agent = agent.ok_or_else(|| Error::invalid("Write each sender as agent:<name>."))?;
        if !agents::is_known(app, agent)? {
            return Err(Error::not_found(format!("There is no agent '{agent}'.")));
        }
        if !out.contains(&sender) {
            out.push(sender);
        }
    }
    Ok(out)
}

// ---- Secrets ----

enum Issued {
    /// Made here; shown once.
    Secret(String),
    /// The owner enters the provider's secret behind this link.
    Link(String),
    Nothing,
}

/// Makes the secret of a hook, or a link that asks for it.
fn issue(app: &SharedApp, hub: &Hub, hook: &mut Hook) -> Result<Issued> {
    let secret = match &hook.kind {
        Kind::In(i) if i.verify.is_token() => hex::encode(util::random_bytes::<32>()),
        Kind::In(_) => return link(app, hub, hook).map(Issued::Link),
        Kind::Out(o) if o.signing == Signing::V1a => return Ok(Issued::Nothing),
        Kind::Out(_) => format!("whsec_{}", util::b64(util::random_bytes::<32>())),
    };
    claims::store_secret(app, &hook.secret_name(), &secret)?;
    Ok(Issued::Secret(secret))
}

fn link(app: &SharedApp, hub: &Hub, hook: &Hook) -> Result<String> {
    let field = claims::Field {
        name: hook.secret_name(),
        label: format!("Signing secret of {}", hook.name),
        kind: claims::Kind::WebhookSecret,
    };
    let then = claims::Then { owner: hub.block.clone(), data: json!({"hook": hook.id}) };
    Ok(claims::create_link(app, &format!("Secret of the webhook {}", hook.name), vec![field], then)?.0)
}

/// Judges a secret before a claim link saves it.
pub fn check_claim(app: &SharedApp, args: &Value) -> Result<()> {
    let id = args["data"]["hook"].as_str().unwrap_or_default();
    let hook = store::get(app, id)?.filter(|h| h.revoked_at.is_none());
    let hook = hook.ok_or_else(|| Error::new(410, "revoked", "This webhook does not exist any more."))?;
    let Some(settings) = hook.inbound() else { return Ok(()) };
    let secret = args["values"][hook.secret_name()].as_str().unwrap_or_default();
    if !verify::is_usable(settings.verify, secret) {
        return Err(Error::invalid("This secret is damaged: after whsec_ it must be valid base64. Copy it again."));
    }
    let distinct = secret.chars().collect::<BTreeSet<_>>().len();
    if settings.verify.is_generic() && (secret.chars().count() < MIN_SECRET || distinct < MIN_DISTINCT) {
        return Err(Error::invalid(format!(
            "Use a random secret with {MIN_SECRET} or more characters, {MIN_DISTINCT} of them different."
        )));
    }
    Ok(())
}

// ---- What the owner sees ----

/// Address a provider calls. The secret of a `path` hook is never part of it.
fn hook_url(app: &SharedApp, hook: &Hook) -> String {
    let base = app.cfg.public_url().unwrap_or_default();
    let secret = hook.inbound().is_some_and(|i| i.verify == Scheme::Path);
    format!("{base}/hooks/{}{}", hook.id, if secret { "/<secret>" } else { "" })
}

fn view(app: &SharedApp, hook: &Hook) -> Map<String, Value> {
    let time = |t: Option<f64>| t.map(util::iso);
    let (direction, verify) = match &hook.kind {
        Kind::In(i) => ("in", i.verify),
        Kind::Out(_) => ("out", Scheme::Standard),
    };
    let mut out = json!({
        "name": hook.name, "id": hook.id, "direction": direction, "verify": verify,
        "secret": if hook.has_secret(app) { "set" } else { "waiting" }, "events": hook.events,
        "refused": hook.refused, "last_event_at": time(hook.last_event_at), "last_refusal": hook.last_refusal,
        "created_at": time(Some(hook.created_at)), "rotated_at": time(hook.rotated_at),
        "previous_until": time(hook.previous_until.filter(|_| hook.in_grace())),
        "revoked_at": time(hook.revoked_at),
    });
    let own = match &hook.kind {
        Kind::In(i) => json!({
            "url": hook_url(app, hook), "to": i.to, "project": hook.project, "last_dispatch": hook.last_dispatch,
        }),
        Kind::Out(o) => json!({
            "address": format!("webhook:out:{}", hook.name), "allow_private": o.allow_private, "senders": o.senders,
            "signing": o.signing,
        }),
    };
    let mut out = out.as_object_mut().map(std::mem::take).unwrap_or_default();
    out.extend(own.as_object().cloned().unwrap_or_default());
    if let Kind::In(i) = &hook.kind {
        let encoding = i.verify.is_generic().then_some(if i.base64 { "base64" } else { "hex" });
        let options = [
            ("header", json!(i.header)),
            ("prefix", json!(i.prefix)),
            ("encoding", json!(encoding)),
            ("tolerance_s", json!(i.tolerance_s)),
            ("fields", if i.fields.is_empty() { Value::Null } else { json!(i.fields) }),
            ("template", json!(i.template)),
            ("event_field", json!(i.event_field)),
        ];
        out.extend(options.into_iter().filter(|(_, v)| !v.is_null()).map(|(k, v)| (k.to_string(), v)));
    }
    out
}

async fn next_steps(app: &SharedApp, hub: &Hub, hook: &Hook, issued: &Issued) -> Result<Vec<Value>> {
    let url = hook_url(app, hook);
    let mut steps = match issued {
        Issued::Link(link) => vec![
            json!({"by": "person", "do": "Open this link and enter the signing secret that the provider shows.",
                   "link": link}),
            json!({"by": "person", "do": format!("Give the provider this address for its events: {url}")}),
        ],
        _ => {
            let how = match hook.inbound().map(|i| i.verify) {
                Some(Scheme::Path) => "with signing_secret in place of <secret>",
                _ => "with the header Authorization: Bearer <signing_secret>",
            };
            let text = format!("Set up the sender to POST to {url} {how}. The secret is shown only this once.");
            vec![json!({"by": "you", "do": text})]
        }
    };
    let to = hook.inbound().map(|i| i.to.as_str()).unwrap_or_default();
    if let Some(reach) = dispatch::reach(app, hub, to).await?
        && !visibility::allows(app, &dispatch::sender(hub, &hook.name), &reach.names)?
    {
        let resource = &reach.names[0];
        let mut entries: BTreeSet<String> = BTreeSet::from([workspace(&hook.name)]);
        if let Value::Array(known) = visibility::rule(app, &reach.names)? {
            entries.extend(known.iter().filter_map(Value::as_str).map(str::to_string));
        }
        steps.push(json!({
            "by": "you", "do": format!("Let this webhook reach {resource}. Until then its events are only context notes."),
            "call": {"tool": "visibility_set", "arguments": {"resource": resource, "visibility": entries}},
        }));
    }
    let tool = format!("{}_test", hub.block.replace('-', "_"));
    steps.push(
        json!({"by": "you", "do": format!("Once the secret is in place, try it: {tool}(name=\"{}\").", hook.name)}),
    );
    Ok(steps)
}

/// Visibility entry that admits the events of a hook.
fn workspace(hook: &str) -> String {
    format!("workspace:webhook-{hook}")
}

#[derive(Deserialize)]
struct ListArgs {
    #[serde(default)]
    include_revoked: bool,
}

fn list(app: &SharedApp, a: ListArgs) -> Result<Value> {
    let hooks = store::list(app, a.include_revoked)?;
    Ok(json!({"webhooks": hooks.iter().map(|h| view(app, h)).collect::<Vec<_>>()}))
}

// ---- Rotate, revoke, test ----

#[derive(Deserialize)]
struct RotateArgs {
    name: String,
    #[serde(default)]
    grace_s: i64,
    #[serde(flatten)]
    out: OutOptions,
}

fn rotate(app: &SharedApp, hub: &Hub, who: &Caller, a: RotateArgs) -> Result<Value> {
    let mut hook = active(app, &a.name)?;
    if !(0..=MAX_GRACE).contains(&a.grace_s) {
        return Err(Error::invalid(format!("Use a grace_s from 0 to {MAX_GRACE}.")));
    }
    match hook.kind {
        Kind::In(_) => a.out.refuse()?,
        Kind::Out(_) => change(app, &mut hook, a.out)?,
    }
    claims::close_links(app, &hook.secret_name())?;
    if hook.outbound().is_some_and(|o| o.signing == Signing::V1a) {
        hook.delete_secrets(app)?;
        hook.previous_until = None;
    } else {
        hook.previous_until = hook.keep_previous(app, a.grace_s)?;
    }
    hook.rotated_at = Some(util::now());
    let issued = issue(app, hub, &mut hook)?;
    if !store::save_rotation(app, &hook)? {
        forget(app, &hook);
        return Err(Error::not_found(format!("There is no active webhook '{}'.", hook.name)));
    }
    note(app, hub, who, "rotate", &hook.name);
    targets::invalidate(app);
    let mut out = view(app, &hook);
    match issued {
        Issued::Secret(secret) => drop(out.insert("signing_secret".into(), secret.into())),
        Issued::Link(link) => {
            let text = "Open this link to enter the new secret, and use the same one at the provider.";
            out.insert("next".into(), json!([{"by": "person", "do": text, "link": link}]));
        }
        Issued::Nothing => {}
    }
    Ok(out.into())
}

/// Replaces the settings of an outgoing hook that were given.
fn change(app: &SharedApp, hook: &mut Hook, given: OutOptions) -> Result<()> {
    let Kind::Out(settings) = &mut hook.kind else { return Ok(()) };
    settings.allow_private = given.allow_private.unwrap_or(settings.allow_private);
    settings.signing = given.signing.unwrap_or(settings.signing);
    if let Some(list) = given.senders {
        settings.senders = senders(app, list)?;
    }
    let allow_private = settings.allow_private;
    if let Some(url) = given.url {
        outbound::check_receiver(app, url.trim(), allow_private)?;
        hook.seal_url(app, url.trim());
    } else if given.allow_private == Some(false)
        && let Some(url) = hook.open_url(app)
    {
        outbound::check_receiver(app, &url, false)?;
    }
    Ok(())
}

#[derive(Deserialize)]
struct NameArgs {
    name: String,
}

fn revoke(app: &SharedApp, hub: &Hub, who: &Caller, a: NameArgs) -> Result<Value> {
    let name = valid_name(&a.name)?;
    let done = json!({"ok": true, "name": name, "revoked": true});
    let Some(hook) = store::active(app, &name)? else {
        return if store::existed(app, &name)? { Ok(done) } else { active(app, &name).map(|_| done) };
    };
    store::revoke(app, &hook.id)?;
    hook.delete_secrets(app)?;
    drop_rules(app, &name)?;
    dispatch::clear_notice(app, &hook.id);
    targets::invalidate(app);
    note(app, hub, who, "revoke", &name);
    Ok(done)
}

/// Removes the hook's own visibility rules and its entry in every other one.
fn drop_rules(app: &SharedApp, name: &str) -> Result<()> {
    let own = [dispatch::channel(name), format!("target:webhook-{name}"), format!("target:webhook:out:{name}")];
    let entry = workspace(name);
    for (resource, rule) in visibility::overrides(app)? {
        if own.contains(&resource) {
            visibility::put(app, &resource, None)?;
        } else if let Value::Array(mut list) = rule
            && list.iter().any(|e| *e == entry.as_str())
        {
            list.retain(|e| *e != entry.as_str());
            // An empty list must not fall back to a default that is open.
            let rest = if list.is_empty() { "private".into() } else { list.into() };
            visibility::put(app, &resource, Some(rest))?;
        }
    }
    Ok(())
}

async fn test(app: &SharedApp, hub: &Arc<Hub>, who: &Caller, a: NameArgs) -> Result<Value> {
    let hook = active(app, &a.name)?;
    note(app, hub, who, "test", &hook.name);
    let Some(settings) = hook.inbound() else {
        let data = json!({"text": "This is a test message from crabwire.", "webhook": hook.name});
        return outbound::event(app, hub, &hook, who, who.trust, "crabwire.test", data).await;
    };
    let secret = hook.secrets(app).into_iter().next().ok_or_else(|| {
        let text = "has no secret yet. Enter it through the link that creating or rotating the webhook returned";
        Error::invalid(format!("The webhook '{}' {text}.", hook.name))
    })?;
    let sample = sample::build(settings, &secret, (util::now() * 1000.0) as i64)?;
    let body = Bytes::from(sample.body);
    let accepted = intake::accept(app, hub, &hook, &sample.headers, sample.segment.as_deref(), &body, "webhook_test");
    let accepted = match accepted {
        Ok(accepted) => accepted,
        Err(refusal) => return Ok(json!({"ok": false, "status": refusal.status, "error": refusal.error})),
    };
    // A task of its own: the event must not be lost when the caller hangs up.
    let drained = tokio::spawn(dispatch::drain(app.clone(), hub.clone(), hook.id.clone())).await;
    drained.map_err(|e| Error::internal(format!("webhook test: {e}")))?;
    let done = store::outcome(app, accepted.seq)?;
    let outcome = done.as_ref().map_or("waiting", |d| d.outcome.as_str());
    let mut out = json!({"ok": outcome == "woke", "status": 200, "outcome": outcome});
    if let Some(reason) = done.as_ref().and_then(|d| d.reason.as_ref()) {
        out["reason"] = reason.as_str().into();
    }
    out["delivery"] = accepted.delivery.into();
    if conversations::get(app, &accepted.handle)?.is_some() {
        out["conversation"] = accepted.handle.into();
    }
    Ok(out)
}

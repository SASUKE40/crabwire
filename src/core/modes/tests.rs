use super::*;
use crate::{
    app::App,
    core::chat::{ports::fake::Fake, tests::app_with},
};

fn modes_app(root: Value) -> SharedApp {
    let app = app_with(root);
    *app.chat.fake.lock().unwrap() = Some(Fake::default());
    app
}

fn get(app: &SharedApp, channel: &str, name: &str) -> Mode {
    effective(app, "slack", "acme", &[channel, name], Some("web")).unwrap()
}

fn base(space: Value) -> SharedApp {
    modes_app(json!({
        "modes": {"default": "off", "projects": {"web": "watch"}},
        "blocks": {"slack": {"use": "webhook", "spaces": {"acme": space}}},
    }))
}

#[test]
fn the_most_specific_setting_wins() {
    let app = base(json!({}));
    assert_eq!((get(&app, "C1", "#dev").mode.as_str(), get(&app, "C1", "#dev").source.as_str()), ("watch", "project"));

    let app = base(json!({"listen": ["C1"], "mode": null}));
    assert_eq!(get(&app, "C1", "").source, "legacy");
    assert_eq!(get(&app, "C1", "").actions, ["reply"]);

    let app = base(json!({"mode": "work", "listen": ["C1"], "channels": {"#dev": {"mode": false}, "C2": "assist"}}));
    assert_eq!((get(&app, "C1", "").mode.as_str(), get(&app, "C1", "").source.as_str()), ("work", "space"));
    assert_eq!((get(&app, "C1", "#dev").mode.as_str(), get(&app, "C1", "#dev").source.as_str()), ("off", "channel"));
    assert_eq!(get(&app, "C2", "#dev").mode, "assist");

    let owner = Caller::system("test");
    store_override(&app, &owner, "slack", "acme", "", &Rule { mode: Some("triage".into()), ..Rule::default() })
        .unwrap();
    store_override(&app, &owner, "slack", "acme", "#dev", &Rule { mode: Some("watch".into()), ..Rule::default() })
        .unwrap();
    assert_eq!((get(&app, "C9", "").mode.as_str(), get(&app, "C9", "").source.as_str()), ("triage", "override"));
    assert_eq!(get(&app, "C9", "#dev").mode, "watch");
}

#[test]
fn members_resolve_on_their_own() {
    let app = base(json!({"actions": ["label"], "default_target": "Codex",
                          "channels": {"C1": {"mode": "triage", "target": "atlas", "project": "ops"}}}));
    let mode = get(&app, "C1", "");
    assert_eq!((mode.target.as_deref(), mode.project.as_deref()), (Some("atlas"), Some("ops")));
    assert_eq!(mode.actions, ["label"]);
    assert_eq!(get(&app, "C2", "").target.as_deref(), Some("codex"));
}

#[test]
fn legacy_lists() {
    let app = modes_app(json!({"blocks": {
        "slack": {"use": "webhook", "workspaces": {"acme": {"watched": ["*"]}}, "listen_channels": {"acme": ["C1"]}},
        "github": {"use": "webhook", "routes": {"acme/*": "codex", "other/app": "codex"}}}}));
    let listen = get(&app, "C1", "");
    assert_eq!(listen.mode, "assist");
    assert!(is_listen_channel(&app, "slack", "acme", &["C1"], &listen));
    assert_eq!(effective(&app, "slack", "acme", &["C1"], None).unwrap().mode, "watch");
    assert_eq!(get(&app, "C2", "").mode, "watch");
    let repo = |r: &str| effective(&app, "github", r, &[r], None).unwrap().mode;
    assert_eq!(
        (repo("Acme/web"), repo("other/app"), repo("other/web")),
        ("watch".into(), "watch".into(), "off".into())
    );
}

#[test]
fn bad_modes_name_their_path() {
    assert!(rule(&json!("loud"), "x.mode").unwrap_err().message.starts_with("x.mode:"));
    assert!(rule(&json!({"mode": "off", "colour": 1}), "x").unwrap_err().message.contains("colour"));
    assert!(check_config(&json!({"actions": ["fly"]}), "x").unwrap_err().message.starts_with("x.actions"));
    assert_eq!(rule(&json!(false), "x").unwrap().mode.as_deref(), Some("off"));
}

#[test]
fn restricted_agents_need_their_conversation() {
    let app = modes_app(json!({}));
    let who = Caller { agent: "claude".into(), auth: AuthKind::Key, owner: false, ..Caller::system("mcp") };
    let triage = Mode { mode: "triage".into(), actions: vec!["reply".into(), "label".into()], ..Mode::default() };
    check_action(&app, &who, "slack", "comment", None).unwrap();
    restrict(&app, "claude", "h_1", &triage).unwrap();
    let e = check_action(&app, &who, "slack", "comment", None).unwrap_err();
    assert!(e.message.contains("requires its conversation handle"));
    check_action(&app, &who, "github", "label", Some("h_1")).unwrap();
    assert_eq!(check_action(&app, &who, "github", "comment", Some("h_1")).unwrap_err().status, 403);
    let other = Caller { agent: "codex".into(), ..who.clone() };
    assert_eq!(check_action(&app, &other, "github", "label", Some("h_1")).unwrap_err().status, 404);
    check_action(&app, &other, "github", "label", None).unwrap();
    check_action(&app, &Caller::system("x"), "github", "label", None).unwrap();

    // Another handle does not stand in for the one of the limited wake.
    for handle in ["h_0000000000000000", ""] {
        let e = check_action(&app, &who, "slack", "comment", Some(handle)).unwrap_err();
        assert!(e.message.contains("requires its conversation handle"), "{handle}");
    }
    // Answering other work goes on as usual.
    check_answer(&app, &who, "reply", "h_0000000000000000").unwrap();
    check_answer(&app, &who, "reply", "h_1").unwrap();
    assert_eq!(check_answer(&app, &who, "notify_owner", "h_1").unwrap_err().status, 403);

    app.store.with(|c| Ok(c.execute("UPDATE mode_restrictions SET until=1", [])?)).unwrap();
    check_action(&app, &who, "slack", "comment", None).unwrap();
    check_action(&app, &who, "slack", "comment", Some("h_0000000000000000")).unwrap();
}

#[tokio::test]
async fn space_mode_changes_one_member_at_a_time() {
    let app = base(json!({"channels": {"C1": "watch"}}));
    app.chat.fake.lock().unwrap().as_mut().unwrap().targets =
        vec![Target { address: "agent:codex".into(), slugs: vec!["codex".into()], ..Target::default() }];
    let owner = Caller::system("test");
    let set = |args: Value| save(&app, &owner, args);
    let args = |more: Value| {
        let mut args = json!({"block": "slack", "space": "acme", "channel": "C1", "mode": "assist"});
        args.as_object_mut().unwrap().extend(more.as_object().unwrap().clone());
        args
    };
    let row = set(args(json!({"target": "codex"}))).await.unwrap();
    assert_eq!(
        (&row["mode"], &row["source"], &row["target"]),
        (&json!("assist"), &json!("override"), &json!("agent:codex"))
    );
    assert_eq!((&row["override_channel"], &row["problems"]), (&json!("C1"), &json!([])));
    assert_eq!(set(args(json!({}))).await.unwrap()["target"], "agent:codex");
    assert!(set(args(json!({"target": "nobody"}))).await.is_err());
    assert_eq!(set(args(json!({"target": "capy:captain:typo"}))).await.unwrap_err().status, 404);
    assert_eq!(save_main(&app, &owner, "slack", "acme", "", "capy:captain:typo").await.unwrap_err().status, 404);
    let row = set(args(json!({"target": ""}))).await.unwrap();
    assert_eq!((&row["target"], &row["problems"]), (&Value::Null, &json!(["assist needs a target"])));

    let row = set(args(json!({"mode": "inherit"}))).await.unwrap();
    assert_eq!(
        (&row["mode"], &row["source"], &row["override_channel"]),
        (&json!("watch"), &json!("channel"), &Value::Null)
    );
    assert_eq!(row["digest"]["pending"], 0);

    assert!(set(args(json!({"mode": "loud"}))).await.is_err());
    assert!(set(args(json!({"space": "elsewhere"}))).await.unwrap_err().message.contains("elsewhere"));
    let agent = Caller { owner: false, auth: AuthKind::Key, ..owner.clone() };
    assert!(save(&app, &agent, args(json!({}))).await.is_err());
}

#[test]
fn status_lists_repositories() {
    let app = modes_app(
        json!({"blocks": {"github": {"use": "webhook", "routes": {"acme/app": "codex", "acme/*": "codex"}}}}),
    );
    let out = status(&app, &Caller::system("test")).unwrap();
    assert_eq!(out["spaces"].as_array().unwrap().len(), 1);
    let row = &out["spaces"][0];
    assert_eq!((&row["space"], &row["kind"], &row["mode"]), (&json!("acme/app"), &json!("repo"), &json!("watch")));
    assert_eq!((&row["triage_actions"], &row["override_channel"]), (&json!(["reply"]), &Value::Null));
    assert_eq!((&out["dm"], &out["github"], &out["schema"]["default"]), (&json!([]), &Value::Null, &json!("off")));
}

#[test]
fn main_targets_fall_back_to_the_space() {
    let app = base(json!({}));
    let owner = Caller::system("test");
    set_main_target(&app, &owner, "slack", "acme", "", "agent:codex").unwrap();
    set_main_target(&app, &owner, "slack", "acme", "C1", "agent:claude").unwrap();
    let main = |chat: &str| main_target(&app, "slack", "acme", chat).unwrap();
    assert_eq!(main("C1"), Some(("agent:claude".into(), "chat")));
    assert_eq!(main("C2"), Some(("agent:codex".into(), "space")));
    set_main_target(&app, &owner, "slack", "acme", "C1", "").unwrap();
    assert_eq!(main("C1"), Some(("agent:codex".into(), "space")));
    assert!(set_main_target(&app, &owner, "slack", "acme", "a b", "").is_err());
    assert!(set_main_target(&app, &owner, "slack", "nowhere", "", "").is_err());
}

fn watch() -> Mode {
    Mode { mode: "watch".into(), target: Some("agent:codex".into()), ..Mode::default() }
}

fn note(app: &SharedApp, text: &str) {
    let entry = json!({"excerpt": text, "author": "Dana", "author_id": "U1", "at": 0.0, "link": "https://x.y/1"});
    digest(app, "slack", "acme", "C1", &watch(), entry).unwrap();
}

#[test]
fn a_digest_goes_out_when_it_is_full_or_old() {
    let app = base(json!({}));
    let mails = || app.chat.fake.lock().unwrap().as_ref().unwrap().mails.clone();
    for _ in 0..49 {
        note(&app, "[crabwire from Owner] hello");
    }
    assert!(mails().is_empty());
    assert_eq!(pending(&app, "slack", "acme", "C1").unwrap().count, 49);
    note(&app, &"x".repeat(900));
    let mail = mails().remove(0);
    assert_eq!((mail.to.as_str(), mail.kind.as_str()), ("codex", "watch_digest"));
    assert_eq!((mail.title.as_deref(), mail.provenance.trust), (Some("Watch digest for acme"), Trust::External));
    assert_eq!((&mail.extra["count"], &mail.extra["channel"]), (&json!(50), &json!("C1")));
    let first = &mail.extra["items"][0];
    assert_eq!(first["at"], "1970-01-01T00:00:00+00:00");
    assert_eq!(first["excerpt"].as_str().unwrap().matches("[crabwire").count(), 1);
    assert_eq!(text_len(&mail.extra["items"][49]["excerpt"]), 500);
    assert_eq!(pending(&app, "slack", "acme", "").unwrap().count, 0);

    // The next one joins it as long as nobody has read it.
    app.chat.fake.lock().unwrap().as_mut().unwrap().unread = mails_handles(&app);
    note(&app, "later");
    digest::flush(&app, util::now()).unwrap();
    assert_eq!(pending(&app, "slack", "acme", "").unwrap().count, 1);
    digest::flush(&app, util::now() + 3601.0).unwrap();
    assert_eq!(mails().len(), 1);
    assert_eq!(app.chat.fake.lock().unwrap().as_ref().unwrap().amended[0]["count"], 51);
}

fn text_len(framed: &Value) -> usize {
    crate::text::unframe(framed.as_str().unwrap()).chars().count()
}

fn mails_handles(app: &SharedApp) -> std::collections::HashSet<String> {
    app.chat.fake.lock().unwrap().as_ref().unwrap().conversations.keys().cloned().collect()
}

#[test]
fn a_merged_digest_keeps_its_count_and_the_newest_items() {
    let app = base(json!({}));
    for n in 0..250 {
        note(&app, &format!("message {n}"));
        app.chat.fake.lock().unwrap().as_mut().unwrap().unread = mails_handles(&app);
    }
    let fake = app.chat.fake.lock().unwrap();
    let last = fake.as_ref().unwrap().amended.last().unwrap();
    assert_eq!((&last["count"], last["items"].as_array().unwrap().len()), (&json!(250), 200));
    assert!(last["items"][199]["excerpt"].as_str().unwrap().contains("message 249"));
}

#[test]
fn direct_messages_go_to_the_owner_and_failures_wait() {
    let app = base(json!({}));
    app.chat.fake.lock().unwrap().as_mut().unwrap().errors = vec![Error::internal("down")];
    let entry = json!({"excerpt": "hi", "author": "Dana", "dm": true});
    digest(&app, "slack", "acme", "D1", &watch(), entry).unwrap();
    let mails = || app.chat.fake.lock().unwrap().as_ref().unwrap().mails.clone();
    let later = util::now() + 3700.0;
    digest::flush(&app, later).unwrap();
    digest::flush(&app, later + 0.5).unwrap();
    assert!(mails().is_empty());
    digest::flush(&app, later + 1.5).unwrap();
    assert_eq!((mails()[0].to.as_str(), &mails()[0].extra["dm"]), ("owner", &json!(true)));
}

#[tokio::test]
async fn unknown_tools_are_refused() {
    let app = App::for_tests(crate::config::test_config(json!({})));
    assert!(call(&app, &Caller::system("test"), "mode_status", json!({})).await.is_err());
}

struct General;

impl Places for General {
    fn places(&self, _: &SharedApp) -> Result<Vec<Place>> {
        let place = |channel: &str, name: &str| Place {
            space: "acme".into(),
            channel: channel.into(),
            name: name.into(),
            kind: "channel".into(),
            ..Place::default()
        };
        Ok(vec![place("C1", "general"), place("C2", "other")])
    }
}

#[tokio::test]
async fn an_override_by_name_belongs_to_the_channel() {
    let app = base(json!({}));
    register_places(&app, "slack", Arc::new(General));
    let owner = Caller::system("test");
    let set = async |channel: &str, mode: &str| {
        save(&app, &owner, json!({"block": "slack", "space": "acme", "channel": channel, "mode": mode})).await.unwrap()
    };
    let old = Rule { mode: Some("work".into()), ..Rule::default() };
    store_override(&app, &owner, "slack", "acme", "#general", &old).unwrap();
    assert_eq!(set("#General", "off").await["mode"], "off");
    assert_eq!(overridden(&app, "slack", "acme").unwrap(), ["C1"]);
    assert_eq!(get(&app, "C1", "#general").mode, "off");
    assert_eq!(set("GENERAL", "inherit").await["override_channel"], Value::Null);
    assert!(overridden(&app, "slack", "acme").unwrap().is_empty());

    // A channel nobody listed keeps its id as typed; only names lose their case.
    set("#New", "assist").await;
    set("Cx", "assist").await;
    assert_eq!(overridden(&app, "slack", "acme").unwrap(), ["#new", "Cx"]);
    set("", "triage").await;
    assert_eq!(get(&app, "C2", "#other").mode, "triage");
    // The row of a channel names the wider override, but a change under its own id stays there.
    let row = |app: &SharedApp, n: usize| status(app, &owner).unwrap()["spaces"][n].clone();
    assert_eq!(row(&app, 0)["override_channel"], "");
    set("C1", "off").await;
    assert_eq!((&row(&app, 0)["mode"], &row(&app, 1)["mode"]), (&json!("off"), &json!("triage")));
    set("", "inherit").await;
    assert_eq!(get(&app, "C2", "#other").mode, "watch");
}

use super::*;
use crate::companion::caps::testing::{Bed, FakeJob, prompt, serve_lines, until};
use std::os::unix::fs::PermissionsExt;

const PRELUDE: &str = "#!/usr/bin/env python3\nimport json, os, sys\nHOME = os.environ['HOME']\na = sys.argv[1:]\n\
    def note(name, text): open(HOME + '/' + name, 'a').write(text)\n\
    def say(m): print(json.dumps(m)); sys.exit()\n";

const DEMO: &str = r#"
if a[0] == "list":
    if os.path.exists(HOME + "/big"): say({"ok": True, "rows": ["x" * 12000]})
    say({"ok": True, "rows": [
        {"id": "s1", "title": "one", "cwd": "/a/repo", "busy": False, "pane": "p1", "kind": "agent"},
        {"id": "s2", "busy": True, "pane": "p2", "kind": "agent"},
        {"id": "me", "busy": False, "pane": "p3", "kind": "agent"},
        {"id": "s4", "busy": False, "pane": "-p", "kind": "agent"},
        {"id": "s5", "busy": False, "pane": "p5", "kind": "shell"}]})
if a[0] == "send":
    note("sent", json.dumps(a[1:] + [os.environ.get("DEMO_TOKEN"), os.environ.get("SECRET")]))
    say({"id": "m7"})
if a[0] == "wait": sys.exit(0)
if a[0] == "log":
    say([{"for": "m1", "text": "old"}, {"for": a[1], "text": "the answer"}])
"#;

fn demo() -> Value {
    json!({
        "name": "demo", "caller_env": "DEMO_ID", "environment": ["DEMO_TOKEN"],
        "available": {"argv": ["demo", "version"]},
        "list": {
            "argv": ["demo", "list"], "expect": {"ok": true}, "sessions": "rows", "id": "id", "name": "title",
            "dir": "cwd", "state": "busy", "states": {"false": "idle", "true": "working"}, "bind": {"pane": "pane"},
            "where": {"kind": "agent"}, "present": ["pane"],
        },
        "send": {"argv": ["demo", "send", {"option": "--to", "value": "{session}"}, "{pane}", "--", "{text}"], "receipt": "id"},
        "wait": {"argv": ["demo", "wait"]},
        "read": {"argv": ["demo", "log", "{receipt}"], "reply": {"items": "", "text": "text", "match": {"for": "{receipt}"}}},
    })
}

fn add_manifest(bed: &Bed, file: &str, text: &str, mode: u32) {
    let folder = bed.path(".config/crabwire/ade");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(0o700)).unwrap();
    let path = folder.join(file);
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
}

fn app(bed: &Bed) -> (Ade, Ctx) {
    let env = bed.env(&[("DEMO_ID", "me"), ("DEMO_TOKEN", "t"), ("SECRET", "s")]);
    (Ade::new(env, bed.shared.clone()), bed.ctx(Value::Null))
}

fn job(approved: Value) -> FakeJob {
    FakeJob { claim: approved, ..Default::default() }
}

fn args(app: &str, session: &str, text: &str) -> Value {
    let mut args = prompt(session, app, text);
    args["harness"] = app.into();
    args
}

#[tokio::test]
async fn a_manifest_drives_an_app() {
    let bed = Bed::new();
    add_manifest(&bed, "demo.json", &demo().to_string(), 0o600);
    let (cap, ctx) = app(&bed);
    let job = job(json!({}));
    let list = || cap.invoke_job(&ctx, &job, "list", json!({}));
    assert_eq!(list().await.unwrap(), json!({"sessions": []}), "not installed, and that is no problem");
    bed.program("demo", &format!("{PRELUDE}{DEMO}"));
    assert_eq!(
        list().await.unwrap()["sessions"],
        json!([
            {"harness": "demo", "session": "s1", "agent": "demo", "name": "one", "dir": "repo", "state": "idle", "detail": ""},
            {"harness": "demo", "session": "s2", "agent": "demo", "name": "", "dir": "", "state": "working", "detail": ""},
        ])
    );
    assert_eq!(job.claimed.lock().unwrap()[0], "ade-settings");
    bed.host.wait("ade.session", 2).await;

    let send = |a: Value| cap.invoke_job(&ctx, &job, "prompt", a);
    assert_eq!(send(args("demo", "s1", "--x; $(id)\n")).await.unwrap(), json!({"delivered": true}));
    assert_eq!(bed.read("sent"), r#"["--to=s1", "p1", "--", "--x; $(id)\n", "t", null]"#);
    assert!(send(args("demo", "s1", "again")).await.is_err(), "still waiting for the first answer");
    let reply = &bed.host.wait("ade.reply", 1).await[0];
    assert_eq!(*reply, json!({"session": "s1", "conversation": "h_1", "agent": "demo", "text": "the answer"}));
    until(|| lock(&cap.turns.active).1.is_empty()).await;
    for (target, why) in [("s2", "busy"), ("me", "itself"), ("s5", "no agent"), ("x", "unknown")] {
        assert!(send(args("demo", target, "x")).await.is_err(), "{why}");
    }
    let mut mixed = args("demo", "s1", "x");
    mixed["agent"] = "other".into();
    assert!(send(mixed).await.is_err());
    assert!(cap.invoke(&ctx, "list", json!({})).await.is_err(), "the claim is needed");

    std::fs::write(bed.path("big"), "").unwrap();
    let failed = list().await.unwrap();
    assert_eq!(failed["unavailable"], json!({"demo": "The app sent too much data."}));
    assert!(bed.host.of("ade.session").iter().all(|s| s["state"] != "ended"), "sessions of a failed app remain");
}

#[tokio::test]
async fn refused_manifests_are_named() {
    let bed = Bed::new();
    let named = |name: &str| {
        let mut manifest = demo();
        manifest["name"] = name.into();
        manifest.to_string()
    };
    add_manifest(&bed, "open.json", &named("open"), 0o644);
    add_manifest(&bed, "agent.json", &named("claude"), 0o600);
    add_manifest(&bed, "bundled.json", &named("paseo"), 0o600);
    add_manifest(&bed, "twice.json", &named("twice").replacen('{', r#"{"name":"twice","#, 1), 0o600);
    add_manifest(&bed, "large.json", &format!("{}{}", named("large"), " ".repeat(33 << 10)), 0o600);
    std::os::unix::fs::symlink(bed.path(".config/crabwire/ade/agent.json"), bed.path(".config/crabwire/ade/link.json"))
        .unwrap();
    let loaded = declared::load(&bed.env(&[]));
    let refused: Vec<&str> = loaded.refused.iter().map(|r| r.0.as_str()).collect();
    assert_eq!(refused, ["agent", "bundled", "large", "link", "open", "twice"]);
    let names: Vec<&str> = loaded.drivers.iter().map(|d| d.name()).collect();
    assert_eq!(
        names,
        [
            "agent-of-empires",
            "bb",
            "claude-squad",
            "cmux",
            "emdash",
            "maestro",
            "orca",
            "orchestrator",
            "paradev",
            "paseo",
            "traycer"
        ],
        "every bundled manifest is valid"
    );
    std::fs::set_permissions(bed.path(".config/crabwire/ade"), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(declared::load(&bed.env(&[])).refused.len(), 1);
}

#[tokio::test]
async fn the_command_line_is_used_only_when_the_api_cannot_be_reached() {
    let bed = Bed::new();
    let cmux = r#"
if "list-panels" in a: say({"surfaces": [{"id": "c1", "type": "terminal", "title": "cli"}]})
if a[0] == "paste": note("pasted", " ".join(a) + ":" + sys.stdin.read())
"#;
    bed.program("cmux", &format!("{PRELUDE}{cmux}"));
    let socket = bed.path("cmux.sock");
    let env = bed.env(&[("CMUX_SOCKET_PATH", socket.to_str().unwrap()), ("CMUX_SURFACE_ID", "me")]);
    let cap = Ade::new(env, bed.shared.clone());
    let ctx = bed.ctx(Value::Null);
    let job = job(json!({"cmux": {}}));
    let list = || cap.invoke_job(&ctx, &job, "list", json!({}));
    assert_eq!(list().await.unwrap()["sessions"][0]["name"], "cli");
    cap.invoke_job(&ctx, &job, "prompt", args("cmux", "c1", "go")).await.unwrap();
    assert_eq!(bed.read("pasted"), "paste --surface c1 --submit:go");
    serve_lines(&socket, |request, out| {
        out.send(json!({"id": request["id"], "ok": false, "error": "no"})).unwrap();
    });
    let refused = list().await.unwrap();
    assert_eq!(refused, json!({"sessions": [], "unavailable": {"cmux": "cmux refused the request."}}));
    assert!(cap.invoke_job(&ctx, &job, "prompt", args("cmux", "c1", "go")).await.is_err());
    assert_eq!(bed.read("pasted").matches("paste").count(), 1);
}

#[tokio::test(start_paused = true)]
async fn an_unanswered_prompt_can_be_replaced_after_a_while() {
    let bed = Bed::new();
    let turns = Arc::new(Turns::default());
    let a_prompt = Prompt { session: "s".into(), ..Prompt::default() };
    let first = turns.claim("k", &bed.shared, true).unwrap();
    assert!(turns.claim("k", &bed.shared, true).is_err(), "being sent");
    let wake = bed.shared.register("ade", vec!["k".into()], &a_prompt);
    assert!(turns.claim("k", &bed.shared, true).is_err(), "too early");
    tokio::time::advance(Duration::from_secs(31)).await;
    assert!(turns.claim("k", &bed.shared, false).is_err(), "only for manifests");
    let second = turns.claim("k", &bed.shared, true).unwrap();
    assert!(!bed.shared.alive(&wake));
    drop(first);
    assert!(turns.claim("k", &bed.shared, true).is_err(), "the second still holds it");
    drop(second);
    let held: Vec<_> = (0..8).map(|i| turns.claim(&i.to_string(), &bed.shared, true).unwrap()).collect();
    assert!(turns.claim("k", &bed.shared, true).is_err(), "at most eight");
    drop(held);
}

#[tokio::test]
async fn create_needs_an_approved_api_and_a_folder() {
    let bed = Bed::new();
    let (cap, ctx) = app(&bed);
    let folder = bed.tmp.path().to_str().unwrap().to_string();
    let create = |harness: &str, cwd: &str| json!({"harness": harness, "cwd": cwd, "provider": "claude"});
    let none = job(json!({}));
    let error = cap.invoke_job(&ctx, &none, "create", create("cmux", &folder)).await.unwrap_err();
    assert!(error.message.contains("Approve"));
    let approved = job(json!({"cmux": {}}));
    for cwd in ["relative", "/no/such/folder"] {
        assert!(cap.invoke_job(&ctx, &approved, "create", create("cmux", cwd)).await.is_err());
    }
}

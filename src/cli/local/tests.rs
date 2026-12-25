use super::*;
use crate::config::test_config;
use serde_json::json;

fn dir(path: &Path) -> Dir {
    Dir { dir: Some(path.into()) }
}

fn instance(yaml: &str) -> tempfile::TempDir {
    let root = tempfile::tempdir().unwrap();
    std::fs::create_dir(root.path().join("config")).unwrap();
    std::fs::write(root.path().join("config/crabwire.yaml"), yaml).unwrap();
    root
}

#[test]
fn looking_creates_nothing() {
    let root = instance("blocks:\n  mcp: {}\n");
    let before = |p: &Path| std::fs::read_dir(p).unwrap().count();
    let app = open(&dir(root.path())).unwrap();
    assert!(block_list(&app).contains("mcp"));
    assert_eq!(before(root.path()), 1);
    let e = existing(&dir(root.path())).err().unwrap();
    assert_eq!(e.status, 400);
    assert_eq!(before(root.path()), 1);
}

#[test]
fn block_columns_and_checks() {
    let root = instance("blocks:\n  mcp: {}\n  discord: {}\n");
    let app = open(&dir(root.path())).unwrap();
    let list = block_list(&app);
    let mcp: Vec<&str> = list.lines().find(|l| l.starts_with("mcp ")).unwrap().split_whitespace().collect();
    assert_eq!(mcp, ["mcp", "mcp", "source", "-", "mcp", "online"]);
    assert_eq!(check(&app, Some("mcp")).unwrap(), "mcp: ready\n");
    let discord = check(&app, Some("discord")).unwrap();
    assert!(discord.contains("DISCORD_BOT_TOKEN"), "{discord}");
    assert!(check(&app, None).unwrap().lines().any(|l| l.starts_with("discord: ")));
    let e = check(&app, Some("no-such-block")).unwrap_err();
    assert_eq!(e.status, 404, "exit code 1");
}

#[test]
fn migrates_the_file_in_use() {
    let root = instance("blocks:\n  mcp: {}\n");
    let text = migrate(None, &dir(root.path())).unwrap();
    assert!(text.contains("mcp"));
    assert_eq!(migrate(Some(root.path().join("none.yaml")), &dir(root.path())).unwrap_err().status, 400);
    let empty = tempfile::tempdir().unwrap();
    assert_eq!(migrate(None, &dir(empty.path())).unwrap_err().status, 400);
}

#[test]
fn export_keeps_foreign_files() {
    let app = App::for_tests(test_config(json!({})));
    let root = tempfile::tempdir().unwrap();
    let own = root.path().join("own");
    assert_eq!(export(&app, &own).unwrap(), 0);
    assert_eq!(export(&app, &own).unwrap(), 0, "a second export updates the first");
    let foreign = root.path().join("foreign");
    std::fs::create_dir_all(foreign.join("general")).unwrap();
    std::fs::write(foreign.join("general/mine.md"), "mine").unwrap();
    assert!(export(&app, &foreign).is_err());
    assert!(foreign.join("general/mine.md").exists());
}

#[test]
fn log_is_the_newest_rows_oldest_first() {
    let app = App::for_tests(test_config(json!({})));
    for n in 0..4 {
        let who = crate::types::Caller::system("test");
        audit::record(&app, audit::Entry::by(&who, "crabwire", "tested").target(n.to_string()));
    }
    let targets = |limit| log(&app, limit).unwrap().iter().map(|r| r["target"].clone()).collect::<Vec<_>>();
    assert_eq!(targets(2), ["2", "3"]);
    assert_eq!(targets(i64::MAX).len(), 4);
}

#[test]
fn arguments() {
    use clap::Parser;
    let parse = |args: &[&str]| crate::cli::Cli::try_parse_from([&["crabwire"], args].concat()).is_ok();
    assert!(parse(&["routine", "wake", "h_1"]) && parse(&["routine", "wake", "--stuck"]));
    assert!(!parse(&["routine", "wake"]) && !parse(&["routine", "wake", "h_1", "--stuck"]));
    assert!(parse(&["log", "--limit", "1"]) && !parse(&["log", "--limit", "0"]));
}

#[tokio::test]
async fn waking_without_a_record() {
    let app = App::for_tests(test_config(json!({})));
    assert_eq!(wake(&app, None).await.unwrap(), 0);
    assert_eq!(wake(&app, Some("h_missing".into())).await.unwrap_err().status, 404);
}

#[test]
fn padding() {
    let rows = [["a", "long", ""], ["wide", "b", "c"]].map(|r| r.map(String::from).to_vec());
    assert_eq!(columns(&rows), "a     long\nwide  b     c\n");
}

//! Terminal blocks of Rex, on this computer and on extra hosts.

use crate::{
    Result,
    companion::caps::{
        Capability, Ctx, Shared, exact_args, fail, manifest,
        proc::{Env, RunError, Spec, in_dir},
        shared::{Prompt, Session, list_action, listing, lock, not_running, prompt_action, session_events, valid_uuid},
        unknown_action,
    },
};
use futures::{StreamExt, stream};
use serde_json::{Value, json};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};

const POLL: Duration = Duration::from_secs(10);
const AGENTS: &[&str] = &[
    "claude",
    "codex",
    "gemini",
    "opencode",
    "amp",
    "goose",
    "qwen",
    "kiro",
    "kiro-cli",
    "cline",
    "dsh",
    "antigravity",
    "agy",
];

pub struct Rex {
    env: Env,
    shared: Arc<Shared>,
    /// Last known blocks per host; the empty label is this computer.
    hosts: Mutex<HashMap<String, Vec<Block>>>,
}

#[derive(Clone)]
struct Block {
    host: String,
    /// `session:<uuid>`.
    parent: String,
    session: Session,
}

impl Rex {
    pub(crate) fn new(env: Env, shared: Arc<Shared>) -> Self {
        Self { env, shared, hosts: Mutex::default() }
    }

    fn program(&self) -> Option<PathBuf> {
        let own = self.env.get("REX_BIN_DIR").and_then(|dir| in_dir(Path::new(dir), "rex"));
        own.or_else(|| self.env.which("rex"))
    }

    /// This computer first, then `CRABWIRE_REX_HOSTS`; `None` when a label is not valid.
    fn labels(&self) -> Option<Vec<String>> {
        let mut out = vec![String::new()];
        for label in self.env.get("CRABWIRE_REX_HOSTS").unwrap_or_default().split(',').map(str::trim) {
            let ok = label.len() <= 64
                && label.starts_with(|c: char| c.is_ascii_alphanumeric())
                && label.bytes().all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b));
            match label {
                "" => {}
                _ if !ok => return None,
                _ if !out.iter().any(|l| l == label) => out.push(label.into()),
                _ => {}
            }
        }
        Some(out)
    }

    async fn call(&self, host: &str, args: &[&str], stdin: Option<String>) -> Result<Vec<u8>> {
        let program = self.program().ok_or_else(|| fail("Rex is not installed."))?;
        let server = format!("--server={host}");
        let mut all = vec!["--autostart=false", "--color=never", "--timeout=5s"];
        if !host.is_empty() {
            all.push(&server);
        }
        all.extend(args);
        let mut spec = Spec::new(program, &all).env(self.env.child(&["REX_BIN_DIR", "SSH_AUTH_SOCK"]));
        if let Some(stdin) = stdin {
            spec = spec.stdin(stdin);
        }
        let out = spec.run().await.map_err(|e| match e {
            RunError::Timeout => fail("Rex took too long."),
            _ => fail("Rex could not be run."),
        })?;
        match out.code {
            Some(0) => Ok(out.stdout),
            Some(3) => Err(fail("This Rex pane is closed. List the sessions again.")),
            Some(4) => Err(fail("The Rex server cannot be reached.")),
            _ => Err(fail("Rex refused the request.")),
        }
    }

    async fn json(&self, host: &str, args: &[&str]) -> Result<Value> {
        serde_json::from_slice(&self.call(host, args, None).await?).map_err(|_| fail("Rex sent an unexpected answer."))
    }

    async fn problem(&self) -> Option<String> {
        if self.program().is_none() {
            return Some("Install Rex to use its panes.".into());
        }
        if self.labels().is_none() {
            return Some("CRABWIRE_REX_HOSTS contains a name that is not a valid host label.".into());
        }
        match self.json("", &["version", "--json"]).await {
            Ok(v) if v["api_revision"].as_i64().is_some_and(|r| r >= 24) => None,
            Ok(_) => Some("Update Rex to use its panes.".into()),
            Err(_) => Some("Rex does not answer on this computer.".into()),
        }
    }

    async fn blocks(&self, host: &str) -> Result<Vec<Block>> {
        let sessions = self.json(host, &["ls", "--json"]).await?;
        let mut found = vec![];
        for row in sessions["sessions"].as_array().into_iter().flatten() {
            let Some(id) = row["session_id"].as_str().filter(|s| uuid(s, "session:").is_some()) else { continue };
            let blocks = self.json(host, &["block", "ls", &format!("--session={id}"), "--json"]).await?;
            for block in blocks["blocks"].as_array().into_iter().flatten() {
                let Some(block_id) = block["block_id"].as_str().filter(|s| uuid(s, "block:").is_some()) else {
                    continue;
                };
                if block["creator_name"] == "com.superlogical.terminal" {
                    let label = |v: &Value| v["label"].as_str().unwrap_or_default().to_string();
                    let name = format!("{} {}", label(row), label(block));
                    found.push((id.to_string(), block_id.to_string(), name));
                }
            }
        }
        let describe = |(parent, block, name): (String, String, String)| async move {
            let process = self.json(host, &["block", "call", &format!("--block={block}"), "process"]).await;
            let process = process.unwrap_or_default();
            let id = block.trim_start_matches("block:");
            let mut session = Session::new("rex", id, &agent(&process), "unknown").name(&name);
            session = session.dir(process["cwd"].as_str().unwrap_or_default());
            if !host.is_empty() {
                session = session.detail(&format!("host {host}"));
            }
            Block { host: host.into(), parent, session }
        };
        Ok(stream::iter(found).map(describe).buffered(4).collect().await)
    }

    /// Asks every host. A host that fails keeps its last known blocks; it is an error when all fail.
    async fn refresh(&self) -> Result<Vec<Session>> {
        let labels = self.labels().ok_or_else(|| fail("CRABWIRE_REX_HOSTS is not valid."))?;
        let results = futures::future::join_all(labels.iter().map(|l| self.blocks(l))).await;
        let mut hosts = lock(&self.hosts);
        let mut error = None;
        let mut worked = false;
        for (label, result) in labels.iter().zip(results) {
            match result {
                Ok(blocks) => {
                    worked = true;
                    hosts.insert(label.clone(), blocks);
                }
                Err(e) => error = Some(e),
            }
        }
        if let (false, Some(e)) = (worked, error) {
            return Err(e);
        }
        Ok(labels.iter().filter_map(|l| hosts.get(l)).flatten().map(|b| b.session.clone()).collect())
    }

    fn find(&self, id: &str) -> Option<Block> {
        lock(&self.hosts).values().flatten().find(|b| b.session.session == id).cloned()
    }

    async fn prompt(&self, args: &Value) -> Result<Value> {
        let prompt = Prompt::parse(args, None, &['\r'])?;
        if !valid_uuid(&prompt.session) {
            return Err(fail("Pass the id of a Rex pane."));
        }
        let block = match self.find(&prompt.session) {
            Some(block) => block,
            None => {
                self.refresh().await?;
                self.find(&prompt.session).ok_or_else(not_running)?
            }
        };
        let id = format!("block:{}", prompt.session);
        let paste = json!({
            "session_id": block.parent, "block_id": id,
            "event": {"type": "paste", "payload": {"text": prompt.text}},
        });
        self.call(&block.host, &["api", "call", "block.event", "-"], Some(paste.to_string())).await?;
        tokio::time::sleep(Duration::from_millis(300)).await;
        self.call(&block.host, &["send", &format!("--block={id}")], Some("\r".into())).await?;
        self.shared.register("rex", vec![format!("rex:{}", prompt.session)], &prompt);
        Ok(json!({"delivered": true}))
    }
}

fn uuid<'a>(id: &'a str, prefix: &str) -> Option<&'a str> {
    id.strip_prefix(prefix).filter(|u| valid_uuid(u))
}

/// The agent a process belongs to, else its bare name.
fn agent(process: &Value) -> String {
    let base = |p: &str| p.rsplit(['/', '\\']).next().unwrap_or_default().to_string();
    let name = base(process["name"].as_str().unwrap_or_default());
    let argv: Vec<&str> = process["argv"].as_array().into_iter().flatten().filter_map(Value::as_str).collect();
    let first = process["argv0"].as_str().or(argv.first().copied()).unwrap_or_default();
    let mut candidates = vec![name.clone(), base(first)];
    let runtime = |n: &String| ["node", "bun", "deno", "python", "python3"].contains(&n.as_str());
    if candidates.iter().any(runtime) {
        let script = argv.iter().skip(1).find(|a| !a.starts_with('-') && !["run", "x"].contains(a));
        candidates.extend(script.into_iter().flat_map(|s| s.split(['/', '\\'])).map(Into::into));
    }
    candidates.iter().find_map(|c| known(c)).map_or(name, Into::into)
}

fn known(word: &str) -> Option<&'static str> {
    let word = word.trim_start_matches('-').to_ascii_lowercase();
    let matches = |a: &&&str| word == **a || word.strip_prefix(**a).is_some_and(|rest| rest.starts_with('-'));
    // The longest name wins, so `kiro-cli` is not taken for `kiro` with a suffix.
    let found = AGENTS.iter().filter(matches).max_by_key(|a| a.len())?;
    Some(match *found {
        "agy" => "antigravity",
        "kiro-cli" => "kiro",
        other => other,
    })
}

#[async_trait::async_trait]
impl Capability for Rex {
    fn name(&self) -> &'static str {
        "rex"
    }

    async fn unavailable(&self, _ctx: &Ctx) -> Option<String> {
        self.problem().await
    }

    async fn manifest(&self, _ctx: &Ctx) -> Option<Value> {
        if self.problem().await.is_some() {
            return None;
        }
        let actions = json!({"list": list_action(), "prompt": prompt_action(None)});
        Some(manifest("1", "Rex", "See and message the agents in Rex panes.", actions, &session_events("rex")))
    }

    async fn run(&self, ctx: Ctx) -> Result<()> {
        self.shared.forget_reports("rex");
        let poll = || async {
            loop {
                let sessions = self.refresh().await?;
                self.shared.sync(&ctx, "rex", &sessions).await;
                self.shared.healthy("rex");
                tokio::time::sleep(POLL).await;
            }
        };
        self.shared.watch("rex", true, poll).await;
        Ok(())
    }

    async fn invoke(&self, _ctx: &Ctx, action: &str, args: Value) -> Result<Value> {
        match action {
            "list" => {
                exact_args(&args, &[])?;
                Ok(listing(&self.refresh().await?))
            }
            "prompt" => self.prompt(&args).await,
            _ => Err(unknown_action()),
        }
    }

    async fn health(&self, _ctx: &Ctx) -> Value {
        self.shared.health("rex")
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::companion::caps::testing::{Bed, prompt};

    const B1: &str = "0f8fad5b-d9cb-469f-a165-70867728950e";
    const B2: &str = "7c9e6679-7425-40de-944b-e07fc1f90ae7";
    const REX: &str = r#"#!/bin/sh
echo "$*" >> "$HOME/calls"
host=local
for a in "$@"; do case "$a" in --server=*) host="${a#--server=}";; esac; done
[ -e "$HOME/down-$host" ] && exit 4
case "$*" in
*version*) cat "$HOME/version";;
*"block ls"*) [ $host = local ] && id=0f8fad5b-d9cb-469f-a165-70867728950e || id=7c9e6679-7425-40de-944b-e07fc1f90ae7
  echo '{"blocks":[{"creator_name":"com.superlogical.terminal","block_id":"block:'$id'","label":"tab"},
    {"creator_name":"other","block_id":"block:'$id'"}]}';;
*process*) [ $host = local ] || exit 1; echo '{"name":"node","argv":["node","/x/lib/codex/cli.js"],"cwd":"/home/me/repo"}';;
*" ls "*) echo '{"sessions":[{"session_id":"session:11111111-1111-4111-8111-111111111111","label":"main"}]}';;
*block.event*) cat > "$HOME/paste";;
*send*) [ -e "$HOME/closed" ] && exit 3; od -An -tx1 > "$HOME/sent";;
esac
"#;

    fn setup(env: &[(&str, &str)]) -> (Bed, Rex, Ctx) {
        let bed = Bed::new();
        bed.program("rex", REX);
        std::fs::write(bed.path("version"), r#"{"api_revision":24}"#).unwrap();
        let cap = Rex::new(bed.env(env), bed.shared.clone());
        let ctx = bed.ctx(Value::Null);
        (bed, cap, ctx)
    }

    #[test]
    fn agents() {
        let of = |v: Value| agent(&v);
        assert_eq!(of(json!({"name": "-Claude"})), "claude");
        assert_eq!(of(json!({"name": "x", "argv0": "/bin/codex-linux"})), "codex");
        assert_eq!(of(json!({"name": "agy"})), "antigravity");
        assert_eq!(of(json!({"name": "kiro-cli-chat"})), "kiro");
        assert_eq!(of(json!({"name": "python3", "argv": ["python3", "-u", "/opt/goose/main.py"]})), "goose");
        assert_eq!(of(json!({"name": "vim", "argv": ["vim", "/opt/goose/main.py"]})), "vim");
        assert_eq!(of(json!({"name": "claudette"})), "claudette");
        assert_eq!(of(Value::Null), "");
    }

    #[tokio::test]
    async fn a_host_that_is_down_keeps_its_panes() {
        let (bed, cap, ctx) = setup(&[("CRABWIRE_REX_HOSTS", "box, box")]);
        assert!(cap.manifest(&ctx).await.is_some());
        let list = || cap.invoke(&ctx, "list", json!({}));
        let first = list().await.unwrap();
        assert_eq!(
            first["sessions"],
            json!([
                {"harness": "rex", "session": B1, "agent": "codex", "name": "main tab", "dir": "repo",
                    "state": "unknown", "detail": ""},
                {"harness": "rex", "session": B2, "agent": "", "name": "main tab", "dir": "",
                    "state": "unknown", "detail": "host box"},
            ])
        );
        std::fs::write(bed.path("down-box"), "").unwrap();
        assert_eq!(list().await.unwrap(), first);
        std::fs::write(bed.path("down-local"), "").unwrap();
        assert!(list().await.is_err());
        assert!(bed.read("calls").contains("--autostart=false --color=never --timeout=5s --server=box ls --json"));
    }

    #[tokio::test]
    async fn prompts_are_pasted_and_entered() {
        let (bed, cap, ctx) = setup(&[]);
        let send = |text: &str| cap.invoke(&ctx, "prompt", prompt(B1, "codex", text));
        assert_eq!(send("a\n\tb").await.unwrap(), json!({"delivered": true}));
        let paste: Value = serde_json::from_str(&bed.read("paste")).unwrap();
        assert_eq!(paste["block_id"], format!("block:{B1}"));
        assert_eq!(paste["session_id"], "session:11111111-1111-4111-8111-111111111111");
        assert_eq!(paste["event"], json!({"type": "paste", "payload": {"text": "a\n\tb"}}));
        assert_eq!(bed.read("sent").trim(), "0d");
        assert!(bed.shared.wake(&format!("rex:{B1}")).is_some());
        assert!(send("a\rb").await.is_err());
        assert!(cap.invoke(&ctx, "prompt", prompt(B2, "codex", "x")).await.is_err(), "unknown pane");
        std::fs::write(bed.path("closed"), "").unwrap();
        assert!(send("x").await.unwrap_err().message.contains("closed"));
    }

    #[tokio::test]
    async fn availability() {
        let (bed, cap, ctx) = setup(&[]);
        std::fs::write(bed.path("version"), r#"{"api_revision":23}"#).unwrap();
        assert!(cap.manifest(&ctx).await.is_none());
        assert!(cap.unavailable(&ctx).await.unwrap().starts_with("Update Rex"));
        let (_bed, cap, ctx) = setup(&[("CRABWIRE_REX_HOSTS", "ok,-bad")]);
        assert!(cap.unavailable(&ctx).await.is_some());
        let own = Bed::new();
        own.program("rex", "#!/bin/sh\n");
        let dir = own.path("bin").display().to_string();
        let (_bed, cap, _) = setup(&[("REX_BIN_DIR", dir.as_str())]);
        assert_eq!(cap.program(), Some(own.path("bin").join("rex")));
    }
}

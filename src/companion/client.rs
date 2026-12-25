//! Command line actions, HTTP client, connection loop and job execution (sections 2, 4 to 8).

use super::{
    caps,
    service::{self, ServiceAction},
    state::{self, Pairing, Running},
};
use crate::{Error, Result, cli::CompanionArgs};
use clap::{Args, Parser, Subcommand};
use problems::{KNOWN, Pace};
use serde_json::json;
use std::{
    future::Future,
    path::{Path, PathBuf},
};
use tokio::sync::mpsc;

pub mod api;
mod probe;
pub mod problems;
mod runner;
pub mod sse;

use api::Api;
pub use api::base_url;
pub use probe::check_mcp;

use probe::{Choices, Probe};
use runner::{End, Event, Runner};

const DISCONNECTED: &str = "This computer is disconnected from crabwire.";
const PAIR_HINT: &str = "Pair it with `crabwire companion connect URL`.";
const EVENT_QUEUE: usize = 64;

#[derive(Debug, Parser)]
#[command(name = "crabwire companion", about = "Connect this computer to crabwire")]
struct Cli {
    #[command(subcommand)]
    action: Action,
}

#[derive(Debug, Subcommand)]
enum Action {
    /// Pair this computer with a server and run the companion
    Connect(ConnectArgs),
    /// Run the paired companion in the foreground
    Run,
    /// Show the pairing, the connection and what is available
    Status,
    /// Remove the pairing from the server and this computer
    Disconnect,
    /// Start the companion automatically
    Service {
        #[command(subcommand)]
        action: ServiceAction,
    },
    /// Entry point of the background service
    #[command(hide = true)]
    Background { dir: PathBuf },
}

#[derive(Debug, Args)]
struct ConnectArgs {
    /// Server URL
    url: String,
    /// Pairing code (default: ask for it)
    #[arg(long)]
    code: Option<String>,
    /// Name of this computer (default: its hostname)
    #[arg(long)]
    name: Option<String>,
    /// Pair and exit
    #[arg(long)]
    no_run: bool,
    /// Allow a capability; repeat for more
    #[arg(long = "cap", value_name = "ID", value_parser = probe::IDS)]
    caps: Vec<String>,
    /// Folder for files sent to this computer
    #[arg(long, value_name = "PATH", default_value = "~/crabwire Drop")]
    drop_dir: String,
    /// Local MCP server, NAME=COMMAND or NAME=URL; repeat for more
    #[arg(long, value_name = "NAME=TARGET")]
    mcp: Vec<String>,
    /// Keep Claude Code memory files on this computer
    #[arg(long)]
    no_memory_sync: bool,
}

pub async fn run(args: CompanionArgs) -> Result<i32> {
    let cli = match Cli::try_parse_from(std::iter::once("crabwire companion".to_string()).chain(args.args)) {
        Ok(cli) => cli,
        Err(e) => {
            let _ = e.print();
            return Ok(e.exit_code());
        }
    };
    let dir = state::default_dir();
    match cli.action {
        Action::Connect(args) => connect(&dir, args).await,
        Action::Run => match state::load(&dir)? {
            Some(pairing) => start(&dir, pairing, false).await,
            None => Err(Error::not_found(format!("this computer is not paired. {PAIR_HINT}"))),
        },
        Action::Status => status(&dir).await,
        Action::Disconnect => disconnect(&dir).await,
        Action::Service { action } => service::companion(&dir, action).await,
        Action::Background { dir } => background(&dir).await,
    }
}

/// Everything local is checked before a code is asked for or anything is sent.
async fn connect(dir: &Path, args: ConnectArgs) -> Result<i32> {
    let url = base_url(&args.url)?;
    let name = args.name.as_deref().map(device_name).transpose()?;
    if args.caps.iter().any(|c| c == "mcp") == args.mcp.is_empty() {
        return Err(Error::new(422, "invalid_mcp", "use --cap mcp together with at least one --mcp NAME=COMMAND"));
    }
    check_mcp(&args.mcp)?;
    let mut enabled: Vec<String> = vec![];
    for cap in args.caps {
        if !enabled.contains(&cap) {
            enabled.push(cap);
        }
    }
    let choices = Choices {
        enabled,
        drop_dir: state::absolute(&state::expand_home(&args.drop_dir)).to_string_lossy().into_owned(),
        mcp_servers: args.mcp,
        memory_sync: !args.no_memory_sync,
    };
    let (emit, events) = mpsc::channel(EVENT_QUEUE);
    let probe = Probe::run(&choices, dir, &emit, args.no_run).await;
    if !choices.enabled.is_empty() && probe.enabled.is_empty() {
        let reason = probe.reasons.into_iter().next().unwrap_or_else(|| "no capability is available".into());
        return Err(Error::new(422, "unavailable", reason));
    }
    print_reasons(&probe);
    forget_revoked(dir).await?;
    let code = match args.code {
        Some(code) => code,
        None => ask_code().await?,
    };
    if code.trim().is_empty() {
        return Err(Error::new(422, "invalid_code", "enter the pairing code shown by the server"));
    }
    let declaration = probe.declaration(&name.clone().unwrap_or_else(hostname));
    let (companion_id, device_key) = api::pair(&url, declaration, code.trim()).await?;
    let pairing = Pairing {
        url,
        companion_id,
        device_key,
        enabled_caps: choices.enabled,
        drop_dir: choices.drop_dir,
        mcp_servers: choices.mcp_servers,
        name,
        memory_sync: choices.memory_sync,
    };
    state::save(dir, &pairing)?;
    println!("This computer is paired as {}.", pairing.companion_id);
    if args.no_run {
        return Ok(0);
    }
    drop(emit);
    serve(dir, pairing, probe, events, false, terminated()).await
}

fn print_reasons(probe: &Probe) {
    for reason in &probe.reasons {
        eprintln!("{reason}");
    }
}

async fn ask_code() -> Result<String> {
    let prompt = tokio::task::spawn_blocking(|| rpassword::prompt_password("Pairing code: ")).await;
    prompt
        .ok()
        .and_then(|r| r.ok())
        .ok_or_else(|| Error::new(422, "invalid_code", "cannot ask for the pairing code here; pass it with --code"))
}

/// An existing pairing blocks a new one unless the server itself says that its key is dead.
async fn forget_revoked(dir: &Path) -> Result<()> {
    let Some(old) = state::load(dir)? else { return Ok(()) };
    let api = Api::new(&old.url, Some(&old.device_key))?;
    let revoked = match api.send(reqwest::Method::GET, "hello", None).await {
        Ok(reply) => reply.status == 401 && reply.body["error"] == "invalid_token",
        Err(_) => false,
    };
    if !revoked {
        return Err(state::already_paired());
    }
    state::clear(dir, &old)?;
    println!("{DISCONNECTED}");
    Ok(())
}

async fn start(dir: &Path, pairing: Pairing, background: bool) -> Result<i32> {
    let (emit, events) = mpsc::channel(EVENT_QUEUE);
    let probe = Probe::run(&Choices::from(&pairing), dir, &emit, true).await;
    print_reasons(&probe);
    serve(dir, pairing, probe, events, background, terminated()).await
}

async fn serve(
    dir: &Path,
    pairing: Pairing,
    probe: Probe,
    events: mpsc::Receiver<Event>,
    background: bool,
    stop: impl Future<Output = ()>,
) -> Result<i32> {
    let running = Running::start(dir, &pairing.companion_id)?;
    let declaration = probe.declaration(&pairing.name.clone().unwrap_or_else(hostname));
    let api = Api::new(&pairing.url, Some(&pairing.device_key))?;
    let runner = Runner::new(api, running, probe.enabled, declaration, Pace(1.0));
    caps::attach(runner.host());
    println!("The companion is running.");
    match runner.run(events, stop).await {
        None => Ok(0),
        Some(End::Revoked) => {
            state::clear(dir, &pairing)?;
            println!("{DISCONNECTED}");
            Ok(0)
        }
        Some(End::PairAgain) => {
            eprintln!(
                "crabwire: the server does not accept what this computer offers now. Run `crabwire companion disconnect`, \
                 then pair again to add capabilities."
            );
            Ok(if background { 0 } else { 1 })
        }
        Some(End::Outdated) => {
            eprintln!("crabwire: the server needs a newer companion. Update crabwire, then start it again.");
            Ok(0)
        }
    }
}

/// Exit code 0 tells the service manager not to start the companion again.
async fn background(dir: &Path) -> Result<i32> {
    let Some(pairing) = state::load(dir)? else {
        eprintln!("crabwire: this computer is not paired. {PAIR_HINT}");
        return Ok(0);
    };
    if state::is_running(dir) {
        eprintln!("crabwire: {}", state::already_running().message);
        return Ok(0);
    }
    start(dir, pairing, true).await
}

async fn status(dir: &Path) -> Result<i32> {
    let running = state::is_running(dir);
    println!("{}", if running { "Running" } else { "Stopped" });
    let Some(pairing) = state::load(dir)? else {
        println!("Connection offline\n{PAIR_HINT}");
        return Ok(0);
    };
    let (connection, problems) =
        if running { state::runtime(dir, &pairing.companion_id) } else { ("offline".into(), vec![]) };
    println!("{}\n{}\nConnection {}", pairing.companion_id, pairing.url, connection.to_lowercase());
    for (_, sentence) in KNOWN.iter().filter(|(key, _)| problems.iter().any(|p| p == key)) {
        println!("{sentence}");
    }
    let (emit, _events) = mpsc::channel(EVENT_QUEUE);
    let probe = Probe::run(&Choices::from(&pairing), dir, &emit, true).await;
    let titles = probe.enabled.iter().map(|e| e.title());
    let lines = titles.chain(probe.reasons.iter().map(String::as_str)).chain(probe::mcp_names(&pairing.mcp_servers));
    lines.for_each(|line| println!("{line}"));
    Ok(0)
}

async fn disconnect(dir: &Path) -> Result<i32> {
    let Some(pairing) = state::load(dir)? else {
        println!("This computer is not paired. {PAIR_HINT}");
        return Ok(0);
    };
    let api = Api::new(&pairing.url, Some(&pairing.device_key))?;
    match api.post("revoke", &json!({})).await {
        Ok(_) | Err(api::Failure::Revoked) => {
            state::clear(dir, &pairing)?;
            println!("{DISCONNECTED}");
            Ok(0)
        }
        Err(_) => Err(Error::upstream("the server did not confirm; this computer stays paired. Try again later")),
    }
}

/// Completes on Ctrl-C or SIGTERM.
pub async fn terminated() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    if let Ok(mut term) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
        tokio::select! {
            _ = interrupt => {}
            _ = term.recv() => {}
        }
        return;
    }
    let _ = interrupt.await;
}

fn device_name(raw: &str) -> Result<String> {
    let name = raw.trim();
    if (1..=120).contains(&name.chars().count()) && printable(name) {
        return Ok(name.to_string());
    }
    Err(Error::new(422, "invalid_name", "use a device name of 1 to 120 printable characters"))
}

pub fn hostname() -> String {
    let raw = os_hostname().unwrap_or_default();
    let name: String = raw.trim().chars().take(120).collect();
    if name.is_empty() || !printable(&name) { "Companion".into() } else { name }
}

#[cfg(unix)]
fn os_hostname() -> Option<String> {
    let mut buffer = [0u8; 256];
    // SAFETY: the buffer is valid for its whole length; the last byte stays zero whatever is written.
    let status = unsafe { libc::gethostname(buffer.as_mut_ptr().cast(), buffer.len() - 1) };
    let end = buffer.iter().position(|b| *b == 0)?;
    (status == 0).then(|| String::from_utf8_lossy(&buffer[..end]).into_owned())
}

#[cfg(not(unix))]
fn os_hostname() -> Option<String> {
    std::env::var("COMPUTERNAME").ok()
}

/// No control, formatting or line separator characters: safe on one line of any screen.
pub fn printable(text: &str) -> bool {
    text.chars().all(|c| {
        c == ' '
            || !(c.is_control()
                || c.is_whitespace()
                || matches!(c, '\u{ad}' | '\u{61c}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}')
                || matches!(c, '\u{2060}'..='\u{206f}' | '\u{e000}'..='\u{f8ff}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}')
                || c >= '\u{e0000}')
    })
}

#[cfg(test)]
mod tests;

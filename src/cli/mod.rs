//! Command line (docs/spec/22-config-cli.md section 9).

use clap::{Args, Parser, Subcommand};
use std::path::PathBuf;

pub mod backup;
pub mod channel;
pub mod client;
pub mod local;
pub mod server;
pub mod service;

#[derive(Debug, Parser)]
#[command(name = "crabwire", version, about = "Self-hosted switchboard for AI agents", arg_required_else_help = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Default, Args)]
pub struct Dir {
    /// Instance directory (default: the current directory)
    #[arg(long)]
    pub dir: Option<PathBuf>,
}

impl Dir {
    /// ` --dir <directory>` for a command to copy; empty without one.
    fn option(&self) -> String {
        let quoted = |text: &str| shlex::try_quote(text).map_or_else(|_| text.to_string(), |q| q.into_owned());
        self.dir.as_ref().map(|d| format!(" --dir {}", quoted(&d.to_string_lossy()))).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Default, Args)]
pub struct Remote {
    #[command(flatten)]
    pub dir: Dir,
    /// Server URL
    #[arg(long)]
    pub url: Option<String>,
}

/// Passed through to the companion's own parser.
#[derive(Debug, Clone, Default, Args)]
pub struct CompanionArgs {
    #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
    pub args: Vec<String>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Create an instance in a directory
    Init {
        #[command(flatten)]
        dir: Dir,
        #[arg(long)]
        public_url: Option<String>,
        #[arg(long)]
        force: bool,
    },
    /// Run the server, creating the instance on first use
    Up {
        #[command(flatten)]
        dir: Dir,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        public_url: Option<String>,
        /// Get a public address; "runta" runs the server on Runta instead of here
        #[arg(long, value_parser = ["runta", "cloudflare", "tailscale"])]
        tunnel: Option<String>,
    },
    /// Run the server in a container
    Serve {
        #[command(flatten)]
        dir: Dir,
        #[arg(long)]
        host: Option<String>,
    },
    /// Print a one-time sign-in link
    LoginLink(#[command(flatten)] Remote),
    /// Show what works and what to do next
    Status(#[command(flatten)] Remote),
    /// Show how to connect an app or agent
    Connect {
        what: String,
        #[arg(long, value_name = "KEY=VALUE", num_args = 1..)]
        choose: Vec<String>,
        #[command(flatten)]
        remote: Remote,
    },
    /// Trace one conversation
    Trace {
        handle: String,
        #[command(flatten)]
        remote: Remote,
    },
    /// Rename an agent
    RenameAgent {
        old: String,
        new: String,
        #[command(flatten)]
        remote: Remote,
    },
    /// Save a token through a claim link
    Claim {
        link: String,
        #[command(flatten)]
        remote: Remote,
    },
    /// Pair the Claude Code channel
    ChannelPair {
        #[arg(long)]
        url: String,
        #[arg(long)]
        project: Option<String>,
    },
    /// Run the Claude Code channel on standard input and output
    Channel,
    /// Save a backup. It holds all messages and secrets, so keep the file private
    Backup {
        /// File to write (default: a new file in the data directory)
        #[arg(long)]
        out: Option<PathBuf>,
        /// Also save the configuration and .env
        #[arg(long)]
        include_env: bool,
        #[command(flatten)]
        dir: Dir,
    },
    /// Restore a backup. Stop the server first
    Restore {
        file: PathBuf,
        /// Replace the data that is there now
        #[arg(long)]
        force: bool,
        #[command(flatten)]
        dir: Dir,
    },
    /// Configuration tools
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
    /// Show configured blocks
    Blocks {
        #[command(subcommand)]
        command: BlocksCommand,
    },
    /// List everything that can receive work
    Targets(#[command(flatten)] Dir),
    /// Write memories as files
    Export {
        to: PathBuf,
        #[command(flatten)]
        dir: Dir,
    },
    /// Print the audit log as JSON lines
    Log {
        #[arg(long, default_value_t = 50, value_parser = clap::value_parser!(i64).range(1..))]
        limit: i64,
        #[command(flatten)]
        dir: Dir,
    },
    /// Inspect and retry wakes
    Routine {
        #[command(subcommand)]
        command: RoutineCommand,
    },
    /// Start automatically with this computer
    Service {
        #[command(subcommand)]
        command: ServiceCommand,
    },
    /// Connect this computer
    #[command(disable_help_flag = true)]
    Companion(#[command(flatten)] CompanionArgs),
    /// Entry point for local agent hooks
    #[command(disable_help_flag = true, hide = true)]
    Hook(#[command(flatten)] CompanionArgs),
}

#[derive(Debug, Subcommand)]
pub enum ConfigCommand {
    /// Print a version 1 file as version 2
    Migrate {
        /// Default: the file of the instance
        file: Option<PathBuf>,
        #[command(flatten)]
        dir: Dir,
    },
}

#[derive(Debug, Subcommand)]
pub enum BlocksCommand {
    /// Name, type, kind, levels out and in, and state of each block
    List(#[command(flatten)] Dir),
    /// Print what a block can do
    Show {
        name: String,
        #[command(flatten)]
        dir: Dir,
    },
    /// Say what a block still needs
    Check {
        name: Option<String>,
        #[command(flatten)]
        dir: Dir,
    },
}

#[derive(Debug, Subcommand)]
pub enum RoutineCommand {
    /// List work nobody picked up
    Stuck(#[command(flatten)] Dir),
    /// Wake again
    Wake {
        #[arg(required_unless_present = "stuck", conflicts_with = "stuck")]
        handle: Option<String>,
        /// Every wake that failed
        #[arg(long)]
        stuck: bool,
        #[command(flatten)]
        dir: Dir,
    },
}

#[derive(Debug, Subcommand)]
pub enum ServiceCommand {
    Install {
        #[arg(long, value_parser = ["cloudflare", "tailscale"])]
        tunnel: Option<String>,
        #[command(flatten)]
        dir: Dir,
    },
    Start(#[command(flatten)] Dir),
    Stop(#[command(flatten)] Dir),
    Status(#[command(flatten)] Dir),
    Logs(#[command(flatten)] Dir),
    Uninstall(#[command(flatten)] Dir),
}

/// Runs a parsed command. Errors with status 400 become exit code 2 (usage or configuration), all others 1.
pub async fn run(cli: Cli) -> crate::Result<i32> {
    use Command::*;
    match cli.command {
        Init { dir, public_url, force } => server::init(dir, public_url, force).await,
        Up { dir, host, public_url, tunnel } => server::up(dir, host, public_url, tunnel).await,
        Serve { dir, host } => server::serve(dir, host).await,
        cmd @ (LoginLink(_) | Status(_) | Connect { .. } | Trace { .. } | RenameAgent { .. } | Claim { .. }) => {
            client::run(cmd).await
        }
        ChannelPair { url, project } => channel::pair(&url, project).await,
        Channel => channel::run().await,
        Backup { out, include_env, dir } => backup::backup(dir, out, include_env).await,
        Restore { file, force, dir } => backup::restore(dir, file, force).await,
        cmd @ (Config { .. } | Blocks { .. } | Targets(_) | Export { .. } | Log { .. } | Routine { .. }) => {
            local::run(cmd).await
        }
        Service { command } => service::run(command).await,
        Companion(args) => crate::companion::run(args).await,
        Hook(args) => crate::companion::hook(args.args).await,
    }
}

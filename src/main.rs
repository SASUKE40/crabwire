use clap::Parser;
use crabwire::{
    cli::{self, Cli, Command},
    config::env,
};

fn main() {
    // The setup code must not reach child processes. The snapshot keeps it for this process.
    env::process();
    for name in ["CRABWIRE_SETUP_CODE", "SWITCHBOARD_SETUP_CODE"] {
        // SAFETY: no other thread runs yet.
        unsafe { std::env::remove_var(name) };
    }
    let cli = Cli::parse();
    // The servers read LOG_LEVEL from their instance; the others own standard error for their hosts.
    if !matches!(
        cli.command,
        Command::Up { .. } | Command::Serve { .. } | Command::Companion(_) | Command::Hook { .. } | Command::Channel
    ) {
        cli::server::logging::init(Some(env::process().get("LOG_LEVEL").map_or("WARNING", String::as_str)));
    }
    let reads_input = matches!(cli.command, Command::Hook { .. } | Command::Channel);
    let result = tokio::runtime::Runtime::new().map_err(Into::into).and_then(|rt| {
        let result = rt.block_on(cli::run(cli));
        // Dropping the runtime would wait for a read of standard input that may never end.
        if reads_input {
            rt.shutdown_background();
        }
        result
    });
    std::process::exit(result.unwrap_or_else(|e| {
        eprintln!("crabwire: {}", e.message);
        if e.status == 400 { 2 } else { 1 }
    }));
}

use clap::Parser;

#[tokio::main]
async fn main() {
    let code = match crabwire::cli::run(crabwire::cli::Cli::parse()).await {
        Ok(code) => code,
        Err(e) => {
            eprintln!("crabwire: {}", e.message);
            if e.status == 400 { 2 } else { 1 }
        }
    };
    std::process::exit(code);
}

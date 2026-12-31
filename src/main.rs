mod artifacts;
mod cli;
mod config;
mod mcp;
mod runner;
mod sign;
mod verify;

use clap::Parser;

#[tokio::main]
async fn main() {
    let code = cli::run(cli::Cli::parse()).await;
    std::process::exit(code);
}

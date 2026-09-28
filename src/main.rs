mod auth;
mod cli;
mod commands;
mod core;
mod java;
mod launch;
mod logfilter;
mod mc;
mod net;
mod util;

pub use crate::core::paths as cache;

use clap::Parser;

#[tokio::main]
async fn main() {
    let cli = cli::Cli::parse();
    match commands::run(cli).await {
        Ok(()) => {}
        Err(e) => {
            util::error(format!("{:#}", e));
            std::process::exit(1);
        }
    }
}

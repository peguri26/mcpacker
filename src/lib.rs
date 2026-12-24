mod auth;
mod cli;
mod commands;
mod core;
mod java;
mod launch;
mod logfilter;
mod mc;
mod net;
mod server_pack;
mod util;

pub use crate::core::paths as cache;

use clap::Parser;

pub async fn run_client() {
    let cli = cli::Cli::parse();
    match commands::run(cli).await {
        Ok(()) => {}
        Err(e) => {
            util::error(format!("{:#}", e));
            std::process::exit(1);
        }
    }
}

pub async fn run_server() -> anyhow::Result<()> {
    server_pack::run().await
}

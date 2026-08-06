mod auth;
mod cache;
mod cli;
mod commands;
mod core;
mod java;
mod launch;
mod mc;
mod net;
mod util;

use clap::Parser;

#[tokio::main]
async fn main() {
    let cli = cli::Cli::parse();
    match commands::run(cli).await {
        Ok(()) => {}
        Err(e) => {
            // 脚本友好：失败退出码非 0
            eprintln!("错误: {:#}", e);
            std::process::exit(1);
        }
    }
}

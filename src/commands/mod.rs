mod cache;
mod config;
mod init;
mod install;
mod java;
mod list;
mod login;
mod run;

use anyhow::{bail, Result};

use crate::cli::{CacheCommand, Cli, Command, ConfigCommand, JavaCommand, ListCommand};

pub async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Init { name, mc, loader } => init::run(name, mc, loader).await,
        Command::Install { version, r#type } => install::run(version, r#type.as_deref()).await,
        Command::Run { offline, account, username } => {
            run::run(offline, account.as_deref(), username.as_deref()).await
        }
        Command::Login => login::login().await,
        Command::Logout { all, name } => login::logout(all, name.as_deref()).await,
        Command::Accounts => login::accounts(cli.json).await,
        Command::Java { command } => match command {
            JavaCommand::Install { major } => java::install(&major).await,
            JavaCommand::List => java::list(cli.json).await,
        },
        Command::List { command } => match command {
            Some(ListCommand::Versions) => list::versions(cli.json).await,
            Some(ListCommand::Instances) => list::instances(cli.json).await,
            None => list::all(cli.json).await,
        },
        Command::Cache { command } => match command {
            CacheCommand::Dir => cache::dir().await,
            CacheCommand::Prune => bail!("mcv cache prune 尚未实现（M4）"),
        },
        Command::Config { command } => match command {
            ConfigCommand::Get { key } => config::get(&key).await,
            ConfigCommand::Set { key, value } => config::set(&key, &value).await,
            ConfigCommand::List => config::list(cli.json).await,
        },
        Command::Add { .. } => bail!("mcv add 尚未实现（M3）"),
        Command::Remove { .. } => bail!("mcv remove 尚未实现（M3）"),
        Command::Lock { .. } => bail!("mcv lock 尚未实现（M3）"),
        Command::Sync => bail!("mcv sync 尚未实现（M3）"),
        Command::Update { .. } => bail!("mcv update 尚未实现（M3）"),
        Command::Verify { .. } => bail!("mcv verify 尚未实现（M4）"),
        Command::Doctor => bail!("mcv doctor 尚未实现（M4）"),
        Command::Backup { .. } => bail!("mcv backup 尚未实现（M4）"),
    }
}

/// 未实现占位：报错并返回非 0 退出码
pub fn todo(what: &str) -> Result<()> {
    bail!("{what} 尚未实现")
}

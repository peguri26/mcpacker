mod add;
mod backup;
mod cache;
mod config;
mod doctor;
mod export;
mod init;
mod install;
mod java;
mod list;
mod lock;
mod login;
mod remove;
mod run;
mod search;
mod server;
mod sync;
mod tree;
mod update;
mod verify;

use anyhow::Result;

use crate::cli::{
    CacheCommand, Cli, Command, ConfigCommand, JavaCommand, ListCommand, ServerCommand,
};

pub async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        Command::Init { name, mc, loader } => init::run(name, mc, loader).await,
        Command::Install { version, r#type } => install::run(version, r#type.as_deref()).await,
        Command::Run {
            offline,
            account,
            username,
        } => run::run(offline, account.as_deref(), username.as_deref()).await,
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
            CacheCommand::Prune { dry_run } => cache::prune(dry_run).await,
        },
        Command::Config { command } => match command {
            ConfigCommand::Get { key } => config::get(&key).await,
            ConfigCommand::Set { key, value } => config::set(&key, &value).await,
            ConfigCommand::List => config::list(cli.json).await,
        },
        Command::Add {
            target,
            r#type,
            no_deps,
            no_save,
        } => add::run(target, r#type.as_deref(), no_deps, no_save).await,
        Command::Search {
            query,
            limit,
            loader,
            mc,
            plain,
        } => search::run(query, limit, loader, mc, plain, cli.json).await,
        Command::Remove { target } => remove::run(&target).await,
        Command::Lock { update } => lock::run(update.as_deref()).await,
        Command::Sync => sync::run().await,
        Command::Tree {
            invert,
            depth,
            no_dedupe,
        } => tree::run(invert, depth, no_dedupe, cli.json).await,
        Command::Update { check, target, all } => update::run(check, target.as_deref(), all).await,
        Command::Verify { fix } => verify::run(fix).await,
        Command::Doctor => doctor::run(cli.json).await,
        Command::Backup { output } => backup::run(output.as_deref()).await,
        Command::Export {
            output,
            include_saves,
        } => export::run(output.as_deref(), include_saves).await,
        Command::Server { command } => match command {
            ServerCommand::Init {
                mc,
                loader,
                agree_eula,
                port,
            } => server::init(mc, loader, agree_eula, port).await,
            ServerCommand::Run {
                memory,
                nogui,
                jvm_args,
            } => server::run_server(memory, nogui, jvm_args).await,
            ServerCommand::Deploy {
                target,
                remote_dir,
                port,
                identity,
                run,
                memory,
            } => server::deploy(target, remote_dir, port, identity, run, memory).await,
            ServerCommand::Export { output } => {
                let _ = server::export_bundle(output.as_deref()).await?;
                Ok(())
            }
        },
    }
}

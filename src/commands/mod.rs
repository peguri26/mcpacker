pub mod instance;
pub mod mods;
pub mod server;
pub mod system;

use anyhow::Result;

use crate::cli::{
    CacheCommand, Cli, Command, ConfigCommand, JavaCommand, ListCommand, ServerCommand,
};

pub async fn run(cli: Cli) -> Result<()> {
    match cli.command {
        // Instance lifecycle
        Command::Init { name, mc, loader } => instance::init::run(name, mc, loader).await,
        Command::Install { version, r#type } => {
            instance::install::run(version, r#type.as_deref()).await
        }
        Command::Run {
            offline,
            account,
            username,
            log_level,
        } => {
            instance::run::run(
                offline,
                account.as_deref(),
                username.as_deref(),
                log_level.as_deref(),
            )
            .await
        }
        Command::Export {
            output,
            include_saves,
        } => instance::export::run(output.as_deref(), include_saves).await,
        Command::Backup { output } => instance::backup::run(output.as_deref()).await,

        // Mod management
        Command::Add {
            target,
            r#type,
            no_deps,
            no_save,
            no_fetch,
        } => mods::add::run(target, r#type.as_deref(), no_deps, no_save, no_fetch).await,
        Command::Remove { target } => mods::remove::run(&target).await,
        Command::Lock {
            check,
            upgrade,
            upgrade_package,
            prerelease,
            exclude_newer,
            force,
            no_fetch,
        } => {
            mods::lock::run(&mods::lock::Options {
                check,
                upgrade,
                upgrade_package: upgrade_package.as_deref(),
                prerelease: &prerelease,
                exclude_newer: exclude_newer.as_deref(),
                force,
                no_fetch,
                json: cli.json,
            })
            .await
        }
        Command::Pin {
            mc,
            loader,
            lock,
            dry_run,
            prerelease,
            exclude_newer,
        } => {
            mods::pin::run(&mods::pin::Options {
                mc: &mc,
                loader: loader.as_deref(),
                lock,
                dry_run,
                prerelease: &prerelease,
                exclude_newer: exclude_newer.as_deref(),
                json: cli.json,
            })
            .await
        }
        Command::Sync { dry_run, locked } => mods::sync::run(dry_run, locked).await,
        Command::Update { check, target } => {
            mods::update::run(check, target.as_deref(), cli.json).await
        }
        Command::Search {
            query,
            limit,
            loader,
            mc,
            plain,
        } => mods::search::run(query, limit, loader, mc, plain, cli.json).await,
        Command::Tree {
            invert,
            depth,
            no_dedupe,
        } => mods::tree::run(invert, depth, no_dedupe, cli.json).await,
        Command::Verify { fix } => mods::verify::run(fix).await,

        // Dedicated server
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
                log_level,
            } => server::run_server(memory, nogui, jvm_args, log_level).await,
            ServerCommand::Deploy {
                target,
                remote_dir,
                port,
                identity,
                run,
                memory,
            } => server::deploy(target, remote_dir, port, identity, run, memory).await,
            ServerCommand::Export { output } => {
                server::export_bundle(output.as_deref()).await?;
                Ok(())
            }
        },

        // System & global environment
        Command::Login => system::login::login().await,
        Command::Logout { all, name } => system::login::logout(all, name.as_deref()).await,
        Command::Accounts => system::login::accounts(cli.json).await,
        Command::Java { command } => match command {
            JavaCommand::Install { major } => system::java::install(&major).await,
            JavaCommand::List => system::java::list(cli.json).await,
        },
        Command::List { command } => match command {
            Some(ListCommand::Versions) => system::list::versions(cli.json).await,
            Some(ListCommand::Instances) => system::list::instances(cli.json).await,
            None => system::list::all(cli.json).await,
        },
        Command::Cache { command } => match command {
            CacheCommand::Dir => system::cache::dir().await,
            CacheCommand::Prune {
                dry_run,
                older_than,
            } => system::cache::prune(dry_run, older_than).await,
        },
        Command::Config { command } => match command {
            ConfigCommand::Get { key } => system::config::get(&key).await,
            ConfigCommand::Set { key, value } => system::config::set(&key, &value).await,
            ConfigCommand::List => system::config::list(cli.json).await,
        },
        Command::Doctor => system::doctor::run(cli.json).await,
    }
}

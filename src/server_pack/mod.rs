pub(crate) mod launch;
pub(crate) mod models;
pub(crate) mod ops;
pub(crate) mod parsers;
pub(crate) mod sources;
pub(crate) mod ui;
pub(crate) mod utils;

use ops::{downloader, generator, installer};

use crate::cli::ServerCommand;
use anyhow::{Context, Result};
use clap::{Args, Parser};
use std::path::PathBuf;
use ui::{LOOKING_GLASS, SPARKLE, print_header, print_info, print_step, print_success, print_warn};

#[derive(Parser)]
#[command(name = "mcvx", version, about = "Minecraft dedicated server manager")]
struct ServerCli {
    #[command(subcommand)]
    command: ServerCommand,
}

#[derive(Args, Debug)]
pub struct InstallArgs {
    #[arg(
        index = 1,
        required_unless_present = "update_list",
        value_parser = verify_input_file
    )]
    input: Option<PathBuf>,
    #[arg(short, long)]
    output: Option<PathBuf>,
    #[arg(
        short,
        long,
        default_value = "4G",
        value_parser = verify_memory_format
    )]
    memory: String,
    #[arg(long, default_value = "java", value_parser = verify_java_path)]
    java_path: String,
    #[arg(short, long, value_parser = verify_parallel_count)]
    parallel: Option<usize>,
    #[arg(long, short = 'u')]
    update_list: bool,
    #[arg(long)]
    keep_client: bool,
    #[arg(long)]
    filter_client: bool,
    #[arg(long)]
    accept_eula: bool,
    #[arg(long)]
    skip_hash: bool,
    #[arg(long)]
    skip_installer_verify: bool,
    #[arg(long)]
    installer_hash: Option<String>,
    #[arg(
        long,
        value_enum,
        default_value_t,
        help = "CurseForge metadata and file source"
    )]
    curseforge_source: sources::CurseForgeSource,
    #[arg(
        long,
        value_enum,
        default_value_t,
        help = "Forge and NeoForge installer download source"
    )]
    minecraft_source: sources::MinecraftSource,
    #[arg(long)]
    proxy: Option<String>,
}

fn verify_input_file(s: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(s);
    if !path.exists() {
        return Err(format!("File does not exist: {}", s));
    }
    if !path.is_file() {
        return Err(format!("Path is not a file: {}", s));
    }
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
    if ext != "zip" && ext != "mrpack" {
        return Err(format!(
            "Unsupported file format: .{} (only .zip or .mrpack are supported)",
            ext
        ));
    }
    Ok(path)
}

pub(crate) fn verify_memory_format(s: &str) -> Result<String, String> {
    let Some((index, _)) = s.char_indices().last() else {
        return Err(format!(
            "Invalid memory format: '{}'. Please use formats like '4G' or '4096M'",
            s
        ));
    };
    let (number, unit) = s.split_at(index);

    let valid_unit = matches!(unit, "M" | "G" | "m" | "g");
    let valid_number = !number.is_empty() && number.chars().all(|c| c.is_ascii_digit());

    if valid_number && valid_unit {
        Ok(s.to_string())
    } else {
        Err(format!(
            "Invalid memory format: '{}'. Please use formats like '4G' or '4096M'",
            s
        ))
    }
}

pub(crate) fn verify_java_path(s: &str) -> Result<String, String> {
    if s.is_empty() || s.chars().any(|c| c.is_control() || c == '"') {
        Err("Java executable path must not be empty or contain control characters or quotes".into())
    } else {
        Ok(s.to_owned())
    }
}

fn verify_parallel_count(s: &str) -> Result<usize, String> {
    let parallel = s.parse::<usize>().map_err(|_| {
        format!(
            "Invalid parallel value: '{}'. Please use a positive integer",
            s
        )
    })?;

    if parallel == 0 {
        Err("Parallel downloads must be at least 1".to_string())
    } else {
        Ok(parallel)
    }
}

pub async fn run() -> Result<()> {
    match ServerCli::parse().command {
        ServerCommand::Install(args) => install(args).await,
        ServerCommand::Init {
            mc,
            loader,
            loader_version,
            java_path,
            memory,
            agree_eula,
            port,
        } => {
            crate::commands::server::init(
                mc,
                loader,
                loader_version,
                java_path,
                memory,
                agree_eula,
                port,
            )
            .await
        }
        ServerCommand::Run {
            memory,
            nogui,
            jvm_args,
            log_level,
        } => crate::commands::server::run_server(memory, nogui, jvm_args, log_level).await,
        ServerCommand::Deploy {
            target,
            remote_dir,
            port,
            identity,
            run,
            agree_eula,
            memory,
        } => {
            crate::commands::server::deploy(
                target, remote_dir, port, identity, run, agree_eula, memory,
            )
            .await
        }
        ServerCommand::Export { output } => {
            crate::commands::server::export_bundle(output.as_deref()).await?;
            Ok(())
        }
    }
}

async fn install(mut args: InstallArgs) -> Result<()> {
    let cfg = crate::core::config::Config::load()?;
    let parallel = args.parallel.unwrap_or(cfg.concurrency.max(1));
    if args.proxy.is_none() && !cfg.proxy_url.is_empty() {
        args.proxy = Some(cfg.proxy_url.clone());
    }
    if args.curseforge_source == sources::CurseForgeSource::Auto {
        args.curseforge_source = sources::CurseForgeSource::from_config(&cfg);
    }
    if args.minecraft_source == sources::MinecraftSource::Auto {
        args.minecraft_source = sources::MinecraftSource::from_config(&cfg);
    }

    let input_extension = args
        .input
        .as_ref()
        .and_then(|path| path.extension())
        .and_then(|ext| ext.to_str());
    let needs_filter_cache =
        args.update_list || (args.filter_client && input_extension == Some("zip"));
    let cache_exists = parsers::filter::is_cache_present();
    if needs_filter_cache && (args.update_list || !cache_exists) {
        if !cache_exists {
            print_step("No mods list cache found. Performing initial update...");
        } else {
            print_step("Updating client-only mods list");
        }
        parsers::filter::update_fallback_list(args.proxy.as_deref()).await?;
        print_success("Client-only mods list updated and cached.");
        if args.update_list && args.input.is_none() {
            return Ok(());
        }
    }

    let input = args
        .input
        .context("Missing input file. Use --help for usage.")?;

    let output = match args.output {
        Some(path) => path,
        None => {
            let stem = input
                .file_stem()
                .context("Cannot derive output folder name from input file")?;
            PathBuf::from(stem)
        }
    };

    print_header("mcvx - Server pack installation");
    print_info("Input", &input.to_string_lossy());
    print_info("Output", &output.to_string_lossy());
    if args.skip_installer_verify {
        print_warn("Installer hash verification disabled; use with caution.");
    } else if let Some(expected) = args.installer_hash.as_deref() {
        print_info("Installer hash (expected)", expected);
    }

    let plan = crate::mc::modpack::plan_server(
        &input,
        args.keep_client,
        args.filter_client,
        args.proxy.as_deref(),
        args.curseforge_source,
    )
    .await?;
    let context = &plan.context;
    let mods = plan.mods.clone();

    println!(
        "{} Server: {} | Loader: {:?} {}",
        LOOKING_GLASS,
        ui::style(&context.minecraft_version).bold().green(),
        context.loader_type,
        ui::style(&context.loader_version).bold()
    );
    print_info("Mods found", &mods.len().to_string());

    let _output_lock = utils::OutputLock::acquire(&output)?;
    plan.validate_output(&output)?;

    let receipts = downloader::download_all(
        mods,
        output.clone(),
        parallel,
        args.skip_hash,
        args.proxy.as_deref(),
    )
    .await?;
    if !args.skip_hash {
        plan.verify_downloads(&output)?;
    }

    print_step("Extracting overrides");
    generator::extract_overrides(&input, &output, &context.override_dirs).await?;

    print_step("Installing Server Loader");
    let server_jar = installer::install_loader(
        context,
        &output,
        &args.java_path,
        args.skip_installer_verify,
        args.installer_hash.as_deref(),
        args.proxy.as_deref(),
        args.minecraft_source,
    )
    .await?;
    print_success(&format!("Loader installed: {}", server_jar));

    print_step("Generating Configuration");
    let (script_name, launch) = generator::generate_server_files(
        context,
        &output,
        &args.memory,
        &server_jar,
        &args.java_path,
        args.accept_eula,
        args.keep_client,
    )
    .await?;
    plan.persist_instance(&output, &receipts)?;
    launch.save(&output)?;

    println!();
    print_success(&format!("{} Server is ready!", SPARKLE));

    println!(
        "   From {}, run mcvx run (or {}).",
        output.display(),
        ui::style(script_name).cyan()
    );

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{ServerCli, verify_memory_format, verify_parallel_count};
    use clap::Parser;

    #[test]
    fn accepts_numeric_memory_values_with_supported_units() {
        assert_eq!(verify_memory_format("4G"), Ok("4G".to_string()));
        assert_eq!(verify_memory_format("4096m"), Ok("4096m".to_string()));
    }

    #[test]
    fn rejects_memory_values_with_non_numeric_prefixes() {
        assert!(verify_memory_format("4fooG").is_err());
        assert!(verify_memory_format("abcG").is_err());
        assert!(verify_memory_format("4").is_err());
    }

    #[test]
    fn rejects_zero_parallel_downloads() {
        assert!(
            ServerCli::try_parse_from(["mcvx", "install", "--update-list", "--parallel", "0"])
                .is_err()
        );
    }

    #[test]
    fn accepts_positive_parallel_downloads() {
        assert_eq!(verify_parallel_count("1"), Ok(1));
        assert_eq!(verify_parallel_count("12"), Ok(12));
    }
}

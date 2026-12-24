use clap::{Parser, Subcommand};

/// mcv — Minecraft CLI Version Manager & Launcher (uv-style)
#[derive(Parser)]
#[command(name = "mcv", version, about, disable_help_subcommand = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// Output in JSON format (query commands, english keys)
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// Create a new instance in the current directory
    Init {
        /// Instance name
        #[arg(long)]
        name: Option<String>,
        /// Minecraft version (e.g. 1.21.1, latest-release)
        #[arg(long)]
        mc: Option<String>,
        /// Mod loader
        #[arg(long, value_parser = ["none", "fabric", "forge", "quilt", "neoforge"])]
        loader: Option<String>,
        /// Pin an exact loader build
        #[arg(long, requires = "loader")]
        loader_version: Option<String>,
    },
    /// Pin the instance's Minecraft version (and loader), like 'uv python pin'
    Pin {
        /// Minecraft version (e.g. 1.21.5, latest-release)
        mc: String,
        /// Mod loader
        #[arg(long, value_parser = ["none", "fabric", "forge", "quilt", "neoforge"])]
        loader: Option<String>,
        /// Resolve and update mcv.lock in the same step (like 'uv add')
        #[arg(long)]
        lock: bool,
        /// Report what would change, writing nothing
        #[arg(long)]
        dry_run: bool,
        /// Pre-release policy: if-necessary (default), allow, disallow
        #[arg(long, value_parser = ["if-necessary", "allow", "disallow"], default_value = "if-necessary")]
        prerelease: String,
        /// Hide versions published after this date (YYYY-MM-DD), like 'uv --exclude-newer'
        #[arg(long, value_name = "YYYY-MM-DD")]
        exclude_newer: Option<String>,
    },
    /// Download Minecraft version to global cache
    Install {
        /// Version ID / latest-release / latest-snapshot / range (e.g. 26.x) or modpack path
        version: String,
        /// Version type filter
        #[arg(long, value_parser = ["release", "snapshot"])]
        r#type: Option<String>,
        /// Install a client mod loader without launching the game
        #[arg(long, value_parser = ["none", "fabric", "forge", "quilt", "neoforge"])]
        loader: Option<String>,
        /// Exact mod loader version
        #[arg(long, requires = "loader")]
        loader_version: Option<String>,
        /// Download the complete client asset store for this version
        #[arg(long)]
        assets: bool,
    },
    /// Add mod, resource pack, shader pack, or local file
    Add {
        /// Modrinth slug or local jar path
        target: String,
        /// Item type
        #[arg(long, value_parser = ["mod", "resourcepack", "shader"])]
        r#type: Option<String>,
        /// Do not resolve or download dependencies
        #[arg(long)]
        no_deps: bool,
        /// Do not save to mcv.toml dependencies
        #[arg(long)]
        no_save: bool,
        /// Resolve from cached facts only, without downloading candidate jars to read what they declare
        #[arg(long)]
        no_fetch: bool,
    },
    /// Search mods interactively on Modrinth (fzf-style)
    Search {
        /// Search query (empty for popular mods)
        query: Option<String>,
        /// Maximum number of results to fetch
        #[arg(long, default_value = "20")]
        limit: usize,
        /// Override loader filter (defaults to instance mcv.toml)
        #[arg(long)]
        loader: Option<String>,
        /// Override Minecraft version filter (defaults to instance mcv.toml)
        #[arg(long)]
        mc: Option<String>,
        /// Non-interactive plain text output without launching TUI
        #[arg(long)]
        plain: bool,
    },
    /// Remove a mod from the instance
    Remove {
        /// Slug or filename of the mod
        target: String,
    },
    /// Resolve dependencies and generate mcv.lock
    Lock {
        /// Check whether mcv.lock still matches mcv.toml (offline), like 'uv lock --check'
        #[arg(long)]
        check: bool,
        /// Move every mod to the newest version its requirement allows
        #[arg(long)]
        upgrade: bool,
        /// Move a single mod to the newest version its requirement allows
        #[arg(long, value_name = "SLUG")]
        upgrade_package: Option<String>,
        /// Pre-release policy: if-necessary (default), allow, disallow
        #[arg(long, value_parser = ["if-necessary", "allow", "disallow"], default_value = "if-necessary")]
        prerelease: String,
        /// Hide versions published after this date (YYYY-MM-DD), like 'uv --exclude-newer'
        #[arg(long, value_name = "YYYY-MM-DD")]
        exclude_newer: Option<String>,
        /// Write the resolvable subset even when blockers remain
        #[arg(long)]
        force: bool,
        /// Resolve from cached facts only, without downloading candidate jars to read what they declare
        #[arg(long)]
        no_fetch: bool,
    },
    /// Sync and complete missing files based on mcv.lock
    Sync {
        /// Report what would change, touching nothing
        #[arg(long)]
        dry_run: bool,
        /// Refuse to run when mcv.lock no longer matches mcv.toml
        #[arg(long)]
        locked: bool,
    },
    /// Display the dependency tree of the instance (like cargo tree)
    Tree {
        /// Invert tree to show what depends on what (inverse dependency tree)
        #[arg(short, long)]
        invert: bool,
        /// Maximum display depth of the dependency tree
        #[arg(short, long)]
        depth: Option<usize>,
        /// Do not deduplicate repeated dependency nodes
        #[arg(long)]
        no_dedupe: bool,
    },
    /// Launch Minecraft (disabled pending approved authentication)
    Run {
        /// Offline mode (currently disabled pending verified entitlement)
        #[arg(long)]
        offline: bool,
        /// Use specified account (from 'mcv accounts')
        #[arg(long)]
        account: Option<String>,
        /// Account username for offline mode
        #[arg(long)]
        username: Option<String>,
        /// Console log level for the game: off, error, warn, info, debug, trace
        /// (defaults to the 'log-level' config value)
        #[arg(long, value_name = "LEVEL")]
        log_level: Option<String>,
    },
    /// Check or perform updates
    Update {
        /// Only check for updates without applying
        #[arg(long)]
        check: bool,
        /// Update target
        #[arg(long, value_parser = ["mc", "loader", "mod", "modpack"])]
        target: Option<String>,
        /// Upgrade an imported modpack from an explicitly selected local archive
        #[arg(long, value_name = "ARCHIVE", requires = "target")]
        from: Option<std::path::PathBuf>,
    },
    /// Log in with Microsoft account (device code flow)
    Login,
    /// Log out from Microsoft account
    Logout {
        /// Log out from all accounts
        #[arg(long)]
        all: bool,
        /// Account username
        name: Option<String>,
    },
    /// List saved Microsoft accounts
    Accounts,
    /// Manage Java runtimes
    Java {
        #[command(subcommand)]
        command: JavaCommand,
    },
    /// List cached versions and local instances
    List {
        #[command(subcommand)]
        command: Option<ListCommand>,
    },
    /// Verify file integrity against mcv.lock
    Verify {
        /// Automatically re-download corrupted/missing files
        #[arg(long)]
        fix: bool,
    },
    /// Diagnose environment and installation issues
    Doctor,
    /// Backup world saves to a zip archive
    Backup {
        /// Output destination path or directory
        #[arg(long)]
        output: Option<String>,
    },
    /// Export the instance as a standard .mrpack modpack
    Export {
        /// Output file path (defaults to <instance-name>.mrpack)
        #[arg(short, long)]
        output: Option<String>,
        /// Include world saves in the exported modpack
        #[arg(long)]
        include_saves: bool,
    },
    /// Manage global download cache
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// Manage global configuration
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Subcommand)]
pub enum JavaCommand {
    /// Download and install Java runtime from Adoptium
    Install {
        /// Major version number (e.g. 21, 17, 8)
        major: String,
    },
    /// List managed runtimes and detected system Java
    List,
}

#[derive(Subcommand)]
pub enum ListCommand {
    /// Only cached Minecraft versions
    Versions,
    /// Only local instances
    Instances,
}

#[derive(Subcommand)]
pub enum CacheCommand {
    /// Print cache directory path
    Dir,
    /// Prune unreferenced cache and temporary files
    Prune {
        /// Preview what would be cleaned without deleting files
        #[arg(long)]
        dry_run: bool,
        /// Only remove unreferenced versions and libraries older than this many days
        #[arg(long, default_value_t = 7)]
        older_than: u64,
    },
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// Get configuration value
    Get { key: String },
    /// Set configuration value
    Set { key: String, value: String },
    /// List all configuration values
    List,
}

#[derive(Subcommand)]
pub enum ServerCommand {
    /// Install a modpack into a dedicated-server directory
    Install(crate::server_pack::InstallArgs),

    /// Initialize a dedicated Minecraft server in current directory
    Init {
        /// Minecraft version (defaults to instance mcv.toml or latest-release)
        #[arg(long)]
        mc: Option<String>,
        /// Mod loader
        #[arg(long, value_parser = ["none", "fabric", "forge", "quilt", "neoforge"])]
        loader: Option<String>,
        /// Exact mod loader version (required for new Forge/Quilt servers)
        #[arg(long)]
        loader_version: Option<String>,
        /// Java executable (otherwise resolve it from the Minecraft version)
        #[arg(long, value_parser = crate::server_pack::verify_java_path)]
        java_path: Option<String>,
        /// JVM heap memory
        #[arg(long, default_value = "4G", value_parser = crate::server_pack::verify_memory_format)]
        memory: String,
        /// Automatically agree to Minecraft EULA
        #[arg(long)]
        agree_eula: bool,
        /// Server port
        #[arg(long, default_value = "25565")]
        port: u16,
    },
    /// Run dedicated server in foreground
    Run {
        /// Maximum JVM heap memory (e.g. 4G, 8G)
        #[arg(long, value_parser = crate::server_pack::verify_memory_format)]
        memory: Option<String>,
        /// Run in headless mode without GUI window
        #[arg(long, default_value_t = true)]
        nogui: bool,
        /// Additional JVM arguments
        #[arg(long)]
        jvm_args: Vec<String>,
        /// Console log level for the server: off, error, warn, info, debug, trace
        /// (defaults to the 'log-level' config value)
        #[arg(long, value_name = "LEVEL")]
        log_level: Option<String>,
    },
    /// Deploy instance configuration & lockfile to a remote server via SSH/SCP
    Deploy {
        /// Destination in format [user@]host[:path], e.g. root@1.2.3.4:/opt/mc-server
        target: String,
        /// Remote directory path (if not specified in target)
        #[arg(long)]
        remote_dir: Option<String>,
        /// SSH port
        #[arg(short, long)]
        port: Option<u16>,
        /// Identity file (SSH private key)
        #[arg(short = 'i', long)]
        identity: Option<String>,
        /// Automatically start the server on remote host after deployment
        #[arg(long)]
        run: bool,
        /// Accept the Minecraft EULA on the deployed server
        #[arg(long)]
        agree_eula: bool,
        /// JVM heap for the remote server process
        #[arg(long, default_value = "4G", value_parser = crate::server_pack::verify_memory_format)]
        memory: String,
    },
    /// Export lightweight server bundle archive (toml + lock + config) without online jars
    Export {
        /// Output file path (defaults to <instance-name>-server.tar.gz)
        #[arg(short, long)]
        output: Option<String>,
    },
}

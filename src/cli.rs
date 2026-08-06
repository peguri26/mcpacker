use clap::{Parser, Subcommand};

/// mcv — Minecraft CLI 版本管理器（UV 风格）
#[derive(Parser)]
#[command(name = "mcv", version, about, disable_help_subcommand = true)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Command,

    /// JSON 输出（查询类命令，英文 key）
    #[arg(long, global = true)]
    pub json: bool,
}

#[derive(Subcommand)]
pub enum Command {
    /// 在当前目录创建实例
    Init {
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        mc: Option<String>,
        #[arg(long, value_parser = ["none", "fabric", "neoforge"])]
        loader: Option<String>,
    },
    /// 下载游戏版本到全局缓存
    Install {
        /// 版本号 / latest-release / latest-snapshot / 范围（如 26.x）
        version: String,
        #[arg(long, value_parser = ["release", "snapshot"])]
        r#type: Option<String>,
    },
    /// 添加 Mod / 资源包 / 光影 / 本地文件（M3）
    Add {
        target: String,
        #[arg(long, value_parser = ["mod", "resourcepack", "shader"])]
        r#type: Option<String>,
        #[arg(long)]
        no_deps: bool,
        #[arg(long)]
        no_save: bool,
    },
    /// 移除 Mod（M3）
    Remove { target: String },
    /// 解析并生成 mcv.lock（M3）
    Lock {
        #[arg(long)]
        update: Option<String>,
    },
    /// 按 lock 补全实例文件（M3）
    Sync,
    /// 启动游戏
    Run {
        /// 离线模式（自定用户名 + 生成 UUID）
        #[arg(long)]
        offline: bool,
        /// 使用指定账号（mcv accounts 查看）
        #[arg(long)]
        account: Option<String>,
        /// 离线模式下的游戏名
        #[arg(long)]
        username: Option<String>,
    },
    /// 检查/执行升级（M3）
    Update {
        #[arg(long)]
        check: bool,
        #[arg(long, value_parser = ["mc", "loader", "mod", "modpack"])]
        target: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// 微软账号登录（device code）
    Login,
    /// 退出登录
    Logout {
        #[arg(long)]
        all: bool,
        name: Option<String>,
    },
    /// 列出账号
    Accounts,
    /// Java 运行时管理
    Java {
        #[command(subcommand)]
        command: JavaCommand,
    },
    /// 列出缓存版本与本地实例
    List {
        #[command(subcommand)]
        command: Option<ListCommand>,
    },
    /// 完整性校验（M4）
    Verify {
        #[arg(long)]
        fix: bool,
    },
    /// 环境诊断（M4）
    Doctor,
    /// 存档备份（M4）
    Backup {
        #[arg(long)]
        output: Option<String>,
    },
    /// 缓存管理
    Cache {
        #[command(subcommand)]
        command: CacheCommand,
    },
    /// 全局配置
    Config {
        #[command(subcommand)]
        command: ConfigCommand,
    },
}

#[derive(Subcommand)]
pub enum JavaCommand {
    /// 下载安装 Java 运行时（Adoptium）
    Install {
        /// 主版本号，如 25 / 21 / 17 / 8
        major: String,
    },
    /// 列出已装运行时与检测到的系统 Java
    List,
}

#[derive(Subcommand)]
pub enum ListCommand {
    /// 仅缓存中的游戏版本
    Versions,
    /// 仅本地实例
    Instances,
}

#[derive(Subcommand)]
pub enum CacheCommand {
    /// 打印缓存路径
    Dir,
    /// 清理未被引用的缓存（M4）
    Prune,
}

#[derive(Subcommand)]
pub enum ConfigCommand {
    /// 读取配置项
    Get { key: String },
    /// 设置配置项
    Set { key: String, value: String },
    /// 列出全部配置
    List,
}

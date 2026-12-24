# mcv

Minecraft 命令行管理工具：`mcv` 管理本地游戏实例，`mcvx` 管理独立服务器。

[English](README.md) · [命令参考](docs/commands.md) · [整合包支持](docs/modpack-support.md)

## 安装

支持 macOS 和 Linux。使用 [rustup](https://rustup.rs/) 安装 Rust，在本仓库目录执行：

```sh
cargo install --locked --path .
```

Cargo 包名为 `mcv-cli`。一次安装同时提供 `mcv` 和 `mcvx` 两个命令，新版本不再单独安装 `mcpacker`。

## 通过 mcv 管理本地游戏

```sh
mkdir my-instance
cd my-instance
mcv init --mc 1.21.1 --loader fabric
mcv add sodium
mcv lock
mcv sync
```

也可以进入一个新的实例目录，执行 `mcv install path/to/pack.mrpack` 导入 Modrinth 整合包，或指定 CurseForge 的 `.zip` 文件。

- 管理 Minecraft 版本、Java 运行环境、已保存的账号信息以及共享下载缓存。
- 搜索模组、解析依赖、将精确版本写入 `mcv.lock`，并校验安装文件。
- 检查模组依赖、导出实例与备份存档。

无需登录或启动游戏，即可下载客户端运行时及资源：

```sh
mcv install 1.20.1 --loader quilt --loader-version 0.28.1 --assets
```

客户端运行时安装支持原版、Fabric、Forge、Quilt 和 NeoForge 的兼容版本。在 mcv 自有应用获得 Minecraft 认证接口授权并完成正版资格验证流程前，账号登录和客户端游戏启动（包括离线模式）暂不可用。程序不内置其他应用的 Client ID；填写 `microsoft-client-id` 或修改本地账号记录并不等于获得授权。

从明确指定的新整合包文件升级原有实例：

```sh
mcv update --target modpack --from updated.mrpack --check
mcv update --target modpack --from updated.mrpack
```

升级前检查原整合包管理的文件，遇到用户修改冲突时拒绝覆盖，并保留存档及非托管文件。

## 通过 mcvx 管理服务器

将整合包转换为独立服务器：

```sh
mcvx install my-pack.mrpack --output my-server --memory 4G
cd my-server
# 阅读 Minecraft EULA，接受后在 eula.txt 中设置 eula=true。
mcvx run
```

安装时可以通过 `--accept-eula` 明确接受 EULA。安装还会生成 `start.sh` 和 `start.bat`，其启动目标与 `mcvx run` 一致。

没有整合包时，在空目录中初始化一台服务器：

```sh
mcvx init --mc 1.21.1 --loader none
```

服务端支持原版、Fabric、Forge、Quilt、NeoForge。新建 Forge 或 Quilt 服务器时需要提供 `--loader-version`；导入整合包则使用其清单中指定的精确版本。

| 命令 | 用途 |
|---|---|
| `mcvx install <pack>` | 将 Modrinth 或 CurseForge 整合包转换为服务器 |
| `mcvx init` | 初始化服务器运行环境 |
| `mcvx run` | 在前台启动服务器 |
| `mcvx export` | 导出锁文件、配置和本地模组，用于部署 |
| `mcvx deploy` | 通过 SSH/SCP 部署配置包 |

通过 `mcvx --help` 和 `mcvx install --help` 查看所有选项。安装过程保留整合包指定的文件路径，校验已有哈希，过滤不支持服务端的条目，并按顺序应用通用和服务端覆盖文件。

## 下载源

两个工具共享 `~/.mcv/config.toml` 配置。

- **Modrinth：** 官方元数据与整合包声明的下载地址。
- **CurseForge：** 默认选择 `auto`。用户配置授权 API Key 时走官方源，否则选择 MCIM。
- **MCIM：** 集成已实现，但在完成其要求的[启动器登记](https://www.mcimirror.top/guide/rules/register)之前禁止发起实际请求。因此当前版本尚不能免 Key 下载 CurseForge 整合包。
- **镜像源：** BMCLAPI 和 MC 光速镜像源可用于具有独立可信上游校验和的精确 Forge/NeoForge 安装器以及部分可再分发 Maven 依赖。官方地址始终保留为回退源；游戏本体、资源、未签名元数据及未经验证的依赖仍从官方源获取。

```sh
mcv config set curseforge-source official
mcv config set mirror bmclapi
mcv config set concurrency 8
mcv doctor
```

自己的授权 CurseForge API Key 可以通过 `CURSEFORGE_API_KEY` 环境变量或 `curseforge-key` 配置字段设置；环境变量优先，配置输出隐藏 Key。程序不内置共享 Key。

## 开发

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets
cargo build --locked --bins
```

更多细节见[项目架构](docs/architecture.md)和[故障排查](docs/troubleshooting.md)。

## 许可证

[GNU Affero General Public License v3 或更高版本（AGPL-3.0-or-later）](LICENSE)。

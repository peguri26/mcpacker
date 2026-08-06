# mcv — Minecraft CLI 版本管理器 PRD

## 1. 背景与定位

mcv 是一个 **CLI 优先的 Minecraft Java 版管理器**，设计理念对标 Python 生态的 uv：
用一个工具统一版本安装、实例管理、加载器安装、Mod 管理、整合包安装与游戏启动，
强调**可脚本化、极快、全局缓存去重、少废话**。

对标关系：

| uv | mcv |
|---|---|
| `uv python install` | `mcv install`（游戏版本）/ `mcv java install`（Java 运行时） |
| `uv init` + `pyproject.toml` | `mcv init` + `mcv.toml` |
| `uv.lock` | `mcv.lock` |
| `uv add` / `uv remove` | `mcv add` / `mcv remove`（Mod） |
| `uv lock` / `uv sync` | `mcv lock` / `mcv sync` |
| `uv run` | `mcv run` |
| 全局缓存 | `~/.mcv/cache/` |

**竞品定位**：不做 GUI（区别于 HMCL/PCL2/Prism），差异化是纯 CLI、可脚本化、共享缓存去重、跨平台。

## 2. 目标与非目标

### 目标

- v1 支持 **vanilla + Fabric + NeoForge**，优先最新版本
- 完整生命周期：安装 → 声明 → 锁定 → 同步 → 启动
- Mod 管理（Modrinth 单源）与整合包安装（`.mrpack` + CurseForge `.zip`）
- 微软账号登录（v1 即有）
- 全局内容寻址缓存，实例间去重

### 非目标（明确不做）

- GUI / TUI
- CurseForge 作为 mod 在线源（只支持其整合包格式）
- 老版本加载器（LiteLoader / legacyfabric / cleanroom）
- QuickPlay 快速开始、authlib-injector 外置登录、崩溃报告自动分析
- MultiMC/mcbbs 整合包格式
- 实例克隆、schematic 查看、音乐、皮肤管理等 GUI 功能
- `mcv server`（开服）与 `mcv export`（打包分享）→ **下一版本**

## 3. 用户画像

- 本人：整合包玩家 + 开发者，现有环境为 HMCL/PCL 安装的 Forge 系整合包
- 需求场景：纯终端操作、脚本化批量管理、多实例、快速复现整合包

## 4. 核心概念

### 4.1 实例（Instance）

实例 = 一个独立游戏目录 = **任意目录**。目录即项目：

- 目录内直接是 `mods/`、`config/`、`saves/`、`logs/`（游戏目录即实例目录，无 `.minecraft` 嵌套）
- `mcv.toml`（声明）与 `mcv.lock`（锁定）位于实例根目录

### 4.2 全局缓存（`~/.mcv/`）

所有实例共享，只存一份：

```
~/.mcv/
├── cache/
│   ├── versions/<id>/<id>.json, <id>.jar     # 版本清单 + 客户端 jar（manifest sha1 寻址）
│   ├── libraries/<坐标>/<版本>/<sha1前12>/x.jar  # 坐标分桶 + 内容哈希兜底
│   └── assets/<index_id>/<hash前2>/<hash>     # 资源，哈希寻址
├── java/<major>/...                          # mcv 下载的 Java 运行时
├── auth.json                                 # 微软账号令牌（多账号，权限 0600）
└── config.toml                               # 全局配置
```

冲突解决：同坐标同版本但内容不同的 jar → sha1 不同 → 自动分成两条缓存记录，互不污染。
所有下载文件按 lock 中记录的 sha1 校验兜底。

### 4.3 声明与锁定（UV 同款语义）

- `mcv.toml`：人读的声明（游戏版本、加载器、mod 范围）
- `mcv.lock`：机读的锁定（每个 mod 及传递依赖的精确 version-id / sha1 / url / size）
- 修改声明 → `mcv lock` 重新解析 → `mcv sync` 应用

## 5. 功能需求

### 5.1 版本管理

- `mcv install <版本>`：读 `version_manifest_v2.json`，下载版本 JSON + client jar + libraries + assets 索引到缓存；`latest-release` / `latest-snapshot` 关键字；版本范围（如 `26.x`）可选
- 增量下载：已存在且 sha1 正确则跳过

### 5.2 加载器（M2）

- **Fabric**：`meta.fabricmc.net` 纯 HTTP 拼补丁 JSON（`inheritsFrom` + KnotClient mainClass + 带 sha1 的库）
- **NeoForge**：下载 installer jar → 读 `install_profile.json` → 本地用 Java 跑 `installertools` 对 vanilla jar 打二进制补丁生成 `minecraft-client-patched` → 拼补丁 JSON（`inheritsFrom` + 26 库 + `--fml.*` 参数），classpath 首位是 patched jar
- 统一模型：补丁 JSON 继承 vanilla JSON，增量 libraries，改 mainClass；缓存寻址统一"坐标 + sha1"

### 5.3 Java 运行时管理

- `mcv java install <major>`：Adoptium API 下载运行时到 `~/.mcv/java/`
- `mcv java list`：列出已装 + 检测系统 Java（兜底）
- `mcv run` 自动匹配版本 JSON 的 `javaVersion.majorVersion`，缺失时提示安装

### 5.4 账号认证

- `mcv login`：微软 device code 流程（浏览器输码）→ Microsoft token → XBL → XSTS → Minecraft token
- 令牌存 `~/.mcv/auth.json`，refresh token 自动续期；支持**多账号**
- `mcv run --account <名>` 选择账号；`mcv run --offline` 离线模式（自定 username + 生成 UUID）兜底
- `mcv logout` / `mcv accounts` 管理

### 5.5 Mod 管理（M3）

- **Modrinth 单源** + 本地文件
- `mcv add <slug|本地jar>`：按实例加载器筛版本 → 递归解析 required 依赖 → 下载（sha1 校验）→ 写 `mods/` + toml + lock
- `mcv add --type resourcepack|shader`：资源包/光影（Modrinth 同 API）
- optional 依赖不自动装，记录并提示
- `mcv remove`：删文件 + 更新声明与 lock
- 版本声明用范围（如 `"0.6"`），lock 锁精确

### 5.6 整合包安装（M3）

- **`.mrpack`**：解 zip → `modrinth.index.json`（游戏版本/加载器/依赖清单带 sha1）→ 自动建实例 → 下载全部 → 解压 `overrides/`
- **CurseForge `.zip`**：解 zip → `manifest.json`（projectID/fileID）→ 下载策略：**已配置 key 走官方 API，未配置回退内置公共代理**（Prism 式 key 优先 + PCL2 式代理兜底，代理列表可在 config.toml 配置）
- **整合包升级**（并入 `mcv update`）：检查整合包新版本并升级

### 5.7 启动

- `mcv run`：递归合并继承链 → 平台规则过滤 libraries → 解压 natives 进缓存 → 匹配 Java → 组装参数（`--gameDir` 实例目录、`--assetsDir` 缓存、`--accessToken`、`--uuid`、`--username`、`--userType msa`）
- `[launch]` 配置：内存、自定义 JVM 参数、自定义游戏参数

### 5.8 诊断与维护（M4）

- `mcv verify`：全部文件 sha1 完整性校验
- `mcv doctor`：环境诊断（Java 匹配、令牌有效、缓存损坏、**重复 Mod 检测**：同名不同版本共存）
- `mcv backup`：saves 打包备份
- `mcv cache prune`：清理缓存

### 5.9 脚本化（全局）

- 所有查询类命令支持 `--json`（英文 key）供脚本消费
- 稳定退出码：成功 0，失败非 0
- CLI 输出中文，`--json` 输出英文 key

## 6. 命令清单

| 命令 | 说明 |
|---|---|
| `mcv init` | 当前目录建实例 |
| `mcv install <版本>` | 下载游戏版本进缓存 |
| `mcv add <目标>` | 加 mod / 资源包 / 光影 / 本地文件 |
| `mcv remove <目标>` | 移除 |
| `mcv lock` | 解析并锁定 |
| `mcv sync` | 按 lock 补全 |
| `mcv run [--offline] [--account]` | 启动 |
| `mcv update [--check]` | 检查/升级 mc、加载器、mod、整合包 |
| `mcv login` / `mcv logout` / `mcv accounts` | 账号 |
| `mcv java install <major>` / `mcv java list` | Java 运行时 |
| `mcv list` | 缓存版本 + 本地实例 |
| `mcv verify` | 完整性校验 |
| `mcv doctor` | 环境诊断 |
| `mcv backup` | 存档备份 |
| `mcv cache dir` / `mcv cache prune` | 缓存 |
| `mcv config get/set` | 全局配置 |

## 7. 文件格式

### 7.1 mcv.toml（实例声明）

```toml
[instance]
name = "我的整合包"
minecraft = "26.2"              # 或 latest-release / 范围
loader = "neoforge"             # none | fabric | neoforge
loader-version = "26.2.0.48-beta"  # 省略 = 最新

[dependencies]
sodium = "0.6"
fabric-api = "*"

[launch]
memory = "4G"
jvm-args = []
game-args = []
```

### 7.2 mcv.lock（锁定，机读）

游戏版本 + sha1、加载器精确版本、每个 mod（含传递依赖）的 Modrinth version-id / 文件名 / sha1 / url / size、本地文件哈希。

### 7.3 全局配置 config.toml

`curseforge-key`、`mirror`（官方/BMCLAPI）、代理列表、下载并发数。

## 8. 非功能需求

- **性能**：并发下载，UV 式"快"；已缓存则秒级启动准备
- **跨平台**：macOS / Windows / Linux（natives 按平台规则处理）
- **可复现**：lock 锁定一切，实例目录可整体拷贝
- **稳健**：所有下载 sha1 校验；缓存内容哈希兜底

## 9. 里程碑

| 期 | 内容 | 验收 |
|---|---|---|
| **M1** | init / 版本+库+资源下载（provider 抽象）/ 微软登录（多账号）/ Java 管理 / `[launch]` / run | 26.2 离线+在线进主菜单 |
| **M2** | Fabric / NeoForge 安装 | 两种加载器都能启动 |
| **M3** | mod 管理 / `update` / 资源包光影 / `.mrpack` + CurseForge `.zip` 整合包 | 装好一个真整合包能玩 |
| **M4** | 并发下载 / `verify` / `doctor`（含重复 mod 检测）/ `backup` / `cache prune` / 错误处理 | 全命令可用 |

下一版本：`mcv server`（开服）、`mcv export`（打包分享）。

## 10. 已确认决策记录

1. 纯 CLI，无 GUI/TUI
2. 实例 = 目录即项目，游戏目录即实例目录（无 `.minecraft` 嵌套）
3. 全局缓存 `~/.mcv/`，坐标 + sha1 内容寻址
4. 支持 vanilla + Fabric + NeoForge，最新版本优先
5. Java：`mcv java install`（Adoptium）+ 系统 Java 检测兜底 + 自动匹配
6. Mod：Modrinth 单源 + 本地文件，递归 required 依赖
7. 微软账号登录 v1 即有，支持多账号，离线兜底
8. mod 声明范围，lock 锁精确（UV 同款）
9. 整合包：`.mrpack` + CurseForge `.zip`（key 优先 + 公共代理兜底）
10. `mcv server` / `mcv export` 下一版本
11. 加：`[launch]` 配置、镜像 provider、`mcv update`、`--json` 输出、多账号、资源包/光影、`verify`/`doctor`/`backup`
12. 加：重复 mod 检测（doctor）、整合包升级（update）
13. 不做：QuickPlay、authlib-injector、崩溃分析、multimc/mcbbs 格式、实例克隆、老加载器、GUI 功能

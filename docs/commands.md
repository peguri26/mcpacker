# mcv 命令参考文档

所有命令在实例目录内执行（`mcv run` 等依赖 `mcv.toml` 的命令），除特别说明外。
查询类命令支持 `--json` 输出（英文 key）。退出码：成功 `0`，失败非 `0`。

---

## 全局选项

| 选项 | 说明 |
|---|---|
| `--help` / `-h` | 帮助 |
| `--version` / `-V` | 版本号 |
| `--json` | JSON 输出（查询类命令），key 为英文，值保持原始数据 |

---

## mcv init

在当前目录创建实例。

```bash
mcv init [--name <名称>] [--mc <版本>] [--loader <none|fabric|neoforge>]
```

行为：

- 目录已存在 `mcv.toml` 时报错退出（不覆盖）
- 生成 `mcv.toml`：`minecraft` 默认 `latest-release`，`loader` 默认 `none`
- 不下载任何文件（下载由 `mcv install` / `mcv sync` 完成）

示例：

```bash
mcv init --name 我的整合包 --mc 26.2 --loader neoforge
```

---

## mcv install

下载游戏版本到全局缓存（versions + client jar + libraries + assets 索引）。

```bash
mcv install <版本> [--type <release|snapshot>]
```

版本参数：

- 具体版本：`26.2`、`1.21.1`
- 关键字：`latest-release`（默认）、`latest-snapshot`
- 范围：`26.x`（最新匹配）

行为：

- 读 `version_manifest_v2.json` 找版本 → 下载版本 JSON → 并行下载 client jar 与全部 libraries（按 sha1 校验，已存在且正确则跳过）
- 下载资源索引（assets index），资源文件按需下载（首次启动时补齐）
- 不修改任何实例

示例：

```bash
mcv install 26.2
mcv install latest-snapshot --type snapshot
```

---

## mcv add

添加 Mod / 资源包 / 光影 / 本地文件到实例。

```bash
mcv add <slug|本地路径|URL> [--type <mod|resourcepack|shader>] [--no-deps] [--save]
```

- `<slug>`：Modrinth 项目 slug（如 `sodium`），默认 `--type mod`
- `<本地路径>`：本地 jar 文件，直接复制进 `mods/`（或对应目录），写入 lock（sha1）
- `--type`：`mod`（默认）、`resourcepack`、`shader`，决定文件落位 `mods/` / `resourcepacks/` / `shaderpacks/`
- `--no-deps`：跳过 required 依赖解析
- `--save`：默认行为——写 `mcv.toml` 声明并执行锁定；`--no-save` 则只下载不声明

行为（在线源）：

1. 查询 Modrinth：`GET /v2/project/<slug>` → versions 列表
2. 按实例加载器（fabric / neoforge / none）与游戏版本过滤
3. 选择匹配声明范围的版本，取 `files[0]`（url + sha1 + size）
4. 递归解析 required 依赖（`dependencies[].dependency_type == "required"`），optional 依赖记录并提示"未安装"
5. 并行下载（sha1 校验）到实例对应目录
6. 写声明（范围）并锁定（精确）

示例：

```bash
mcv add sodium
mcv add fabric-api --no-deps
mcv add ./localmod.jar
mcv add iris --type shader
```

---

## mcv remove

从实例移除 Mod / 资源包 / 光影。

```bash
mcv remove <slug|文件名>
```

行为：

- 删除对应文件（`mods/`、`resourcepacks/`、`shaderpacks/` 下）
- 从 `mcv.toml` 声明移除；传递依赖在无其他引用时一并移除（`--no-deps` 可保留文件）
- 重新锁定

---

## mcv lock

解析并生成 `mcv.lock`。

```bash
mcv lock [--update <目标>]
```

行为：

- 读取 `mcv.toml` 声明 → 解析所有依赖（含传递）→ 选定精确版本 → 写 `mcv.lock`
- 所有库与 mod 记录 sha1 / url / size
- `--update`：对指定目标忽略 lock 缓存重新解析（升级通道）

---

## mcv sync

按 `mcv.lock` 补全实例缺失文件。

```bash
mcv sync
```

行为：

- 对照 lock 检查实例 `mods/`、`resourcepacks/`、`shaderpacks/` 与全局缓存
- 缺失/损坏（sha1 不符）的下载补全；多余文件不删（只报告）
- 无 lock 时先执行 `mcv lock`

---

## mcv run

启动游戏。

```bash
mcv run [--offline] [--account <名称>] [--username <名称>]
```

选项：

- `--offline`：离线模式（自定 username + 生成 UUID，不校验账号）
- `--account`：使用指定账号（`mcv accounts` 列出）；默认用最近登录账号
- `--username`：离线模式下的游戏名

行为（完整流程）：

1. 检查 `mcv.toml` / `mcv.lock` 存在，缺失时提示 `mcv init` / `mcv lock`
2. 确保游戏版本已安装（未装则自动 `mcv install`）
3. 加载器未安装时自动安装（Fabric/NeoForge 流程见 PRD 5.2）
4. 递归合并继承链版本 JSON → 平台规则过滤 libraries → 解压 natives 进缓存
5. 按 `javaVersion.majorVersion` 匹配 Java：`~/.mcv/java/` → 系统检测 → 提示 `mcv java install`
6. 组装 JVM 参数：内存（`[launch].memory`，默认 2G）→ classpath → natives → `[launch].jvm-args` → 游戏参数（`--gameDir` 实例目录、`--assetsDir` 缓存、`--assetIndex`、`--version`、`--accessToken`、`--uuid`、`--username`、`--userType msa|legacy`）→ `[launch].game-args`
7. 启动子进程，透传 stdout/stderr，退出码透传

示例：

```bash
mcv run
mcv run --offline --username Steve
mcv run --account 小号
```

---

## mcv update

检查 / 执行升级。

```bash
mcv update [--check] [--target <mc|loader|mod|modpack>] [--all]
```

行为：

- 默认仅检查并报告：游戏版本、加载器、各 mod、整合包是否有新版本（Modrinth / meta / manifest 对照）
- `--check`：只报告，不修改（默认行为）
- 执行模式：`mcv update` 升级 mod（按声明范围重新解析，`mcv lock --update` 语义）；`mcv update --target mc` 升级游戏版本；整合包升级走 `mcv update --target modpack`（重新拉 index，比对版本号，下载增量 + 覆盖 overrides）
- 升级前自动备份 `mcv.toml` / `mcv.lock`

示例：

```bash
mcv update --check --json   # 脚本检查
mcv update --target mod     # 升级全部 mod
```

---

## mcv login / mcv logout / mcv accounts

微软账号管理。

```bash
mcv login
mcv logout <名称|--all>
mcv accounts [--json]
```

`mcv login` 行为（device code 流程）：

1. 请求 `login.microsoftonline.com` device code → 输出浏览器地址 + 用户码
2. 轮询令牌 → 依次交换 XBL token → XSTS token → Minecraft token
3. 获取 profile（UUID + 用户名），存入 `~/.mcv/auth.json`（0600）
4. 多账号追加存储；refresh token 过期自动续期（下次使用时）

---

## mcv java

Java 运行时管理。

```bash
mcv java install <major版本>      # 如 25 / 21 / 17 / 8
mcv java list [--json]
```

- `install`：Adoptium API 下载运行时到 `~/.mcv/java/<major>/`，记录实际版本
- `list`：列出 `~/.mcv/java/` 已装运行时 + 检测到的系统 Java（路径 + 版本），标记哪个会被自动匹配

---

## mcv list

查询。

```bash
mcv list [--json]          # 缓存中的游戏版本 + 检测到的本地实例（含 mcv.toml 的目录）
mcv list versions [--json] # 仅缓存版本
mcv list instances [--json]# 仅实例（名称/游戏版本/加载器/mods 数）
```

---

## mcv verify

完整性校验。

```bash
mcv verify [--fix]
```

行为：

- 校验实例全部文件（mods、资源包、光影）sha1 对照 lock；缓存中 libraries / assets 抽检
- 输出损坏清单；`--fix` 重新下载修复

---

## mcv doctor

环境诊断。

```bash
mcv doctor [--json]
```

检查项：

- Java：版本 JSON 要求 vs 可用运行时（缺失提示 `mcv java install`）
- 令牌：`auth.json` 可读、格式、过期状态
- 缓存：损坏文件（sha1 抽查）
- **重复 Mod 检测**：`mods/` 中同名不同版本共存（如 `sodium-0.6.0.jar` + `sodium-0.5.0.jar`），列出重复对
- 配置：`config.toml` 合法性、key 是否配置

输出检查结果列表（通过/警告/错误），错误时退出码非 0。

---

## mcv backup

存档备份。

```bash
mcv backup [--output <路径>]
```

行为：

- 打包实例 `saves/` 为 zip：`<名称>-<日期>.zip`（默认输出到实例外，如 `~/mcv-backups/`）
- 输出备份文件路径

---

## mcv cache

缓存管理。

```bash
mcv cache dir        # 打印缓存路径（~/.mcv/cache/）
mcv cache prune      # 清理：未被任何实例 lock 引用的 libraries / 版本
```

---

## mcv config

全局配置。

```bash
mcv config get <key>
mcv config set <key> <value>
mcv config list [--json]
```

配置项：

| key | 说明 | 默认 |
|---|---|---|
| `curseforge-key` | CurseForge API key（整合包下载，官方 API 优先） | 空 |
| `mirror` | 下载镜像：`official` / `bmclapi` | `official` |
| `proxy` | 公共代理列表（CurseForge 无 key 时兜底，逗号分隔） | 内置默认 |
| `concurrency` | 下载并发数 | 16 |

示例：

```bash
mcv config set curseforge-key abc123...
mcv config set mirror bmclapi
```

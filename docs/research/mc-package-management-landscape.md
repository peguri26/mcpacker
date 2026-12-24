# Minecraft 包管理生态与数据源能力（调研记录）

> 历史调研记录（2026-10）。其中免 Key CDN 与社区代理的实验现象不代表当前授权或可用的产品功能。mcv-cli 已禁止未登记的 MCIM 实际请求和绕过官方授权拒绝的主机改写。现行源策略见项目 README；复验脚本只允许 Modrinth 和授权的 CurseForge 官方 API。历史结论保留用于追溯。

调研日期：2026-10-02。方法：抓取各项目官方 README / 文档站与 Modrinth、CurseForge 官方 API 文档，未读源码。
标 `未核实` 的条目不要当结论用。

## 1. 结论摘要

1. **Minecraft 圈的"uv 位子"是空的。** 没有任何工具同时做到：确定性求解（改 MC 版本/loader 后自动重解）+ 精确可执行的诊断 + 锁文件 + 全局内容寻址缓存。
2. **这不是没人要，而是官方长期没做。** Modrinth 官方仓库 `#228`（2023-06-22）与 `#912`（2023-11-27）就是这个需求，后者被前者标为 duplicate 后关闭，至今未实现。
3. **缺口不在"缺索引"，而在"缺约束语义"。** 支持哪些版本/加载器这类事实，Modrinth 已按版本粒度提供且服务端可过滤；CurseForge 也通过 `latestFilesIndexes` 提供。真正缺的是：版本区间、client/server 依赖粒度、以及**根本无法声明的冲突**（mixin / registry / 加载顺序 / 资源覆盖）。
4. **因此索引是燃料，不是引擎。** 索引能买到快、离线、可复现、跨源身份统一；买不到约束的真值。若把索引当引擎，得到的只是"很快、能离线、依然不知道该报什么错"的工具。
5. **可做的范围（本项目的目标）**：确定性、可复现、可归因的求解与诊断。**不可承诺**："解出来就一定能跑"——MC 的不兼容大部分不可声明，这是知识问题而非算法问题。

## 2. 同类项目对照

| 项目 | 性质 | 声明式清单 | 锁文件 | 内容寻址去重 | 装游戏/Java/loader | 启动游戏 | 服务器生命周期 | **求解/诊断** |
|---|---|---|---|---|---|---|---|---|
| [lobbify-anvil](https://github.com/Lobbify/lobbify-anvil) | CLI + TUI，TS/Node | `anvil.toml` | `anvil.lock`（sha256 全量 pin） | 有（共享 store + gc/fsck） | 有 | **明确不做** | 无 | 无（有 diff/why/verify） |
| [shard](https://github.com/Th0rgal/shard) | CLI + Tauri 桌面，Rust | profile.json | 无独立锁文件 | 有（SHA-256，mods/资源包/光影） | 有（Adoptium Java） | 有（`--headless`） | 无 | 无 |
| [packwiz](https://github.com/packwiz/packwiz) | CLI，Go | `pack.toml` | `index.toml` + `.pw.toml`（含 hash） | 无（有本地 cache 目录） | 无（依附 Prism/MultiMC） | 无 | 仅安装器 | 仅 `migrate` 版本字段 |
| [mcman](https://github.com/deniz-blue/mcman) | CLI，Rust | `server.toml` / `network.toml` | 大小+哈希校验 | 有（缓存） | 仅服务端 jar | 明确不负责运行 | 服务端向 | 无 |
| [ferium](https://github.com/gorilla-devs/ferium) | CLI，Rust | config.json（profile） | 无 | 无 | 无 | 无 | 无 | 无（逐 mod 取最新兼容版） |
| [Polymerium](https://github.com/d3ara1n/Polymerium) | GUI + CLI(`trident`) + MCP，C# | profile.json（`packages` 显式钉版本） | 无 | 有（symlink 共享） | 有 | 有 | 无 | 依赖图可视化 + 冲突/缺失提示，无求解 |
| [ModLint](https://github.com/Basinity/ModLint) | CLI，Java，MIT | — | — | — | — | 不启动（静态扫描） | — | **诊断完整**（见 §5） |
| [ModpackResolver](https://github.com/iTrooz/ModpackResolver) | Web + CLI，TS | — | — | — | — | — | — | 反向求解：给定 mod 集推荐 MC 版本 |
| [nixcraft](https://github.com/loystonpais/nixcraft) | Nix Flake | Nix 代码 | `flake.lock` | 复用 Prism/vanilla assets | 有 | 有 | systemd 服务 | 无 |
| [ModForge-CLI](https://github.com/Frank1o3/ModForge-CLI) | 已归档（2026-07-03） | schema 驱动 | — | — | — | — | — | 曾有 `resolve` + policy engine |
| [portablemc](https://github.com/theorzr/portablemc) / [cmd-launcher](https://github.com/telecter/cmd-launcher) | CLI 启动器 | `instance.toml`（配置非锁） | 无 | 无 | 有 | 有 | 无 | 无 |
| Modrinth App (Theseus) | GUI（官方） | 无 | 无 | 无 | 有 | 有 | 无 | 自动装依赖；**换版本不重解**（见 §4） |

## 3. Modrinth API 事实

Base：`https://api.modrinth.com/v2`（无需 key；限流按 IP，**300 req/min**，响应头带 `X-Ratelimit-Limit/Remaining`）。
项目总数：首页 **100,000+**（changelog 2026-01-18 更新）。

- `GET /project/{id|slug}/version`：支持**服务端过滤** `loaders=` 与 `game_versions=`。每个版本返回：
  - `version_number`、`version_type`（release/beta/alpha）、`status`（listed/archived/draft/unlisted/scheduled）
  - `game_versions[]`、`loaders[]`、`environment`（11 值枚举，**含字面 unknown**）
  - `dependencies[]`：`{project_id, version_id(可空), file_name, dependency_type}`，`dependency_type ∈ required|optional|incompatible|embedded`
  - `files[]`：`hashes.sha1` / `hashes.sha512`、`url`、`size`、`filename`、`primary`
  - `date_published`
- `GET /projects?ids=[...]`：批量项目查询（现存代码按 50 一批分块）。
- `POST /version_files`：由哈希反查版本。`POST /version_files/update`：**由哈希 + loaders + game_versions 批量取「最新兼容版本」**——这是「批量升级」的现成原语。
  ⚠ 两个坑（实测）：路径是**下划线**的 `/version_files/update`（官方文档页把它渲染成 `/versionfiles/update`，那条路径 404）；返回值是**按哈希索引的 dict**，不是数组。
- **关键限制**：依赖是 **project 级**、**没有版本区间**；`version_id` 可空；匹配不到的外部依赖只剩一个 `file_name` 字符串（连它属于哪个项目都不知道）。

## 4. CurseForge API 事实

Base：`https://api.curseforge.com`，认证 `x-api-key`（`console.curseforge.com` 申请）。官方文档明确有第三方 modding service 的申请通道。

**三道锁：**

1. **分页硬上限**（官方原文）：`The maximum page size is 50 results per page and capped at 10000 total results. Note: The limit is (index + pageSize <= 10,000).`
   → 全量抓取必须**切分查询空间**（`gameVersion` / `classId` / `categoryId` / `modLoaderType`，或换 `sortField` 多次 union 合并），否则会在第 10,000 条静默截断。
2. **key + 分发权**：mod 上有 `allowModDistribution`，作者可禁止第三方自动下载（社区 PSA 与 itzg 镜像的 "Mods Need Download" 现象印证）。
   → **元数据可缓存，文件不可转存**。合规做法（对照 anvil 的 replay provenance）：对 `allowModDistribution=false` 只存元数据 + 指纹，永不缓存文件本体。
3. **元数据比 Modrinth 更粗**：
   - 好：`GET /v1/mods/{id}` 直接返回 `latestFilesIndexes[]`（每个 `gameVersion × loader` 的最新 `fileId` + `releaseType` + `modLoader`）——"支持什么版本/加载器"这个索引 CF 是免费给的。
   - 坏：`dependencies: [{modId, relationType}]` 是 **project 级**（连 `version_id` 都没有，比 Modrinth 更糊）；`gameVersions[]` 是**版本号、loader 名与侧别 token 混装的数组**（例：`1.21,Client,Fabric,1.21.8,...`），需按 `gameVersionTypeId` / `sortableGameVersions` 拆分。侧别靠数组里的 `Client`/`Server` token 表达，**不是独立字段**（初稿写成「无 client/server 语义」，实测修正）。
- 其他可用端点：`POST /v1/mods`（按 ids 批量）、`POST /v1/mods/files`（按 fileIds 批量）、`POST /v1/fingerprints` 与 `/v1/fingerprints/fuzzy`（murmur2 指纹反查身份）、`GET /v1/minecraft/version`、`GET /v1/minecraft/modloader`。
- 文件字段：`hashes`（sha1/md5）、`fileFingerprint`（murmur2）、`modules[].fingerprint`、`releaseType`(release/beta/alpha)、`serverPackFileId`/`isServerPack`、`exposeAsAlternative`/`alternateFileId`/`parentProjectFileId`、`isAvailable`、`downloadUrl`。
- **未核实**：CF 的限流数值（API 文档页未写）、`FileRelationType` 的具体枚举值、Terms of Use 关于镜像/爬取的原文。

## 5. 两个"半块"参照实现

**诊断半块 —— ModLint**（静态扫 `mods/` 或 `.mrpack`，读 jar 字节，不启动游戏）。它证明"读 jar 拿真约束"是可行的：

> mcv 的 `doctor` 现在也走这条路（`src/mc/jarfacts.rs`），已覆盖 `missing-dependency`、`version-range-violation`（分别用 fabric-loader 谓词与 maven 区间求值）、`wrong-loader`、`duplicate-mod-id`（只算顶层 mod；Fabric 的嵌套模块是正常去重）、`declared-incompatibility` 与侧别；**尚未**做 mixin-overlap、resource-override、bundled-library-clash、access-widener 与 curated masterlist。
>
> **2026-10 实测：`mixin-overlap` 不能从 mixin 配置算，已明确不做**（除非将来愿意写 class 解析器）。理由：mixin 配置里只有 `package` + mixin *类名*，真正的目标类在编译后的 `@Mixin(...)` 注解里；把它当成目标会得到大量假热度——在一个 10 mod 的真实实例上，“fabric-api 与 modmenu 共享 47 个类”全部是 Fabric API 自己的 mixin 类（mod 混入其它 mod 的 mixin 是常态），既真又无用；即便改成只比 `net.minecraft.*`， “两个 mod 都 patch 同一个热门类” 也几乎对每对 mod 成立。ModLint 之所以能做，是因为它用 ASM 读注入注解并限定在 `@Overwrite/@Redirect/...` 这些真正会打架的注入点上——那是一个 class 解析器的工程量，而信号仍然只能事后解释，不值得在当前阶段做。

| finding | 说明 |
|---|---|
| `missing-dependency` | 声明的必需依赖不在集合里 |
| `version-range-violation` | 依赖在但版本不满足区间（**用各 loader 自己的判定库求值**：Fabric 用 fabric-loader 的谓词，Forge/NeoForge 用 maven range） |
| `wrong-loader` / `duplicate-mod-id` | 加载器不匹配 / 同一 mod id 两份 jar |
| `declared-incompatibility` | mod 声明的 `breaks`/`conflicts` |
| `resource-override` / `bundled-library-clash` / `access-widener-conflict` | 资源覆盖、Jar-in-Jar 库版本冲突、AW 冲突 |
| `mixin-overlap` | ASM 读注入注解，只算 `@Overwrite/@Redirect/@ModifyConstant/@ModifyArg`（**启发式**，单独一档 severity） |
| `known-bad-combination` | curated YAML masterlist（LOOT 式），每条带 `problem` + `fix` |

它的作者自陈的空白值得抄进设计：**"你必须同时装 X" 这种知识在 mod 元数据里根本无法表达**；`breaks` 声明在发版时就冻结了，弃更的 mod 永远不会再发一版。
另有两点它做不到、而"实例知道自己是什么"的工具能做到：模组文件夹无法告知侧别，所以**单侧依赖一律不判**；它只读不启动，所以拿不到运行时真值。

**迁移半块 —— packwiz `migrate minecraft` / `migrate loader`**：只迁移 pack 的版本字段（交互确认），不重解 mod。兼容性判断发生在 `packwiz update --all` 那一侧，逐 mod 取"与当前目标兼容的最新版"，**无回溯、无冲突归因**。

**官方需求的原文（可直接引用为产品动机）**：
- `#228`（2023-06）：切 MC 版本后应"禁用不支持的 mod → 尝试找匹配版本 → 连同依赖一起装回来"。
- `#912`（2023-11）："改完实例的 MC 版本后，Update 按钮给的还是**旧 MC 版本**的最新版 mod；要么逐个手动换版本，要么自己发现哪些 mod 没有新版本"。

## 6. 为什么没人做到

1. **真约束在 jar 里，不在索引里**：Fabric 的 `fabric.mod.json`（`depends`/`breaks` + 谓词）、Forge/NeoForge 的 `mods.toml`/`neoforge.mods.toml`（`[[dependencies]]` + maven range + `mandatory`/`side`/`ordering`/`breaks`）。
2. **绝大多数冲突不可声明**：mixin 注入、registry id、加载顺序、资源覆盖。所以不存在完备求解器；纯求解器永远只能处理"可声明的那一部分"。
3. **身份不是命名空间**：同一个 mod 在 Modrinth / CurseForge / GitHub 上是不同 id、不同哈希；fork 与移植使"语义同一、身份不同"。跨源等价关系两边官方都不提供。
4. **锁不等于能跑**：config / 世界数据 / options 不在包管理器管辖内。

## 7. 实测（`scripts/api-probe.py`，2026-10-02）

这是连通性 + 正确性探针（不是单元测试）：它真的打两个平台的 API，并检验本文档与 ADR 依赖的事实。

```sh
scripts/api-probe.py                                            # 两个平台（官方 CF 需 key）
scripts/api-probe.py --modrinth-only
scripts/api-probe.py --curseforge-only                         # 仅授权官方 API
```

### Modrinth —— 14/14 通过

| 断言的事实 | 实测结果 |
|---|---|
| 限流 300/min | 响应头 `X-Ratelimit-Limit: 300`、`X-Ratelimit-Remaining: 300` |
| 版本端点的服务端过滤可信 | `loaders`+`game_versions` 过滤后返回的每个版本都真的包含这两者（0 例外） |
| 版本 schema 完整 | `version_number`/`version_type`/`game_versions`/`loaders`/`environment`/`dependencies`/`date_published`/`status`/`files[].hashes.sha1` 全部在位 |
| 枚举封闭 | `environment` 与 `version_type` 实际取值全部落在文档枚举内 |
| 哈希 → 身份 | `POST /version_files`（sha1）拿回同一个 version id |
| 批量升级原语 | `/version_files/update` 返回 dict（见 §3 的修正），结果满足目标 loader + game_version |
| 批量项目查询 | `GET /projects?ids=[...]`，3 个不同 id → 3 个项目 |
| **依赖元数据有多稀疏** | 30 个热门 mod 中**只有 12 个声明了 required 依赖**、16 个声明了任何依赖；33 条边里 **32 条没有 `version_id`**（仅 1 条钉了版本） |

### CurseForge —— 经内置代理 13/13 通过（6 项官方专属跳过）

| 断言的事实 | 实测结果 |
|---|---|
| mods class id | 发现为 **6**（`/v1/categories?gameId=432&classesOnly=true`，slug `mc-mods`） |
| 哈希算法枚举 | `algo` 观测到 **1、2**（sha1、md5） |
| 发布渠道枚举 | `releaseType` 观测到 **1、2**（release、beta；alpha 未出现在样本） |
| 依赖关系枚举 | `relationType` 观测到 **3（20 条）与 2（4 条）**（30 个 mod、24 条边） |
| `gameVersions` 混装 | 确认，且含侧别 token：`1.21,Client,Fabric,1.21.8,…,Server,…` |
| 侧别语义 | 靠 `gameVersions` 里的 `Client`/`Server` token，不是字段 |
| `latestFilesIndexes` | 存在，键为 `fileId/filename/gameVersion/gameVersionTypeId/modLoader/releaseType`（JEI 有 119 行） |
| **禁止第三方分发** | 30 个 mod 中 **19 允许、11 禁止 → 37% 禁止**。索引只存元数据 + 指纹、永不转存文件不是可选项而是硬约束 |
| 批量端点 | `POST /v1/mods`、`POST /v1/mods/files` 均可用 |
| 内置代理的真实能力面 | 支持 `/v1/mods/{id}`、`/v1/mods/{id}/files/{id}`（`data.downloadUrl` → `edge.forgecdn.net`）、`/v1/mods/search`、`/v1/categories`；**不支持** `/v1/games`、`/v1/fingerprints`、`/v1/minecraft/*`（404） |

### 仍未核实（需要官方 key）

CF 官方分页上限（`index + pageSize <= 10,000`）与边界行为、CF 官方限流数值、`POST /v1/fingerprints` 指纹回环、`/v1/games` 与 `/v1/minecraft/*`、Terms of Use 的镜像与转存条款原文。

补上官方部分：`mcv config set curseforge-key <key>` 后跑 `scripts/api-probe.py`（脚本只读、不打印 key、默认 0.2s 间隔；key 也可由 `$CURSEFORGE_API_KEY` 或 `--curseforge-key` 提供）。

## 8. 免 key 读取 CurseForge 的四条路

先说结论：**“大部分管理器不需要 key”不是因为不需要 key，而是因为 key 不在用户手上**——它在管理器里，或在某个第三方服务里。2022 年前不是这样：`addons-ecs.forgesvc.net/api/v2/...` 是公开免 key 的，Overwolf 关停后（MultiMC #4728，2022-05；itzg #2045，2023-03）大家才被迫分流。

| 路线 | 代表 | 机制 | 代价 |
|---|---|---|---|
| ① **客户端内置 key** | HMCL、Prism | 以第三方应用身份申请一份 key 打包进程序；Prism 的 wiki 写 “Set this if you want to use your own”，社区在流传被提取的 key | key 会泄露、会被限流（Prism 社区反馈 403/504）；HMCL #6293 显示它连 `edge.forgecdn.net` 下载都注入 `x-api-key` |
| ② **从官方 App 提取 key** | `shard` 的 `curseforge_key_extractor.py` | 对官方 CurseForge AppImage 发一个 84KB 的 Range 请求（offset 82926761），解压后 grep `"cfCoreApiKey":"` | 灰色、随 App 版本失效（脚本硬编码了版本号）；这正是 ① 里泄露 key 的来源 |
| ③ **第三方元数据服务 / 镜像**（调用方免 key） | **MCIM**、cfwidget | 服务方自己持 key 或爬取，对外暴露免 key 接口 | 依赖第三方可用性；数据可能滞后；上游被封会一起挂 |
| ④ **从 fileId 推导 CDN 直链** | 各家代理 | `https://edge.forgecdn.net/files/{id/1000}/{id%1000}/{filename}` | 只解决下载，不解决元数据；CF 正在往 CDN 强制鉴权走 |

### MCIM（mod.mcimirror.top）—— 基本就是「已经建好的全量索引」

首页自报缓存：**Modrinth 163,162 项目 / 1,459,443 版本；CurseForge 358,334 mod / 2,429,506 文件**。接入方式是**域名替换**（`api.curseforge.com` → `mod.mcimirror.top/curseforge`，`api.modrinth.com` → `mod.mcimirror.top/modrinth`），路径与参数与官方一致。

实测（2026-10-02，免 key）：

- `GET /curseforge/v1/mods/238222/files/9027820` → 含 **`hashes`（algo 1=sha1、2=md5）**、**`fileFingerprint`（murmur2）**、**`dependencies: [{modId, relationType}]`**、`gameVersions`（含 `Client`/`Server` token）、`releaseType`、`downloadUrl`（`edge.forgecdn.net/files/9027/820/…`，就是路线 ④ 的形状），以及**文件对象上的 `sync_at` 时间戳**（注意：`latestFiles[]` 里没有 `sync_at`，只有单独取文件时才有）。
- `GET /curseforge/v1/mods/{id}`、`GET /curseforge/v1/mods/search`、`POST /v1/mods`、`POST /v1/mods/files` 均可用；CDN 也做了映射（`edge.forgecdn.net` / `mediafilez.forgecdn.net` → `mod.mcimirror.top`，`/files/{a}/{b}/{name}` 302 到 `mediafilez`）。
- **不可用**：`/v1/games`、`/v1/minecraft/*`（均 404，见 §7）。

**2026-10 复验（重要更新）**：MCIM 已重写为 Rust 并补上了 `/curseforge/v1/fingerprints`（`POST`，`{game_id}` 变体也有），**所以指纹查询不再需要 key**：

- `POST /curseforge/v1/fingerprints` body `{"fingerprints": [3381845377]}` → `{"data": {"exactMatches": [{"file": {...}, "id": <modId>, "latestFiles": [...]}], ...}}`，与官方同形。
- 指纹是 **unsigned int64**：抽样的 50 个文件里 36 个 ≥ 2^31、无负数；同一份文件用 **signed** 形式查询会返回 0 命中，用 unsigned 则命中且返回的 `hashes` 与本地 SHA-1 一致（已实测）。
- **算法不是普通 MurmurHash2**：它**跳过空白字节**（0x09/0x0A/0x0D/0x20），且初始长度用“非空白字节数”（`h = 1 ^ norm_len`），常数 `0x5bd1e995`，尾部与雪崩同 MurmurHash2。参考实现：<https://github.com/meza/curseforge-fingerprint>（`src/addon/fingerprint.cpp`，仓库自称是 CF 自己用的 C++）；其测试向量 `test1.md → 3608199863`、`test2.md → 3493718775` 可直接当单测向量。用错的算法（普通 MurmurHash2）会对每个真 jar 给出看似合理但不同的值，查询永远是 0 命中——**这类 bug 必须靠外部向量或真机验证，不能靠自写第二实现交叉验证**（同源误解会一起错）。

**CDN 强制鉴权已成事实**（不只是趋势）：官方博客 2026-06-10 宣布、**7 月 16 日起生效**，`edge.forgecdn.net` 直连下载需 `x-api-key`。实测（无 key）：`edge.forgecdn.net/files/9027/820/...` 的 HEAD 返回 302、range GET 返回 **404**；同样路径换到 **`mediafilez.forgecdn.net` 返回 206**；MCIM 的 `/files/...` 也 302 到 `mediafilez` 并 206。即：免 key 下载仍然可行，但要换到官方 CDN 的另一个主机名。
- 官方要求接入方**登记 User-Agent**（`mcmod-info-mirror/mcim-rust-api#12`），并发布了缓存日期语义文档（`/guide/semantics/freshness`）。

**这推翻了我之前在 ADR 里写的「身份层需要 key」**：MCIM 的 file 对象同时给 sha1 与 murmur2，所以 `sha1/murmur2 → (平台, 项目, 文件)` 的映射可以完全免 key 建立；CF 全量索引也不必自己爬。

### cfwidget（api.cfwidget.com）—— 元数据备份，但不够用

自 2013 年、10 亿+ 请求、**无需 key**、无正式限流（“aim to make no more than a few concurrent requests per second”）。`GET /{projectId}` 或 `/minecraft/mc-mods/{slug}`，响应含项目信息 + **全部文件列表**（JEI 实测 3804 个文件；每个文件有 `id/name/version/type/filesize/uploaded_at/display/versions[]`）。同一小时内缓存；官方文档提到响应值 `last_fetch`，但**实测项目响应的顶层字段里没有它**（实测修正）。

**缺**：`hashes`（无 sha1/md5/murmur2）、`dependencies`、CDN 直链（`url` 只是 CF 文件页）。→ 只能用于“项目是否存在 / 有哪些版本”，**做不了锁文件，也做不了身份解析**。

### 免得 key 的端到端结论（2026-10 实测）

- `mcv add cf:<slug>`：元数据走镜像、jar 从官方 `mediafilez` 主机下载，`mcv.toml` 写入 **引号包裹的限定 key**（`"cf:cupboard" = "*"`），随后 `lock --check` 为 current。
- `mcv add <手工下载的 CF jar>`：即使该 mod **只有 CurseForge 有**（Modrinth 没有该 sha1），无 key 也能经镜像指纹认出来并标为 `(curseforge)`；版本被钉住、依赖入图。
- 恢复能力：删掉或损坏某个 CF 文件后 `mcv sync` 能恢复——先用解析期已抓取的 blob（`reused 1 mod file`），缓存不可用时回网络；**坏 blob 不被信任**（由单测覆盖：复制后重新校验哈希，失败则把任务退回网络并删掉坏副本）。
- 目标变更：`mcv pin 1.21.4 --lock --dry-run` 时 CF 项目如实报告移动（`cupboard 4.2 -> cupboard-fabric-1.21-3.7`、downgrade），并且 **文件名里的 `1.21` 不是兼容范围**——CF 元数据的 `gameVersions` 里确实列了 `1.21.4`，所以按元数据而不是文件名过滤是对的；这里报告的 downgrade 是**按发布日期**算的（1.21.1 的 build 是 2026-09，1.21.4 的是 2025-08），属实情而非误报；dry-run 全程零写入。

### 对 mcv 的选择（建议）

1. **默认走官方 API**：有 key 时优先——最权威、最新，且下载会计入作者可见的来源统计。
2. **免 key 时降级到镜像**：MCIM 的全量索引 + 身份字段 + 指纹查询足以支撑索引层、身份层与诊断层；仓库实现即此路线，因此 **key 不是使用前提，只是配置选择**。
3. **不走路线 ②**（从官方 App 提取 key）：随 App 版本失效，而且是把别人的凭据拿来用；路线 ① 里泄露的 key 同理——会被限流，也会连累上游服务。
4. **下载走官方 CDN 的免 key 主机**（`mediafilez.forgecdn.net`，同一路径），不把镜像当带宽；镜像只做元数据与身份（以及官方主机彻底封掉时的逃生口）。
5. **把“哪一条路回答了”写进 lock**：镜像与官方的新鲜度/覆盖不同，同一份 lock 必须能说明事实来源（ADR 0002 §7）。
6. **礼貌与利益**：MCIM 要求接入方登记 User-Agent（`mcim-rust-api#12`），mcv 照做；下载不计入作者收益的问题通过第 4 条回避。

## 9. 来源

- Modrinth API 文档：<https://docs.modrinth.com/api/>（`/project/{id}/version`、`/projects`、`/version_files`、`/version_files/update`、项目与版本 schema）
- Modrinth 项目数 100,000+：<https://modrinth.com/news/changelog>（2026-01-18 条目）
- Modrinth 限流 300/min：<https://github.com/gorilla-devs/ferium/issues/454>
- Modrinth App 需求：<https://github.com/modrinth/code/issues/228>、<https://github.com/modrinth/code/issues/912>
- CurseForge API：<https://docs.curseforge.com/rest-api/>（Pagination Limits、`/v1/mods/search`、`POST /v1/mods`、`POST /v1/mods/files`、`File`/`FileDependency`/`Fingerprint` schema）
- CurseForge 第三方下载限制：<https://www.reddit.com/r/feedthebeast/comments/uswnhe/psa_curseforge_has_started_enforcing_restrictions/>、<https://docker-minecraft-server.readthedocs.io/en/latest/types-and-platforms/mod-platforms/auto-curseforge/>
- ModLint：<https://github.com/Basinity/ModLint>
- packwiz：<https://packwiz.infra.link/reference/commands/packwiz/migrate/minecraft/>
- 其余项目见 §2 表格链接；Modrinth 生态清单：<https://github.com/modrinth/awesome>
- 本文事实的复验脚本：`scripts/api-probe.py`（§7）

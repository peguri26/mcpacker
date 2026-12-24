# mcv — Minecraft CLI Version Manager & Launcher PRD

## 1. Background & Vision

`mcv` is a **CLI-first Minecraft Java Edition version manager and launcher**, designed with inspiration from `uv` in the Python ecosystem:
unifying game version installation, instance declaration, mod loader patching, mod dependency management, modpack installation, and game execution into a single, high-performance tool.

Key principles: **scriptable, extremely fast, global content-addressed deduplication, zero bloat**.

Comparison with `uv`:

| uv | mcv |
|---|---|
| `uv python install` | `mcv install` (game version) / `mcv java install` (Java runtime) |
| `uv init` + `pyproject.toml` | `mcv init` + `mcv.toml` |
| `uv.lock` | `mcv.lock` |
| `uv add` / `uv remove` | `mcv add` / `mcv remove` (Mods) |
| - | `mcv search` (interactive Modrinth mod search & install) |
| `uv lock` / `uv sync` | `mcv lock` / `mcv sync` |
| `uv run` | `mcv run` |
| - | `mcv export` (export standard .mrpack modpacks) |
| - | `mcv server` (headless dedicated server lifecycle) |
| Global Cache | `~/.mcv/cache/` |

**Product Positioning**: No bloated desktop GUI. Differentiated by pure CLI scriptability, deduplicated shared cache, and cross-platform reliability.

---

## 2. Goals & Non-Goals

### Goals

- Support **vanilla, Fabric, and NeoForge** loaders.
- Full lifecycle management: Init -> Declare -> Lock -> Sync -> Launch.
- Robust mod management (Modrinth source + local jars) and modpack installation (`.mrpack` + CurseForge `.zip`).
- Microsoft OAuth device code login with multi-account support and offline fallback.
- Global content-addressed caching to deduplicate assets and libraries across instances with garbage collection (`mcv cache prune`).
- Fast interactive terminal search (`mcv search`) with fzf-style two-pane navigation.
- Modpack export (`mcv export`) generating standard `.mrpack` archives.
- Dedicated headless server lifecycle (`mcv server init` & `mcv server run`).
- Target-driven resolution: changing the Minecraft version or loader re-resolves mods and reports what cannot follow, with attribution and a suggested fix. Dependency facts are three-valued — an unverifiable edge is reported, never silently treated as satisfied.

### Non-Goals

- Complex desktop GUI windowing (distinct from HMCL/PCL2/Prism).
- Legacy loaders (LiteLoader / legacyfabric / cleanroom).
- QuickPlay, authlib-injector, or automatic crash dump AI analysis.
- Promising that a resolution boots the game. Undeclarable conflicts (Mixin, registry, load order, resource overrides) are reported as heuristics and curated rules, never as guarantees; the promise is determinism, reproducibility and attribution.

---

## 3. Core Concepts

### 3.1 Instance

An instance is a self-contained game directory. **Any directory can be an instance**:

- Game files (`mods/`, `config/`, `saves/`, `logs/`) sit directly in the instance directory without `.minecraft` nesting.
- `mcv.toml` (declaration) and `mcv.lock` (lockfile) reside in the root of the instance.

### 3.2 Global Cache (`~/.mcv/`)

Shared across all instances:

```
~/.mcv/
├── cache/
│   ├── versions/<id>/<id>.json, <id>.jar     # Version manifests and client jars
│   ├── libraries/<coord>/<sha1_prefix>/x.jar # Maven coordinates + content hash bucket
│   └── assets/                               # Content-addressed objects
├── java/<major>/...                          # Adoptium Java runtimes
├── auth.json                                 # Microsoft account tokens (permissions 0600)
└── config.toml                               # Global configuration
```

---

## 4. Key Capabilities

### 4.1 Game Installation & Caching

- `mcv install <version>`: Downloads version JSON, client jar, libraries, and asset indexes.
- Idempotent and content-verified with SHA-1.

### 4.2 Loaders

- **Fabric**: HTTP resolution against Fabric meta; generates patch JSON with KnotClient main class and common libraries.
- **NeoForge**: Downloads the installer jar and runs its full install-profile processor chain (installertools, jarsplitter, AutoRenamingTool, binarypatcher) to produce the patched client or server jar. Clients launch through the generated version JSON; servers launch through the `neoforge_args.txt` the same install writes.

### 4.3 Mod Management & Interactive Search

- **Modrinth integration**: Direct query with loader and MC version filtering.
- **Recursive dependency tree**: Resolves required dependencies using topological deduplication.
- **Interactive Search (`mcv search`)**: fzf-style terminal browser with a result list, a details pane, and a live dependency tree. Mods are marked with `[Space]` and installed in one batch on `[Enter]`, with the tree turning into the install plan for the whole selection (each dependency flagged as installed, already picked, optional, or incompatible).

### 4.4 Modpack Engine

- **`.mrpack` (Modrinth)**: Unpacks index, auto-configures instance, downloads files concurrently, and extracts overrides.
- **CurseForge `.zip`**: Dual-channel download strategy (official API key prioritized with public proxy fallback).

### 4.5 Execution Engine

- Resolves version inheritance chain, evaluates platform rules, extracts natives, binds Java runtime, and spawns Minecraft process with full stdout/stderr passthrough.

### 4.6 Diagnostics & Maintenance

- `mcv doctor`: Diagnoses environment, token validity, duplicate mod files, and configuration.
- `mcv verify`: Validates SHA-1 integrity of all instance files with `--fix` recovery.
- `mcv backup`: Fast zip archiving of world saves.

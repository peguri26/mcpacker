# mcv Command Reference Manual

All commands operate inside an instance directory (commands depending on `mcv.toml` such as `mcv run`), unless specified otherwise.
Query commands support `--json` structured output with english keys. Exit codes: `0` for success, non-zero for failures.

---

## Global Options

| Option | Description |
|---|---|
| `--help` / `-h` | Show help manual |
| `--version` / `-V` | Show version |
| `--json` | Output in JSON format (query commands), keeps raw data values |

---

## mcv init

Create a new instance in the current directory.

```bash
mcv init [--name <name>] [--mc <version>] [--loader <none|fabric|neoforge>]
```

Behavior:

- Exits with an error if `mcv.toml` already exists (does not overwrite).
- Generates `mcv.toml`: `minecraft` defaults to `latest-release`, `loader` defaults to `none`.
- Does not download any files (downloads are handled on demand by `mcv install` / `mcv sync` / `mcv run`).

Examples:

```bash
mcv init --name "My Modpack" --mc 1.21.1 --loader fabric
```

---

## mcv install

Download Minecraft game version into global cache (versions + client jar + libraries + assets index).

```bash
mcv install <version|pack-path|url> [--type <release|snapshot>]
```

Version arguments:

- Concrete version: `1.21.1`, `1.20.4`
- Keywords: `latest-release` (default), `latest-snapshot`
- Ranges: `26.x` (matches latest matching release)
- Modpack file or URL: `.mrpack`, CurseForge `.zip`, or HTTP download URL

Behavior:

- Reads `version_manifest_v2.json` -> downloads version JSON -> parallel downloads client jar and all libraries (verified with SHA-1, skips if already present and valid).
- Downloads assets index; sound and texture objects are downloaded on demand or completed on first run.

Examples:

```bash
mcv install 1.21.1
mcv install ./origins-modpack.mrpack
```

---

## mcv search

Search mods on Modrinth interactively with fzf-style two-pane TUI and install directly.

```bash
mcv search [query] [--limit <n>] [--loader <loader>] [--mc <version>] [--plain] [--json]
```

Options:

- `[query]`: Search keyword (empty to browse popular optimization/utility mods).
- `--limit`: Maximum number of results to fetch (default `20`).
- `--loader`: Override loader filter (defaults to current instance `loader`).
- `--mc`: Override Minecraft version filter (defaults to current instance `minecraft`).
- `--plain`: Output results as plain text list instead of launching TUI.
- `--json`: Print raw search results as JSON.

The TUI shows the result list on the left, the highlighted mod's details on the top right, and a
live dependency tree on the bottom right. The tree follows the highlighted mod; once mods are
marked with `[Space]` it becomes the install plan for the whole selection, listing every
dependency that would be pulled in and flagging the ones already installed (`✓ installed`),
already picked (`✚ also selected`), optional (`○ optional`) or incompatible (`✗`). Dependencies
are fetched in the background, so the tree fills in without blocking input.

Interactive TUI Controls:

- `[↑ / ↓ / j / k]`: Navigate results list.
- `[Space]`: Mark/unmark the highlighted mod for installation. The footer counts the selection
  and the right pane previews everything that will be installed.
- `[Enter]`: Install every marked mod (or just the highlighted one when nothing is marked) into
  the current instance / Submit search query (in input mode).
- `[/]`: Focus search bar to type a new query.
- `[Tab]`: Switch focus between search bar and results list.
- `[Esc / q]`: Exit.

Examples:

```bash
mcv search
mcv search sodium
mcv search shaders --plain
mcv search "" --loader fabric --mc 1.21.1
```

---

## mcv add

Add mod, resource pack, shader pack, or local jar file to instance.

```bash
mcv add <slug|local_path|url> [--type <mod|resourcepack|shader>] [--no-deps] [--no-save]
```

- `<slug>`: Modrinth project slug (e.g. `sodium`). A project key from another registry carries its prefix (`cf:238222`); in `mcv.toml` such a key needs quoting (`"cf:jei" = "*"`), because TOML bare keys cannot hold a colon.
- `<local_path>`: Local `.jar` file path, copied to `mods/` and recorded into `mcv.lock`. These bytes are looked up against the registry index, so a jar downloaded by hand is *identified* rather than left as an opaque file:
  - identified ("hand.jar is sodium mc1.21.1-0.6.13-fabric (modrinth)") — the project enters the dependency graph, its dependencies are resolved, and the version you handed over is the one the lock keeps, under its own file name so nothing is re-downloaded;
  - not published ("not published on Modrinth; recorded as a local file") — the lock entry is the only record of the file, and `doctor` will say it declares nothing it can check;
  - not looked up at all with `--no-fetch`;
  - a file whose bytes are already installed is reported as already installed and the copy is withdrawn, because two jars holding one mod id is what a loader complains about at startup.
- `--type`: Target type: `mod` (default), `resourcepack`, `shader`.
- `--no-deps`: Skip recursive resolution of required dependencies.
- `--no-save`: Download and lock only without writing to `mcv.toml [dependencies]`.

Behavior:

1. Queries Modrinth v2 API with loader and MC version filtering.
2. Matches target version range, selecting primary artifact.
3. Recursively resolves `required` dependencies with project ID deduplication.
4. Concurrently downloads files with SHA-1 verification.
5. Cleans up older jar files of the same mod if replacing/upgrading.
6. Writes declared dependency to `mcv.toml` and updates `mcv.lock`.

Examples:

```bash
mcv add sodium
mcv add fabric-api --no-deps
mcv add ./my-custom-mod.jar
mcv add iris --type shader
```

### Where a project comes from

A dependency key names its registry. A bare key (`sodium`, `AANobbMI`) is Modrinth, and anything
else carries a prefix — CurseForge is `cf:<id>` or `cf:<slug>`:

```bash
mcv add cf:jei                      # by slug, or cf:238222 by id
```

```toml
[dependencies]
"cf:jei" = "*"                      # quoted: TOML bare keys cannot hold a colon
sodium = "*"
```

CurseForge is read through whichever route this installation has:

- **its own API** when `mcv config set curseforge-key <key>` has been run: the authoritative source,
full pagination, and downloads attributed to this tool.

- **the community mirror** (`mod.mcimirror.top`) with no key. It serves projects, files, SHA-1/MD5
hashes, murmur2 fingerprints, dependency edges, `downloadUrl` and — since its Rust rewrite —
`POST /v1/fingerprints`, so **a key is not needed to identify a jar either**: `mcv add` names a file
downloaded from curseforge.com by its MurmurHash2 fingerprint through the mirror. Its responses use
the official shapes, which is what lets one set of types read both routes.

- `mcv doctor` prints which route is in use and what it cannot answer, because a refusal is usually
explained by it.

Two limitations worth knowing before they surprise you: CurseForge publishes no version *number*, so
a requirement is matched against the file's display name (`19.51.0.418 for Fabric 1.21.1`), which is
what a pack manifest calls it too; and a file whose author disabled third-party distribution locks
with an empty URL, so `mcv lock` can record it and `mcv sync` will say it cannot fetch it.

Downloads go to CurseForge's own CDN, never through the mirror's bandwidth. The API hands out
`edge.forgecdn.net`, which now answers a request without an API key with 404 (CurseForge began
requiring a key for direct CDN downloads in July 2026), so the same path is fetched from
`mediafilez.forgecdn.net` — the official host that serves it without a key — and `mcv` reports a 401
rather than failing silently if a host starts insisting.

---

## mcv remove

Remove a mod from the instance.

```bash
mcv remove <slug|filename>
```

Behavior:

- Deletes the file from disk (`mods/`, `resourcepacks/`, `shaderpacks/`).
- Removes the entry from `mcv.toml` `[dependencies]`.
- Updates `mcv.lock`.

---

## mcv lock

Resolve dependencies for the instance target and generate or refresh `mcv.lock`.

```bash
mcv lock [--check] [--upgrade] [--upgrade-package <slug>] [--prerelease <if-necessary|allow|disallow>] [--exclude-newer <YYYY-MM-DD>] [--force]
```

Behavior:

- Solves the declared dependencies against the instance target from `mcv.toml` and writes `mcv.lock` with exact versions, SHA-1s, dependency edges and the `[solve]` inputs.
- **Minimum change**: a version the lock already pinned is kept unless the target or a declared requirement excludes it. Only `--upgrade` / `--upgrade-package` move versions (they are inputs to the resolver, so the report still shows `~ old -> new` against the real lock).
- `--check`: offline. Answers whether `mcv.lock` still matches `mcv.toml`; a newly released mod version does **not** make it stale. Reports one of `current` / `stale` / `unverifiable` (`--json`), exits non-zero unless current, and cannot be combined with `--upgrade*`. The lock records the routes it was solved through (`[solve] routes`), and `--check` warns — without failing — when this install reads through different ones, because a mirror's freshness is not the registry's.
- `--prerelease`: uv-style policy — `if-necessary` (default: prefer a release, fall back to a prerelease with a warning), `allow` (newest wins, prereleases included), `disallow` (only prereleases available is an error).
- `--exclude-newer`: uv's flag. Versions published after the cutoff (day granularity) are treated as if they did not exist, so a resolution can be reproduced later; it is recorded in `[solve]` and a different cutoff is a different solve input.
- `--force`: write the resolvable subset even when blockers remain. Without it, blockers are reported as a `Because …` derivation and `mcv.lock` is left untouched.
- Entries nothing declares (local files, `--no-save` adds, modpack installs) are carried over, and files the new lock supersedes are recorded so `mcv sync` removes them.
- For versions whose jar is already on disk, the resolution also reads what those bytes declare: the registry's version-less "requires" becomes the range the mod actually asks for, and dependencies the registry was never told about are followed. A dependency the jar declares on a module bundled inside another jar is checked by presence, because its version and the bundle's version are unrelated numbers.
- When a set of choices has blockers, it backtracks: the mod that *declared* the unsatisfied requirement is moved to its next-best candidate, up to four times per run, and the skipped versions are reported ("did not use sodium 0.8.13: sodium declares incompatibility with iris <1.8.13"). Because a version nobody has read is now read when the resolution depends on it (`lock` fetches that jar — up to **12 jars / 64 MB per run** — to a SHA-1-addressed blob cache, parses it, and solves again), one `lock` settles on a set that works instead of needing a `sync` in between to discover a conflict; `sync` then installs those very bytes rather than fetching them again. `--no-fetch` turns the reading off and resolves from cached facts alone, and a warning names every selected version whose metadata was never read, because what those versions declare about each other is unknown. Facts and jars are both caches (`~/.mcv/jarfacts/`, `~/.mcv/cache/jars/`): deleting them costs time, never correctness.

---

## mcv pin

Declare which Minecraft version and loader this instance runs (uv's `python pin`).

```bash
mcv pin <mc> [--loader <none|fabric|neoforge>] [--lock] [--dry-run] [--prerelease <if-necessary|allow|disallow>] [--exclude-newer <YYYY-MM-DD>]
```

Behavior:

- Writes `mcv.toml` only, canonicalising `latest-release` / `26.x` against the version manifest. Backs up `mcv.toml` and `mcv.lock` to `.bak`.
- `--lock`: additionally runs `mcv lock` (like `uv add`, which edits and resolves in one step).
- `--dry-run`: solves against the new target and prints the report — who moves, who cannot follow, why, and what to remove — writing nothing. Exits non-zero when blockers exist.
- Without `--lock`, `mcv.lock` is left out of date on purpose; `mcv lock --check` reports it.

---

## mcv sync

Synchronize and complete missing or corrupted instance files against `mcv.lock`.

```bash
mcv sync [--dry-run] [--locked]
```

Options:

- `--dry-run`: list what would be downloaded and deleted, touching nothing.
- `--locked`: refuse to run when `mcv.lock` no longer matches `mcv.toml` (offline check).

---

## mcv tree

Display the dependency tree of the instance (similar to `cargo tree`).

```bash
mcv tree [--invert] [--depth <n>] [--no-dedupe] [--json]
```

Options:

- `--invert` / `-i`: Invert tree to show what depends on what (inverse dependency tree).
- `--depth` / `-d <n>`: Maximum display depth.
- `--no-dedupe`: Do not deduplicate repeated dependency nodes (by default repeated branches are collapsed with `(*)`).
- `--json`: Output full tree in structured JSON format.

Examples:

```bash
mcv tree
mcv tree --depth 2
mcv tree -i
```

---

## mcv run

Launch Minecraft game client.

```bash
mcv run [--offline] [--account <name>] [--username <name>] [--log-level <LEVEL>]
```

Options:

- `--offline`: Offline mode with a custom username and the stable offline UUID derived from it (skips Microsoft authentication).
- `--account`: Use specified account name (from `mcv accounts`). Defaults to active / most recently used.
- `--username`: In-game username under offline mode.
- `--log-level`: Console level for the game's output: `off`, `error`, `warn`, `info` (default), `debug`, `trace`. Lines without a level (JVM warnings, stack traces) are always kept, and the untruncated log still lands in `logs/latest.log`, so filtering the console loses nothing.

Behavior:

1. Ensures vanilla game version and libraries are installed.
2. Ensures mod loader (Fabric / NeoForge) is installed and patched.
3. Merges version inheritance chain and evaluates Mojang OS/Arch platform rules.
4. Extracts native dynamic libraries to cache with stamp protection.
5. Resolves matching Java runtime (`javaVersion.majorVersion`).
6. Assembles JVM arguments, memory (`[launch].memory`), classpath, and game arguments.
7. Spawns Java process and transparently passes through stdout, stderr, and exit codes.

Examples:

```bash
mcv run
mcv run --offline --username Steve
mcv run --account AltAccount
```

---

## mcv update

Check or perform updates for mods and modpacks.

```bash
mcv update [--check] [--target <mc|loader|mod|modpack>]
```

Behavior:

- `--check`: Reports available newer versions without modifying files (a query, so it exits 0 even when updates exist; use `mcv lock --check` as the CI gate).
- `mcv update`: `mcv lock --upgrade` followed by `mcv sync`, i.e. the same resolver as every other command. Backs up the lockfile to `mcv.lock.bak` first, and refuses to write anything when the upgrade has blockers.
- `mcv update --target mc`: Moves the instance to the latest Minecraft release through the `pin --lock` path, so a mod that cannot follow is reported as a blocker and the lock is left unchanged instead of half-updated.
- `mcv update --target loader`: Bumps the loader (Fabric/NeoForge) to the newest build for this Minecraft version.
- `mcv update --target modpack`: Checks whether the installed Modrinth modpack has a newer release.

---

## mcv login / mcv logout / mcv accounts

Microsoft Xbox Live Title authentication management.

```bash
mcv login
mcv logout <name|--all>
mcv accounts [--json]
```

`mcv login` workflow (Device Code flow):

1. Requests device code from Microsoft OAuth endpoint.
2. Prints verification URL and user code in terminal.
3. Polls token -> exchanges for XBL token -> XSTS token -> Minecraft token.
4. Fetches player profile (UUID + username) and saves into `~/.mcv/auth.json` (permissions `0600`).
5. Supports multiple accounts and silent auto-refresh on token expiration.

---

## mcv java

Java runtime management.

```bash
mcv java install <major_version>
mcv java list [--json]
```

- `install`: Downloads Adoptium OpenJDK to `~/.mcv/java/<major>/jdk` with SHA-256 verification.
- `list`: Lists managed JDK runtimes and auto-detected system Java installations.

---

## mcv list

Inspect cached versions and local instances.

```bash
mcv list [--json]
mcv list versions [--json]
mcv list instances [--json]
```

---

## mcv verify

Verify file integrity against `mcv.lock`.

```bash
mcv verify [--fix]
```

- Checks SHA-1 hashes of every file recorded in the lock, including local files (which carry no hash and are only checked for existence).
- `--fix`: Re-downloads corrupted or missing files.
- Exits non-zero when anything fails verification, so it can gate CI. Local files that cannot be repaired always fail.

---

## mcv doctor

Diagnose environment health.

```bash
mcv doctor [--json]
```

Diagnostic checks:

- Java compatibility against version manifest.
- Account token validity and expiration.
- **Mod graph**: every jar in `mods/` is read (metadata, and the modules bundled inside it), then checked for missing required dependencies, version ranges the installed version fails (evaluated in the declaring loader's own dialect — fabric-loader predicates or Maven ranges), jars built for another loader, two top-level mods claiming one id, declared `breaks`/`conflicts` that are present, and a client-only jar in a server instance. Findings the metadata cannot decide are reported as "cannot verify", never as a violation.
- Global configuration and API key setup.

Not covered yet: Mixin overlaps, access-widener conflicts, resource overrides, bundled-library version clashes and a curated known-bad list (what ModLint does beyond this).

Facts are read from the bytes, so they are verified against the SHAs in `mcv.lock`, cached under `~/.mcv/jarfacts/` and only exist for jars that were actually downloaded.

---

## mcv backup

Back up world saves plus instance configuration (`mcv.toml`, `mcv.lock`, `options.txt`, `config/`) into a zip archive.

```bash
mcv backup [--output <path.zip | dir>]
```

- Instances without worlds yet are still backed up (configuration only) with a warning.
- `--output` accepts either a file path or a directory; the default is `~/mcv-backups/<name>-<YYYYMMDD>.zip`.

---

## mcv export

Export the current instance into a standard `.mrpack` (Modrinth format) archive for sharing and redistribution.

```bash
mcv export [--output <path>] [--include-saves]
```

Options:

- `--output` / `-o <path>`: Destination path (defaults to `<instance-name>.mrpack`).
- `--include-saves`: Pack `saves/` world files into the archive overrides.

Behavior:

- Generates a standard `modrinth.index.json` referencing all installed online mods with exact SHA-1 / SHA-512 hashes and downloads URLs.
- Gathers configurations (`config/`), options (`options.txt`), and local mods into the `overrides/` folder.
- Automatically excludes sensitive tokens, logs, `.git/`, and temporary files.
- The exported `.mrpack` is 100% compliant with the Modrinth specification and can be imported directly into `mcv install`, Prism Launcher, HMCL, or the Modrinth App.

---

## mcv cache

Global cache management.

```bash
mcv cache dir
mcv cache prune [--dry-run] [--older-than <days>]
```

- `dir`: Print cache root directory.
- `prune`: Removes installer workspaces and leftover temp files, plus any version or library that no registered instance references and that is older than `--older-than` days (default `7`). Asset objects are never pruned, and when no instance is registered the reference set is unknown, so versions and libraries are left untouched.
- `--dry-run`: Preview what would be removed and how much space it would free.

---

## mcv config

Manage global configuration (`~/.mcv/config.toml`).

```bash
mcv config get <key>
mcv config set <key> <value>
mcv config list [--json]
```

Supported keys:

| Key | Description | Default |
|---|---|---|
| `curseforge-key` | CurseForge API key | `""` |
| `mirror` | Download mirror: `official` or `bmclapi` | `official` |
| `proxy` | Public proxy endpoints for CurseForge downloads | Built-in |
| `proxy-url` | HTTP/HTTPS network proxy (unset = use `HTTPS_PROXY`/`ALL_PROXY`, else connect directly) | unset |
| `log-level` | Console level for `mcv run` / `mcv server run`: `off`, `error`, `warn`, `info`, `debug`, `trace` | `info` |
---

## mcv server

Manage dedicated headless Minecraft server and remote deployment.

```bash
mcv server init [--mc <version>] [--loader <none|fabric|neoforge>] [--agree-eula] [--port <25565>]
mcv server run [--memory <4G>] [--nogui] [--jvm-args <args>] [--log-level <LEVEL>]
mcv server deploy <target> [--remote-dir <path>] [--port <ssh-port>] [--identity <key>] [--run] [--memory <4G>]
mcv server export [-o <path>]
```

Subcommands:

- `init`: Downloads the official vanilla `server.jar` from the Mojang manifest (plus the Fabric server launcher when `--loader fabric`). Automatically filters out client-only mods. Generates `eula.txt` and `server.properties` (an existing `server.properties` is kept as-is).
  `--loader neoforge` runs the NeoForge installer's processor chain over the vanilla server jar (as the official installer does) and writes `neoforge_args.txt`, which `mcv server run` launches through.
- `run`: Spawns the dedicated server with specified memory allocation in headless mode. Automatically ensures client-only mods (like Sodium/Iris) are excluded from server `mods/`.
- `deploy`: Synchronizes `mcv.toml`, `mcv.lock`, `config/`, `server.properties` and local mods to a remote Linux server over SSH/SCP. No bulky jars are uploaded — the remote server downloads the mods it needs itself. `--port` is the **SSH** port (not the Minecraft port, which comes from `server.properties`). With `--run` the remote server is started detached (`setsid nohup`), logging to `server.log` with its pid in `server.pid`, and the pid is checked before reporting success.
- `export`: Writes a lightweight server deployment archive (`<name>-server.tar.gz`, a few hundred KB) with the configuration, lockfile, `server.properties` and local mods — every public jar is left for the server to fetch.

Examples:

```bash
mcv server init --mc 1.21.1 --agree-eula --port 25565
mcv server run --memory 4G
mcv server export -o my-server-bundle.tar.gz
mcv server deploy root@192.168.1.100:/opt/mc-server --run
```

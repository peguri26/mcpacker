# mcv

Minecraft from the command line: manage local instances with `mcv`, and dedicated servers with `mcvx`.

[中文文档](README-zh.md) · [Command reference](docs/commands.md) · [Modpack support](docs/modpack-support.md)

## Installation

Supported platforms are macOS and Linux. Install Rust with [rustup](https://rustup.rs/) and run from this source checkout:

```sh
cargo install --locked --path .
```

The Cargo package is `mcv-cli`. One installation provides both executables: `mcv` and `mcvx`. There is no separate `mcpacker` executable in this version.

## Local Minecraft

```sh
mkdir my-instance
cd my-instance
mcv init --mc 1.21.1 --loader fabric
mcv add sodium
mcv lock
mcv sync
```

Or import a local Modrinth or CurseForge modpack with `mcv install path/to/pack.mrpack` (or `.zip`). Run it from a new instance directory.

- Manage Minecraft versions, Java runtimes, saved account information, and shared download caches.
- Search mods, resolve dependencies, pin exact versions in `mcv.lock`, and verify installed files.
- Inspect dependency conflicts, export instances, and back up saves.

Prepare a client runtime, including assets, without signing in or starting Minecraft:

```sh
mcv install 1.20.1 --loader quilt --loader-version 0.28.1 --assets
```

Client runtime preparation supports vanilla, Fabric, Forge, Quilt and NeoForge for compatible loader versions. Minecraft account login and client game launch (including offline mode) are disabled until mcv has its own approved authentication application and a verified entitlement flow. No third-party client ID is embedded. Set `microsoft-client-id` only for an authorized application; entering an ID or editing a local account record does not grant access.

Upgrade an imported pack by choosing its updated archive explicitly:

```sh
mcv update --target modpack --from updated.mrpack --check
mcv update --target modpack --from updated.mrpack
```

The upgrade checks ownership of existing pack files, reports conflicts with user changes, and preserves world saves and unmanaged files.

## Dedicated servers

Turn a modpack into a ready-to-run server with `mcvx`.

```sh
mcvx install my-pack.mrpack --output my-server --memory 4G
cd my-server
# Read the Minecraft EULA and set eula=true in eula.txt if you agree.
mcvx run
```

Passing `--accept-eula` to `mcvx install` records your acceptance. The installer also creates `start.sh` and `start.bat`; these use the same recorded launcher as `mcvx run`.

To initialize a server without a modpack, use an empty directory:

```sh
mcvx init --mc 1.21.1 --loader none
```

Supported server loaders: vanilla, Fabric, Forge, Quilt and NeoForge. For new Forge and Quilt servers, provide `--loader-version`. In an imported modpack, the exact loader version comes from the manifest.

| Command | Purpose |
|---|---|
| `mcvx install <pack>` | Convert a Modrinth or CurseForge archive |
| `mcvx init` | Install or initialize a server runtime |
| `mcvx run` | Launch the recorded runtime in the foreground |
| `mcvx export` | Archive the lock, configuration and local mods for deployment |
| `mcvx deploy` | Transfer a lightweight configuration bundle over SSH/SCP |

Use `mcvx --help` and `mcvx install --help` for all options. The server installer preserves declared file paths, checks available hashes, filters unsupported client-side entries, and applies server overrides after shared overrides.

## Download sources

Both tools share configuration in `~/.mcv/config.toml`.

- **Modrinth:** official metadata and manifest download URLs.
- **CurseForge:** `auto` chooses the official source when an authorized `CURSEFORGE_API_KEY` is set, or an explicit key is configured via `mcv config`. Otherwise it selects MCIM.
- **MCIM:** the implementation is present, but live requests are disabled until required [launcher registration](https://www.mcimirror.top/guide/rules/register) is complete. A no-key CurseForge download is not available in this build. The official source requires your own authorized key.
- **Mirrors:** BMCLAPI and MC Lightspeed may serve exact Forge/NeoForge installers and selected redistributable Maven libraries when an independently trusted upstream checksum is available. The original official URL remains the fallback. Minecraft game files, assets, unsigned metadata, and unverified libraries remain on official sources.

```sh
mcv config set curseforge-source official
mcv config set mirror bmclapi
mcv config set concurrency 8
mcv doctor
```

To use your authorized CurseForge key, supply it in the `CURSEFORGE_API_KEY` environment variable or the `curseforge-key` configuration field. The environment takes precedence; configuration output masks the stored value. No embedded shared key is shipped.

See [modpack support](docs/modpack-support.md) for side filtering, overrides and verification details.

## Development

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets
cargo build --locked --bins
```

See [architecture](docs/architecture.md) and [troubleshooting](docs/troubleshooting.md).

## License

[GNU Affero General Public License v3 or later (AGPL-3.0-or-later)](LICENSE).

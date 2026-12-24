# Architecture

`mcv-cli` is a single Rust library and two thin executable entry points. Each executable performs a distinct user-facing task; data, source policy and verification are shared.

## Module layout

| Path | Responsibility |
|---|---|
| `src/main.rs`, `src/bin/mcvx.rs` | Client and server entry points |
| `src/cli.rs`, `src/commands/` | Client command dispatch and server lifecycle |
| `src/core/` | Global configuration, instance specification, lockfile, caches |
| `src/mc/` | Game/loader metadata, dependency resolution, modpack planning, synchronization |
| `src/net/` | Artifact streaming, hash checks, redirects, downloading and source selection |
| `src/server_pack/parsers/` | Modrinth and CurseForge archive formats and optional client filtering |
| `src/server_pack/ops/` | Pack file download, override extraction, full dedicated-server loader installation |
| `src/server_pack/launch.rs` | Installed server launch description and argument generation |
| `src/auth.rs`, `src/java.rs`, `src/launch.rs` | Account and Java runtime management, client launch |

The resolver produces a target-driven dependency plan with attributed findings. Synchronization validates the selected artifact paths and checksums, stages downloads before modifying installed files, and records the resulting lockfile. Removing a dependency prunes unreachable transitive entries without deleting unmanaged local files.

## Shared pack installation

`mc::modpack` reads the input archive and plans the target side. It preserves exact file identities, paths, checksums, loader version and override ordering. It does not invoke the dependency resolver to replace pinned pack versions with newer versions.

Both frontends validate the output and lock it against concurrent installations, download selected files through the shared artifact pipeline, verify them, and apply ordered overrides. The client records an instance and lock. The server additionally installs the loader, writes scripts and saves the launch description. The shared instance/lock are written only after successful file installation. A missing launch description prevents managed server startup.

## Runtime and loader support

Client runtime preparation uses Minecraft's version inheritance and the Fabric, Forge, Quilt and NeoForge installer modules. Loader profiles remain separate from the concrete Minecraft version recorded in the lock. Client launch validates account provenance before preparing the executable; live authentication remains disabled pending the application's approval. Dedicated servers use the full loader installer, including its verified upstream checksum where available. Vanilla manifests are shared, but the server does not download client libraries or assets.

The server's `.mcvx-launch.toml` records an installed JAR or exact platform-specific loader argument files. Both `mcvx run` and start scripts use that description, so the presence of a vanilla `server.jar` cannot override an installed Forge, NeoForge or Quilt launcher.

## Sources and trust

- `core::config` stores user choices for source, proxy and concurrency.
- `net::artifact` checks URLs and each redirect, streams to staging paths and validates hashes before publication.
- Credentialed CurseForge transfers require the exact registry file identity and an authorized source. Generic downloads do not attach the CurseForge key.
- MCIM access is disabled until required registration is complete. The code explicitly distinguishes this state from an operational source.
- Mirror selection covers exact Forge/NeoForge installers and selected redistributable Maven artifacts only when their checksum comes from a trusted upstream source. The official URL remains the fallback; Minecraft game binaries, assets and unsigned metadata stay on official sources.

No account/API credentials are written to an instance lock, and game and installer subprocesses do not inherit `CURSEFORGE_API_KEY`.

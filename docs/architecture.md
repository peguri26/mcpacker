# Architecture

## Overview

McPacker is a single-binary Rust CLI that turns a client modpack into a runnable server directory.
The main flow is:

1. Parse CLI arguments.
2. Refresh the client-only keyword cache when the selected flow needs it.
3. Parse the input pack into a `ServerContext` and a list of `ModInfo` records.
4. Lock the output directory and download server-side files to their declared paths.
5. Apply the pack overrides.
6. Install the selected server loader and generate startup files.

The binary entry point lives in `src/main.rs` and orchestrates the whole pipeline.

## Core Data Types

### `ServerContext`

`ServerContext` carries the server-level information needed after parsing:

- Minecraft version
- loader type
- loader version
- ordered archive override directories

It is produced by the parser layer and consumed by the installer and generator layers.

### `ModInfo`

`ModInfo` represents one downloadable item:

- display name
- target file name
- optional exact relative path, when specified by the Modrinth index
- candidate download URLs and their explicit source origin
- hash value and hash algorithm
- side classification
- required flag

Parsers build `ModInfo` values, and the downloader consumes them.

## Module Layout

### `src/main.rs`

Defines the CLI surface with `clap`, validates input, chooses the parser by file extension, and runs the pipeline.

### `src/parsers/`

Responsible for understanding modpack formats and client-only filtering.

- `modrinth.rs`
  Parses `.mrpack` archives by reading `modrinth.index.json`.
- `curseforge.rs`
  Parses CurseForge `.zip` packs by reading `manifest.json`.
- `filter.rs`
  Manages the cached keyword list used for client-only matching in the CurseForge flow.

The parser layer returns normalized data so downstream code does not need to care which pack format was used.

### `src/ops/`

Responsible for the execution pipeline after parsing.

- `downloader.rs`
  Downloads files, applies retries, verifies hashes when available, and skips CurseForge resource packs. Modrinth paths are preserved.
- `installer.rs`
  Installs Fabric, Quilt, Forge, or NeoForge server runtime artifacts.
- `generator.rs`
  Extracts the ordered override directories, writes `eula.txt`, and creates startup scripts.
- `utils.rs`
  Holds small operational helpers such as making scripts executable on Unix.

### `src/models/`

Shared enums and structs, plus jar metadata extraction helpers used when a downloaded file needs a better final name.

### `src/ui/`

Small console formatting helpers for consistent terminal output.

### `src/utils.rs`

Filename sanitization used before writing downloaded files to disk.

## Execution Flow

## 1. CLI Validation

The CLI only accepts `.mrpack` and `.zip` input files.
Memory strings must be numeric values ending in `M` or `G`.
Parallel download count must be at least `1`.

## 2. Cache Handling

The client-only keyword cache is refreshed only when needed:

- `--update-list`
- CurseForge parsing with `--filter-client`

This avoids forcing network access for flows that do not use the cache.

## 3. Parsing

The parser layer produces a unified pair:

- `ServerContext`
- `Vec<ModInfo>`

Modrinth parsing is mostly manifest-driven.
CurseForge parsing selects the official authenticated API or the MCIM adapter for file names, availability, permitted download URLs, and checksums. MCIM requests remain gated until required registration; its cached project data must affirm third-party distribution and be fresh.

## 4. Downloading

The downloader preserves Modrinth file paths, uses `mods/` for CurseForge, and processes downloads concurrently through a shared client, applying CurseForge credentials only to the official HTTPS CDN.
For each mod it:

- resolves the best target filename it can find
- skips files already present when hashes match
- streams the response to disk
- verifies SHA-1 or SHA-512 when the pack provides a hash
- skips CurseForge `.zip` artifacts that resolve to resource packs

If any downloads fail, the command exits with an aggregate failure count.

## 5. Loader Installation

Loader installation uses three routes:

- Fabric: download a server launcher directly.
- Quilt: fetch the official installer and checksum, run it in a clean staging directory for the selected Minecraft and Quilt versions, and verify the runtime before importing it.
- Forge and NeoForge: select the official Maven repository, BMCLAPI, or the explicitly requested MC Lightspeed mirror. Verify mirror installers against a trusted upstream hash, fall back to official Maven if necessary, run in clean staging, and verify the generated startup artifacts.

Installer hash verification supports SHA-1, SHA-256, and SHA-512.

## 6. Output Generation

The generator:

- extracts the declared override directories in order
- writes `eula.txt`
- writes `start.bat` and `start.sh` using verified installer outputs

For modern Forge and NeoForge, startup scripts use the installed version’s argument files and the configured Java executable. The pack’s `user_jvm_args.txt` is preserved when supplied, and memory settings are appended when needed.

## Design Notes

The codebase uses a normalized pipeline:

- format-specific work stays in `parsers/`
- network and file execution stay in `ops/`
- shared value types stay in `models/`

That keeps the main flow simple and makes adding new pack formats or loader behaviors easier without rewriting the whole command.

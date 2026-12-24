# Modpack Support

## Supported Input Formats

McPacker currently accepts exactly two input types:

- Modrinth packs: `.mrpack`
- CurseForge packs: `.zip`

Any other file extension is rejected at CLI validation time.

## Supported Loader Families

The current code supports these server loader families:

- Fabric
- Quilt
- Forge
- NeoForge

The loader type and version are extracted from the modpack metadata, then passed into the installer and startup-file generator.

## Modrinth Support

### Source of Truth

Modrinth support is based on `modrinth.index.json` inside the `.mrpack` archive.

### What Is Read

McPacker reads:

- Minecraft version
- loader dependency
- file download URLs
- per-file hashes
- side environment flags

### Current Behavior

- Chooses `sha512` when present, otherwise `sha1`.
- Filters client-only mods by default.
- Keeps client-only mods only when `--keep-client` is set.
- Rejects selected entries with no download URLs.

### Side Handling

Side detection comes from `env.client` and `env.server`.
Files marked as unsupported on the server side are treated as client-only and removed unless `--keep-client` is enabled.

## CurseForge Support

### Source of Truth

CurseForge support is based on `manifest.json` inside the `.zip` archive.

### What Is Read

McPacker reads:

- Minecraft version
- loader list from `minecraft.modLoaders`
- file entries with `projectID`, `fileID`, and `required`

### Current Behavior

- Uses the primary loader when one is marked, otherwise the first loader entry.
- Selects the official CurseForge API with an authorized `CURSEFORGE_API_KEY` or MCIM without a key (`auto`); `--curseforge-source` can explicitly select either. MCIM requests remain disabled pending required integration registration. The official route resolves file IDs, filenames, permitted download URLs and SHA-1 hashes when provided. MCIM additionally requires explicit distribution permission, fresh project metadata and SHA-1 verification.
- The manifest itself does not contain per-file hashes; API metadata provides SHA-1 when available. All referenced files are attempted unless the optional client-side filter excludes them, including entries marked `required: false`.
- Since July 2026, CurseForge also requires authentication for the official HTTPS CDN; the key is supplied only to that CDN and the metadata API.
- Can apply client-only filtering only when `--filter-client` is enabled.

### Client-Only Filtering

CurseForge filtering is heuristic, not authoritative.
It uses the cached keyword list in `filter.rs` and resolved file names. McPacker reports unavailable metadata or downloads as errors instead of guessing URLs or switching sources to evade access restrictions.

## Download Behavior Across Formats

The downloader retries alternate URLs when available and prevents conflicting destination paths. For Modrinth it uses the validated relative paths from the index, including nested and non-mod files. For CurseForge it writes mods into `mods/`, sanitizes resolved filenames, and skips resolved resource-pack `.zip` archives.

If a file already exists and its hash matches the expected hash, it is reused.
For CurseForge, reuse is available when official file metadata supplies the SHA-1 checksum.

## Overrides Support

For Modrinth, McPacker applies `overrides/` followed by `server-overrides/` after downloading files; the server layer takes precedence. It ignores `client-overrides/`. For CurseForge, McPacker extracts the directory named in the manifest’s `overrides` field. Files are validated before joining paths to the output directory.

## Generated Output

A successful run produces:

- downloaded mods
- loader runtime files
- `eula.txt`
- startup scripts

For Forge and NeoForge, the generated output may also include:

- `installer.jar`
- installer scripts
- `installer.log`
- `user_jvm_args.txt`

## Known Limitations

- Only `.mrpack` and CurseForge `.zip` files are supported.
- CurseForge client-only filtering is best-effort and keyword-based.
- CurseForge manifests do not provide the same per-file hash data that Modrinth packs provide.
- CurseForge resource pack skipping depends on the resolved artifact name ending in `.zip`.

## Recommended Usage

### Modrinth

Use the default flow unless you explicitly want to keep client-side mods:

```bash
mcpacker pack.mrpack
mcpacker pack.mrpack --keep-client
```

### CurseForge

Enable filtering if you want client-only heuristics:

```bash
mcpacker pack.zip --filter-client
```

If filtering matters for your server, watch for warnings about incomplete metadata resolution and review the resulting `mods/` directory before deployment.

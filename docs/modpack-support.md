# Modpack support

`mcv install` imports a local game instance; `mcvx install` prepares a dedicated server. Both read the same manifest and preserve pinned versions rather than resolving newer releases.

| Pack format | Client | Server |
|---|---|---|
| Modrinth `.mrpack` | Yes | Yes |
| CurseForge `.zip` | Authorized source required | Authorized source required |

| Loader | Client runtime | Server runtime |
|---|---|---|
| Vanilla | Yes | Yes |
| Fabric | Yes | Yes |
| NeoForge | Yes | Yes |
| Forge | No | Yes |
| Quilt | No | Yes |

## Modrinth

The index declares Minecraft and loader versions, file destination paths, hashes, download URLs and client/server requirements. Shared paths are preserved, including nested paths and non-JAR files. Registry project metadata supplies a side only when the manifest leaves it unspecified. Explicit required, optional and unsupported requirements remain authoritative for a pinned pack. The client excludes server-only files. The server excludes client-only files unless `--keep-client` is supplied.

The selected entries are downloaded with the manifest hashes. Both SHA-1 and SHA-512 are verified when declared. Shared `overrides/` is applied first, followed by `client-overrides/` or `server-overrides/` according to target.

## CurseForge

The ZIP manifest supplies the Minecraft version, primary loader, project/file IDs and override directory. Exact metadata is obtained using an authorized registry source. The optional `--filter-client` server flag refreshes/uses a cached keyword list to exclude likely client-only entries; this is heuristic and not an authoritative statement about compatibility. The server conversion omits CurseForge resource-pack ZIP entries; the client imports them into the appropriate directory.

The default no-key MCIM path is **registration-gated**. Until registration is completed, select the official route with your own authorized CurseForge API key. Keys never ship with the program. Missing permissions, unavailable files or failed validation do not trigger unauthorized source switching.

## Files and integrity

- An exact destination and hash are used where the source supplies them.
- Alternate declared URLs may be tried for the same artifact.
- Managed metadata and unsafe paths cannot be overwritten by manifest paths or archive overrides.
- Staging and an output-directory lock prevent partial transfers and overlapping conversions from being mistaken for a complete installation.
- Override contents that differ from a downloaded artifact are treated as local contents rather than overwritten by a later repair.

The client and server retain the exact available registry IDs and installed SHA-1 in their lockfiles. A CurseForge transfer is reauthorized from its numeric project/file IDs and checksum; signed download URLs are not written into the lock. A Modrinth export refuses CurseForge entries rather than redistributing files or leaking URLs. Server installation additionally records the installed launch target. Existing managed instances are not overwritten by importing a new archive.

## Server installation

```sh
mcvx install pack.mrpack --output server
mcvx install pack.zip --curseforge-source official --filter-client
```

The second command requires a user-provided authorized key. Server files include `eula.txt`, startup scripts, lock and instance configuration, and the runtime launch description. Forge, NeoForge and Quilt installers may also emit installer logs and additional loader runtime files.

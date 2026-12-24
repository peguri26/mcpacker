# Troubleshooting

## Installation fails

- Confirm the archive contains either `modrinth.index.json` or `manifest.json`, not both.
- Use a new directory for an imported pack. To upgrade an existing managed client, choose the updated archive explicitly with `mcv update --target modpack --from <archive> --check` before applying the upgrade.
- Memory must use a numeric value and `M` or `G`, such as `768M` or `4G`. Parallel downloads must be positive.
- For a dedicated server with a new Forge or Quilt runtime, use `mcvx init --loader-version <exact-version>`.

## CurseForge requires a source

Run `mcv doctor` to see the configured route. MCIM is blocked pending registration for this integration. For now use your own authorized official key in the `CURSEFORGE_API_KEY` environment variable or the masked `curseforge-key` config field:

```sh
mcv config set curseforge-source official
mcvx install pack.zip --curseforge-source official
```

A restricted or missing file, an invalid checksum, or a refused request is not bypassed via another download host. Check the pack's original file IDs, availability and your authorization.

## Downloads or installer verification fail

Use `mcv config set proxy-url <proxy-url>` or the installer-specific `--proxy` option. Retry with a lower `--parallel` count for unstable connections. If a mirror cannot supply an eligible checksum-pinned artifact, its official source is tried. Set `mcv config set mirror official` (or `mcvx install --minecraft-source official`) to avoid mirrors.

A checksum mismatch means the downloaded bytes do not match the selected artifact. Resolve that mismatch rather than disabling verification. Forge, NeoForge and Quilt installer failures can be investigated using the generated `installer.log`. An installer process exiting successfully does not by itself prove that the required runtime files are present; the installer checks those before marking the output ready.

## Client authentication

Client authentication and game launch, including offline mode, are disabled until mcv has its own authorized Minecraft application and verified entitlement flow. Local account records do not grant game access. Preparing the client runtime and downloading pack files does not require starting an OAuth session.

## Server does not start

- Accept the Minecraft EULA before running a server.
- Verify that the recorded Java executable is suitable for the selected Minecraft version. Use `mcv java list` or `mcv java install <major>` to manage runtimes.
- Use `mcvx run` in the installed directory. The command reads the launch description and refuses to guess when its recorded executable or argument files are missing.
- Review client-only mod warnings. Modrinth side classifications use manifest/registry metadata; CurseForge filename filtering is best-effort.
- The JVM's full log is available in the server's own logs directory. `--log-level debug` increases terminal output.

For client instance checks, run `mcv doctor` and `mcv verify` in the instance directory. A deployment export is a lightweight configuration bundle, not a replacement for backing up worlds or an entire server directory. Remote deployment requires an OpenSSH client with SFTP-mode SCP support and an SFTP-capable host. Review the transfer and startup status separately; a live process still needs to reach Minecraft's readiness message.

## Interrupted modpack upgrade

Do not remove the interrupted transaction's `.mcv-upgrade-*` directory or lock before investigating. Preserve its `recovery.toml` and backups; the recovery manifest lists original destination paths and expected checksums. Back up the current instance before recovering the files. Do not retry the upgrade until the instance and lock agree again.

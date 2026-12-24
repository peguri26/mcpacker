# Repository Guidelines

## Architecture

`mcv-cli` is one Rust package that installs `mcv` (local Minecraft instances) and `mcvx` (dedicated servers). Both support macOS and Linux. Keep the binary entry points thin.

- `src/commands/`: command orchestration, including the server lifecycle.
- `src/core/`: instance declarations, lockfiles, registry and global configuration.
- `src/mc/`: Minecraft versions, client loaders, mod resolution, pack planning and synchronization.
- `src/net/`: source policy, artifact transfer and integrity checks.
- `src/server_pack/`: shared pack parsers, server installers and recorded launch targets.

Share parsing, verification and source policy rather than duplicating them between the two commands. Preserve exact pinned versions, pack paths, side requirements and the distinction between a Minecraft version and a loader profile. See [docs/architecture.md](docs/architecture.md).

## Development

Use the Rust toolchain pinned in `rust-toolchain.toml` and retain `Cargo.lock`.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets --all-features -- -D warnings
cargo test --locked --all-targets
cargo build --locked --bins
cargo package --locked
```

Install into an isolated directory when testing packaging; one installation must provide both commands. Keep tests beside their implementation, use deterministic fixtures for failures and boundary cases, and run relevant end-to-end tests on supported platforms. Never test against users' actual instances, worlds, credentials or accounts without permission. Do not send live MCIM requests until required registration is complete. Only use authorized sources and independently trusted artifact checksums.

## Changes

Keep each change focused, follow surrounding module conventions, and add regression tests for repaired behavior. Use concise conventional commit subjects, have changes independently reviewed, and report the actual verification results before committing. Do not claim unsupported or untested functionality. Keep both READMEs and the command reference consistent with shipped behavior; preserve historical release notes.

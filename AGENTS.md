# Repository Guidelines

## Structure

`mcv-cli` is one Rust package with two executable entry points: `mcv` for local clients and `mcvx` for dedicated servers. Keep command entry points thin and share instance specifications, lockfiles, registry source policy, artifact verification and pack parsing. Dedicated-server installer and startup generation live under `src/server_pack/`. See `docs/architecture.md` and `CONTEXT.md`.

## Build, test and review

Use the pinned Rust toolchain and Cargo lockfile.

- `cargo fmt --all -- --check`
- `cargo clippy --locked --all-targets --all-features -- -D warnings`
- `cargo test --locked --all-targets`
- `cargo build --locked --bins`
- `cargo install --locked --path .`

Keep tests colocated with the behavior they cover. Test parser, validation, download, lock and installer changes with deterministic fixtures. For runtime verification, use isolated temporary instances and never actual user instances, credentials or accounts. Do not issue live MCIM requests until registration is complete.

Prefer focused modules, explicit types and standard Rust formatting. Keep the two language READMEs and command references synchronized with actual interfaces. Preserve historical release notes and use concise conventional commits. Review each change and record exact verification commands before landing it.

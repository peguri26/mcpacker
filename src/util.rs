use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use sha1::Digest;
use sha2::{Sha256, Sha512};

/// Print formatted informational message
pub fn info(msg: impl std::fmt::Display) {
    println!("info: {msg}");
}

/// Print formatted warning message
pub fn warn(msg: impl std::fmt::Display) {
    eprintln!("warning: {msg}");
}

/// Print formatted error message
pub fn error(msg: impl std::fmt::Display) {
    eprintln!("error: {msg}");
}

/// Calculate SHA-1 hex string in lowercase
pub fn sha1_hex(data: &[u8]) -> String {
    let mut ctx = sha1::Sha1::new();
    ctx.update(data);
    hex(&ctx.finalize())
}

pub fn sha1_file(path: &Path) -> Result<String> {
    let data = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    Ok(sha1_hex(&data))
}

/// Calculate SHA-256 hex string in lowercase
pub fn sha256_file(path: &Path) -> Result<String> {
    let data = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut ctx = Sha256::new();
    ctx.update(&data);
    Ok(hex(&ctx.finalize()))
}

/// Calculate SHA-512 hex string in lowercase
pub fn sha512_file(path: &Path) -> Result<String> {
    let data = std::fs::read(path).with_context(|| format!("failed to read {}", path.display()))?;
    let mut ctx = Sha512::new();
    ctx.update(&data);
    Ok(hex(&ctx.finalize()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Current platform: OS name in Mojang rules
pub fn mojang_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "osx",
        "linux" => "linux",
        "windows" => "windows",
        other => other,
    }
}

/// Current platform: OS name in newer Mojang rules (since 26.x)
pub fn mojang_os_new() -> &'static str {
    if std::env::consts::OS == "macos" {
        "macos"
    } else {
        std::env::consts::OS
    }
}

/// Architecture in Mojang rules
pub fn mojang_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    }
}

/// Generate offline random UUID v4 with hyphens
pub fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Join a path that came from remote metadata onto a directory mcv owns.
///
/// Absolute paths, Windows prefixes and any `..` component are refused: a modpack index,
/// CurseForge response or mirror payload must never write outside the target directory.
pub fn safe_join(base: &Path, rel: &str) -> Result<PathBuf> {
    let candidate = Path::new(rel);
    if candidate.is_absolute() {
        anyhow::bail!("refusing absolute path from remote metadata: {rel}");
    }
    let mut out = base.to_path_buf();
    for comp in candidate.components() {
        match comp {
            Component::Normal(c) => out.push(c),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                anyhow::bail!("refusing path that escapes the target directory: {rel}");
            }
        }
    }
    Ok(out)
}

/// Last path component of a remote-provided name, with anything path-like stripped.
/// Returns `None` for names that carry no usable file name (`""`, `..`, `/`).
pub fn safe_file_name(name: &str) -> Option<String> {
    let candidate = Path::new(name.trim_end_matches(['/', '\\']));
    if candidate.is_absolute() {
        return None;
    }
    let last = candidate.file_name()?.to_str()?.trim();
    if last.is_empty() || last == "." || last == ".." {
        return None;
    }
    Some(last.to_string())
}

/// First `n` characters of `s` when that is a char boundary (hashes are hex, but the input
/// reaches us from remote JSON and a bad value must not panic).
pub fn prefix(s: &str, n: usize) -> &str {
    s.get(..n).unwrap_or(s)
}

/// A hash usable as a path component: ASCII hex of at least `min_len` digits.
pub fn is_hex_hash(s: &str, min_len: usize) -> bool {
    s.len() >= min_len && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A player UUID derived from the name, exactly as Java's `UUID.nameUUIDFromBytes` does it.
///
/// Vanilla uses this for offline accounts (`"OfflinePlayer:" + name`), so a stable value is
/// what lets an offline player keep their inventory and position between launches. Minting a
/// random UUID each time files the world's `playerdata` under a new name on every start.
pub fn offline_uuid(name: &str) -> String {
    use md5::{Digest as _, Md5};

    let mut hasher = Md5::new();
    hasher.update(format!("OfflinePlayer:{name}").as_bytes());
    let mut bytes: [u8; 16] = hasher.finalize().into();
    bytes[6] = (bytes[6] & 0x0f) | 0x30; // version 3: name-based (MD5)
    bytes[8] = (bytes[8] & 0x3f) | 0x80; // IETF variant
    hex(&bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_uuid_matches_javas_name_uuid_from_bytes() {
        // uuid.nameUUIDFromBytes("OfflinePlayer:Steve".getBytes(UTF_8))
        assert_eq!(offline_uuid("Steve"), "5627dd98e6be3c21b8a8e92344183641");
        assert_eq!(offline_uuid("Tester"), "f3d28cb072253cb1baeb2dadd2be89ae");
        assert_eq!(offline_uuid("Tester"), offline_uuid("Tester"));
        assert_ne!(offline_uuid("Tester"), offline_uuid("Steve"));
        // Version 3 (name-based)
        assert_eq!(&offline_uuid("Steve")[12..13], "3");
    }
}

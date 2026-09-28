use std::path::Path;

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

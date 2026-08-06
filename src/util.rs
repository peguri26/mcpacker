use std::path::Path;

use anyhow::{Context, Result};

use sha1::Digest;
use sha2::{Digest as _, Sha256};

/// 计算文件 sha1（hex 小写）
pub fn sha1_hex(data: &[u8]) -> String {
    let mut ctx = sha1::Sha1::new();
    ctx.update(data);
    hex(&ctx.finalize())
}

pub fn sha1_file(path: &Path) -> Result<String> {
    let data = std::fs::read(path).with_context(|| format!("读取 {}", path.display()))?;
    Ok(sha1_hex(&data))
}

/// 计算文件 sha256（hex 小写）
pub fn sha256_file(path: &Path) -> Result<String> {
    let data = std::fs::read(path).with_context(|| format!("读取 {}", path.display()))?;
    let mut ctx = Sha256::new();
    ctx.update(&data);
    Ok(hex(&ctx.finalize()))
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// 当前平台：Mojang 规则中的 os.name 值
pub fn mojang_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "osx",
        "linux" => "linux",
        "windows" => "windows",
        other => other,
    }
}

/// 当前平台：新版规则使用的 os.name 值（26.x 起用新名）
pub fn mojang_os_new() -> &'static str {
    match std::env::consts::OS {
        "macos" => "macos",
        other => other,
    }
}

/// Mojang 规则中的 arch 值
pub fn mojang_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x86_64",
        "aarch64" => "arm64",
        "x86" => "x86",
        other => other,
    }
}

/// 生成离线 UUID（版本 4，带连字符）
pub fn uuid_v4() -> String {
    uuid::Uuid::new_v4().to_string()
}

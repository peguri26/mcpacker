use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// 实例目录内的 mcv.lock（机读，M1 最小化：只锁游戏版本）
#[derive(Serialize, Deserialize, Clone)]
pub struct Lock {
    pub version: u32,
    pub minecraft: MinecraftLock,
    /// M3 起填充（mod / 资源包 / 光影）
    #[serde(default)]
    pub mods: Vec<serde_json::Value>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct MinecraftLock {
    pub id: String,
    /// client jar 的 sha1
    pub sha1: String,
}

pub fn lock_file(dir: &Path) -> std::path::PathBuf {
    dir.join("mcv.lock")
}

impl Lock {
    pub fn new(id: &str, sha1: &str) -> Self {
        Lock {
            version: 1,
            minecraft: MinecraftLock {
                id: id.to_string(),
                sha1: sha1.to_string(),
            },
            mods: Vec::new(),
        }
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = lock_file(dir);
        if !path.exists() {
            bail!("未找到 {}（先运行 mcv lock）", path.display());
        }
        let text = fs::read_to_string(&path).context("读取 mcv.lock")?;
        let lock: Lock = toml::from_str(&text).context("解析 mcv.lock")?;
        Ok(lock)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        fs::write(lock_file(dir), text).context("写入 mcv.lock")?;
        Ok(())
    }
}

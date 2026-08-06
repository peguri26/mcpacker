use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// 实例目录内的 mcv.lock（机读：游戏版本 + mod 精确锁定）
#[derive(Serialize, Deserialize, Clone)]
pub struct Lock {
    pub version: u32,
    pub minecraft: MinecraftLock,
    #[serde(default)]
    pub mods: Vec<LockedMod>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct MinecraftLock {
    pub id: String,
    /// client jar 的 sha1
    pub sha1: String,
}

/// 一个锁定的 mod 文件（含传递依赖）
#[derive(Serialize, Deserialize, Clone)]
pub struct LockedMod {
    pub slug: String,
    pub project_id: String,
    pub version_id: String,
    pub name: String,
    pub filename: String,
    pub sha1: String,
    pub url: String,
    pub size: i64,
    /// 落位目录：mods / resourcepacks / shaderpacks
    pub path: String,
    /// 是否直接在 mcv.toml [dependencies] 声明（false = 传递依赖）
    #[serde(default)]
    pub declared: bool,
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

    /// 读取或新建（不存在时用默认空结构，save 时补齐 minecraft 字段）
    pub fn load_or_new(dir: &Path) -> Result<Self> {
        match Self::load(dir) {
            Ok(l) => Ok(l),
            Err(_) => Ok(Lock {
                version: 1,
                minecraft: MinecraftLock {
                    id: String::new(),
                    sha1: String::new(),
                },
                mods: Vec::new(),
            }),
        }
    }
}

use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Instance lockfile mcv.lock (machine-readable)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Lock {
    pub version: u32,
    pub minecraft: MinecraftLock,
    #[serde(default)]
    pub mods: Vec<LockedMod>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MinecraftLock {
    pub id: String,
    /// SHA-1 checksum of client jar
    pub sha1: String,
}

/// A locked mod entry (including transitive dependencies)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LockedMod {
    pub slug: String,
    pub project_id: String,
    pub version_id: String,
    pub name: String,
    pub filename: String,
    pub sha1: String,
    pub url: String,
    pub size: i64,
    /// Destination directory: mods / resourcepacks / shaderpacks
    pub path: String,
    /// Whether directly declared in mcv.toml [dependencies]
    #[serde(default)]
    pub declared: bool,
    /// Slugs of direct required dependencies
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    /// Environment compatibility: "both" | "client" | "server"
    #[serde(default = "default_both")]
    pub side: String,
}

fn default_both() -> String {
    "both".to_string()
}

pub fn lock_file(dir: &Path) -> std::path::PathBuf {
    dir.join("mcv.lock")
}

impl Lock {
    #[allow(dead_code)]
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
            bail!("{} not found (run 'mcv lock' first)", path.display());
        }
        let text = fs::read_to_string(&path).context("failed to read mcv.lock")?;
        let lock: Lock = toml::from_str(&text).context("failed to parse mcv.lock")?;
        Ok(lock)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        fs::write(lock_file(dir), text).context("failed to write mcv.lock")?;
        Ok(())
    }

    /// Update Minecraft version ID and client jar SHA-1 without discarding existing mods
    pub fn update_minecraft(&mut self, id: &str, sha1: &str) {
        self.minecraft.id = id.to_string();
        self.minecraft.sha1 = sha1.to_string();
    }

    /// Load the lock, or start an empty one when the file does not exist yet.
    ///
    /// A lock that exists but cannot be read or parsed is an error: treating it as "no lock
    /// yet" let the next `add`/`update`/`lock` overwrite it, losing entries that exist only
    /// in the lockfile (local files, `--no-save` adds, modpack installs).
    pub fn load_or_new(dir: &Path) -> Result<Self> {
        if !lock_file(dir).exists() {
            return Ok(Lock {
                version: 1,
                minecraft: MinecraftLock {
                    id: String::new(),
                    sha1: String::new(),
                },
                mods: Vec::new(),
            });
        }
        Self::load(dir)
    }
}

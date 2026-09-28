use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::paths;

#[derive(Serialize, Deserialize, Default)]
pub struct InstanceRegistry {
    #[serde(default)]
    pub paths: BTreeSet<String>,
}

impl InstanceRegistry {
    pub fn load() -> Self {
        let path = paths::instances_file();
        if !path.exists() {
            return Self::default();
        }
        let text = fs::read_to_string(&path).unwrap_or_default();
        toml::from_str(&text).unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = paths::instances_file();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        let text = toml::to_string_pretty(self)?;
        fs::write(path, text)?;
        Ok(())
    }

    /// Register an instance directory and prune non-existent ones
    pub fn register(&mut self, dir: &Path) {
        if let Ok(canon) = dir.canonicalize() {
            self.paths.insert(canon.to_string_lossy().to_string());
        } else {
            self.paths.insert(dir.to_string_lossy().to_string());
        }
        self.prune_stale();
    }

    /// Prune paths that no longer exist or lack mcv.toml
    pub fn prune_stale(&mut self) {
        self.paths.retain(|p| {
            let path = PathBuf::from(p);
            path.is_dir() && path.join("mcv.toml").is_file()
        });
    }

    /// Get list of all valid active instance directories
    pub fn active_dirs(&mut self) -> Vec<PathBuf> {
        self.prune_stale();
        let _ = self.save();
        self.paths.iter().map(PathBuf::from).collect()
    }
}

pub fn track_instance(dir: &Path) {
    let mut reg = InstanceRegistry::load();
    reg.register(dir);
    let _ = reg.save();
}

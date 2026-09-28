use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use super::paths;

#[derive(Serialize, Deserialize, Default)]
pub struct InstanceRegistry {
    #[serde(default)]
    pub paths: BTreeSet<String>,
}

impl InstanceRegistry {
    /// Read the registry. A missing file is an empty registry; a file that exists but cannot
    /// be read or parsed is an error, so callers never save an empty registry over one whose
    /// contents (every registered instance) they failed to understand.
    pub fn load() -> Result<Self> {
        let path = paths::instances_file();
        if !path.exists() {
            return Ok(Self::default());
        }
        let text = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let reg: Self = toml::from_str(&text).with_context(|| {
            format!(
                "failed to parse {} (leaving it untouched; fix or remove it)",
                path.display()
            )
        })?;
        Ok(reg)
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

    /// Get list of all valid active instance directories, persisting only real changes
    pub fn active_dirs(&mut self) -> Vec<PathBuf> {
        let before = self.paths.len();
        self.prune_stale();
        if self.paths.len() != before
            && let Err(e) = self.save()
        {
            crate::util::warn(format!("failed to update the instance registry: {e:#}"));
        }
        self.paths.iter().map(PathBuf::from).collect()
    }
}

/// Best-effort registration: never let a broken registry turn into a silent overwrite.
pub fn track_instance(dir: &Path) {
    match InstanceRegistry::load() {
        Ok(mut reg) => {
            reg.register(dir);
            let _ = reg.save();
        }
        Err(e) => crate::util::warn(format!("not registering instance: {e:#}")),
    }
}

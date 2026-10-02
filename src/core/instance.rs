use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Instance declaration file mcv.toml
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct Instance {
    pub instance: InstanceSection,
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub launch: LaunchSection,
    /// Modpack origin information (used by mcv update --target modpack)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modpack: Option<ModpackSection>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct ModpackSection {
    pub source: String,
    pub name: String,
    pub version: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct InstanceSection {
    pub name: String,
    pub minecraft: String,
    pub loader: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_version: Option<String>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct LaunchSection {
    #[serde(default = "default_memory")]
    pub memory: String,
    #[serde(default)]
    pub jvm_args: Vec<String>,
    #[serde(default)]
    pub game_args: Vec<String>,
}

fn default_memory() -> String {
    "2G".to_string()
}

impl Default for LaunchSection {
    fn default() -> Self {
        LaunchSection {
            memory: default_memory(),
            jvm_args: Vec::new(),
            game_args: Vec::new(),
        }
    }
}

pub fn instance_file(dir: &Path) -> std::path::PathBuf {
    dir.join("mcv.toml")
}

impl Instance {
    /// Load mcv.toml from instance directory
    pub fn load(dir: &Path) -> Result<Self> {
        let path = instance_file(dir);
        if !path.exists() {
            bail!(
                "{} not found (current directory is not an mcv instance, run 'mcv init' first)",
                path.display()
            );
        }
        let text = fs::read_to_string(&path).context("failed to read mcv.toml")?;
        let inst: Instance = toml::from_str(&text).context("failed to parse mcv.toml")?;
        Ok(inst)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        fs::write(instance_file(dir), text).context("failed to write mcv.toml")?;
        crate::core::registry::track_instance(dir);
        Ok(())
    }

    pub fn new(name: String, minecraft: String, loader: String) -> Self {
        Instance {
            instance: InstanceSection {
                name,
                minecraft,
                loader,
                loader_version: None,
            },
            dependencies: BTreeMap::new(),
            launch: LaunchSection::default(),
            modpack: None,
        }
    }
}

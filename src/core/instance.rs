use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};

/// 实例目录内的 mcv.toml
#[derive(Serialize, Deserialize, Clone)]
pub struct Instance {
    pub instance: InstanceSection,
    #[serde(default)]
    pub dependencies: BTreeMap<String, String>,
    #[serde(default)]
    pub launch: LaunchSection,
    /// 整合包来源信息（mcv update --target modpack 用）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modpack: Option<ModpackSection>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct ModpackSection {
    pub source: String,
    pub name: String,
    pub version: String,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct InstanceSection {
    pub name: String,
    pub minecraft: String,
    pub loader: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub loader_version: Option<String>,
}

#[derive(Serialize, Deserialize, Clone)]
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
    /// 从实例目录读取 mcv.toml；不存在时报错并提示 init
    pub fn load(dir: &Path) -> Result<Self> {
        let path = instance_file(dir);
        if !path.exists() {
            bail!(
                "未找到 {}（当前目录不是 mcv 实例，先运行 mcv init）",
                path.display()
            );
        }
        let text = fs::read_to_string(&path).context("读取 mcv.toml")?;
        let inst: Instance = toml::from_str(&text).context("解析 mcv.toml")?;
        Ok(inst)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        fs::write(instance_file(dir), text).context("写入 mcv.toml")?;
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

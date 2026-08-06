use std::fs;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::paths;

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default)]
    pub curseforge_key: String,
    #[serde(default = "default_mirror")]
    pub mirror: String,
    #[serde(default)]
    pub proxy: Vec<String>,
    #[serde(default)]
    pub proxy_url: String,
    #[serde(default = "default_concurrency")]
    pub concurrency: usize,
}

fn default_mirror() -> String {
    "official".to_string()
}

fn default_concurrency() -> usize {
    16
}

impl Default for Config {
    fn default() -> Self {
        Config {
            curseforge_key: String::new(),
            mirror: default_mirror(),
            proxy: Vec::new(),
            proxy_url: String::new(),
            concurrency: default_concurrency(),
        }
    }
}

impl Config {
    pub fn load() -> Result<Self> {
        let path = paths::config_file();
        if !path.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(&path).context("读取 config.toml")?;
        let cfg: Config = toml::from_str(&text).context("解析 config.toml")?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = paths::config_file();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)?;
        fs::write(&path, text).context("写入 config.toml")?;
        Ok(())
    }

    /// 设置单个配置项，返回旧的字符串值
    pub fn set_str(&mut self, key: &str, value: &str) -> Result<String> {
        let old = match key {
            "curseforge-key" => std::mem::replace(&mut self.curseforge_key, value.to_string()),
            "mirror" => {
                if value != "official" && value != "bmclapi" {
                    bail!("mirror 只能是 official 或 bmclapi");
                }
                std::mem::replace(&mut self.mirror, value.to_string())
            }
            "concurrency" => {
                let n: usize = value.parse().context("concurrency 必须是数字")?;
                if n == 0 {
                    bail!("concurrency 必须大于 0");
                }
                let old = self.concurrency.to_string();
                self.concurrency = n;
                old
            }
            "proxy" => {
                let list: Vec<String> = value
                    .split(',')
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty())
                    .collect();
                let old = self.proxy.join(",");
                self.proxy = list;
                old
            }
            "proxy-url" => std::mem::replace(&mut self.proxy_url, value.to_string()),
            _ => bail!(
                "未知配置项: {key}（可用: curseforge-key / mirror / proxy / proxy-url / concurrency）"
            ),
        };
        self.save()?;
        Ok(old)
    }

    pub fn get_str(&self, key: &str) -> Result<String> {
        let v = match key {
            "curseforge-key" => self.curseforge_key.clone(),
            "mirror" => self.mirror.clone(),
            "proxy" => self.proxy.join(","),
            "proxy-url" => self.proxy_url.clone(),
            "concurrency" => self.concurrency.to_string(),
            _ => bail!(
                "未知配置项: {key}（可用: curseforge-key / mirror / proxy / proxy-url / concurrency）"
            ),
        };
        Ok(v)
    }
}

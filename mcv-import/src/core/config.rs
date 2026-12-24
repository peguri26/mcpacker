use std::fs;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use super::paths;

#[derive(Serialize, Deserialize, Clone)]
pub struct Config {
    #[serde(default = "default_log_level")]
    pub log_level: String,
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

/// Console level for the game and server processes: everything at or above it is shown
fn default_log_level() -> String {
    "info".to_string()
}

fn default_concurrency() -> usize {
    16
}

impl Default for Config {
    fn default() -> Self {
        Config {
            log_level: default_log_level(),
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
        let text = fs::read_to_string(&path).context("failed to read config.toml")?;
        let cfg: Config = toml::from_str(&text).context("failed to parse config.toml")?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = paths::config_file();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)?;
        fs::write(&path, text).context("failed to write config.toml")?;
        // Holds the CurseForge API key: keep it owner-only, like auth.json
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
        }
        Ok(())
    }

    /// Set a single config key, returning previous value
    pub fn set_str(&mut self, key: &str, value: &str) -> Result<String> {
        let old = match key {
            "curseforge-key" => std::mem::replace(&mut self.curseforge_key, value.to_string()),
            "mirror" => {
                if value != "official" && value != "bmclapi" {
                    bail!("mirror must be either 'official' or 'bmclapi'");
                }
                std::mem::replace(&mut self.mirror, value.to_string())
            }
            "concurrency" => {
                let n: usize = value
                    .parse()
                    .context("concurrency must be a positive integer")?;
                if n == 0 {
                    bail!("concurrency must be greater than 0");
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
            "log-level" => {
                if crate::logfilter::Level::parse(value).is_none() {
                    bail!(
                        "log-level must be one of: {}",
                        crate::logfilter::Level::NAMES
                    );
                }
                std::mem::replace(&mut self.log_level, value.to_ascii_lowercase())
            }
            _ => bail!(
                "unknown config key: {key} (valid keys: curseforge-key / mirror / proxy / proxy-url / concurrency / log-level)"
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
            "log-level" => self.log_level.clone(),
            "concurrency" => self.concurrency.to_string(),
            _ => bail!(
                "unknown config key: {key} (valid keys: curseforge-key / mirror / proxy / proxy-url / concurrency / log-level)"
            ),
        };
        Ok(v)
    }
}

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
    /// Own Microsoft Entra Application (client) ID for the public launcher.
    #[serde(default)]
    pub microsoft_client_id: String,
    #[serde(default = "default_source")]
    pub curseforge_source: String,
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
    "auto".to_string()
}

fn default_source() -> String {
    "auto".to_string()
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
            microsoft_client_id: String::new(),
            curseforge_source: default_source(),
            mirror: default_mirror(),
            proxy: Vec::new(),
            proxy_url: String::new(),
            concurrency: default_concurrency(),
        }
    }
}

/// Azure/Entra public application IDs use hyphenated UUIDs, not Xbox Title IDs.
/// Empty means no application is configured; a syntactically valid ID does not prove approval.
pub fn parse_microsoft_client_id(value: &str) -> Result<Option<String>> {
    let value = value.trim();
    if value.is_empty() {
        return Ok(None);
    }
    let id = uuid::Uuid::parse_str(value).map_err(|_| {
        anyhow::anyhow!("Microsoft client ID must be your own Entra application UUID")
    })?;
    let canonical = id.to_string();
    if id.is_nil() || !canonical.eq_ignore_ascii_case(value) {
        bail!("Microsoft client ID must be your own non-nil Entra application UUID");
    }
    Ok(Some(canonical))
}

impl Config {
    /// An explicitly supplied environment variable takes precedence, including an empty value.
    /// Reject invalid values without echoing the input or falling back to another app.
    pub fn effective_microsoft_client_id(&self) -> Result<Option<String>> {
        self.microsoft_client_id_with_env(std::env::var("MCV_MICROSOFT_CLIENT_ID"))
    }

    fn microsoft_client_id_with_env(
        &self,
        value: std::result::Result<String, std::env::VarError>,
    ) -> Result<Option<String>> {
        match value {
            Ok(value) => parse_microsoft_client_id(&value),
            Err(std::env::VarError::NotPresent) => {
                parse_microsoft_client_id(&self.microsoft_client_id)
            }
            Err(std::env::VarError::NotUnicode(_)) => {
                bail!("MCV_MICROSOFT_CLIENT_ID must contain a valid Entra application UUID")
            }
        }
    }

    pub fn load() -> Result<Self> {
        let path = paths::config_file();
        if !path.exists() {
            return Ok(Config::default());
        }
        let text = fs::read_to_string(&path).context("failed to read config.toml")?;
        let cfg: Config =
            toml::from_str(&text).map_err(|_| anyhow::anyhow!("failed to parse config.toml"))?;
        Ok(cfg)
    }

    pub fn save(&self) -> Result<()> {
        let path = paths::config_file();
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let text = toml::to_string_pretty(self)?;
        use std::io::Write;
        let mut tmp = tempfile::NamedTempFile::new_in(
            path.parent().context("config has no parent directory")?,
        )?;
        tmp.write_all(text.as_bytes())?;
        tmp.as_file().sync_all()?;
        tmp.persist(&path)
            .map_err(|_| anyhow::anyhow!("failed to save config.toml"))?;
        Ok(())
    }

    /// Set a single config key, returning previous value
    pub fn set_str(&mut self, key: &str, value: &str) -> Result<String> {
        let old = match key {
            "curseforge-key" => {
                if !value.is_empty() {
                    crate::server_pack::sources::key_header(Some(value.to_owned()))?;
                }
                let old = std::mem::replace(&mut self.curseforge_key, value.to_string());
                if old.is_empty() {
                    String::new()
                } else {
                    "<set>".to_string()
                }
            }
            "microsoft-client-id" => {
                let id = parse_microsoft_client_id(value)?.unwrap_or_default();
                let old = parse_microsoft_client_id(&self.microsoft_client_id)
                    .map(Option::unwrap_or_default)
                    .unwrap_or_else(|_| "<invalid>".to_owned());
                self.microsoft_client_id = id;
                old
            }
            "curseforge-source" => {
                if !matches!(value, "auto" | "official" | "mcim") {
                    bail!("curseforge-source must be auto, official, or mcim");
                }
                std::mem::replace(&mut self.curseforge_source, value.to_owned())
            }
            "mirror" => {
                if !matches!(value, "auto" | "official" | "bmclapi" | "lightspeed") {
                    bail!("mirror must be auto, official, bmclapi, or lightspeed");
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
                "unknown config key: {key} (valid keys: curseforge-key / microsoft-client-id / curseforge-source / mirror / proxy / proxy-url / concurrency / log-level)"
            ),
        };
        self.save()?;
        Ok(old)
    }

    pub fn get_str(&self, key: &str) -> Result<String> {
        let v = match key {
            "curseforge-key" => {
                if self.curseforge_key.is_empty() {
                    String::new()
                } else {
                    "<set>".to_owned()
                }
            }
            "microsoft-client-id" => {
                parse_microsoft_client_id(&self.microsoft_client_id)?.unwrap_or_default()
            }
            "curseforge-source" => self.curseforge_source.clone(),
            "mirror" => self.mirror.clone(),
            "proxy" => self.proxy.join(","),
            "proxy-url" => self.proxy_url.clone(),
            "log-level" => self.log_level.clone(),
            "concurrency" => self.concurrency.to_string(),
            _ => bail!(
                "unknown config key: {key} (valid keys: curseforge-key / microsoft-client-id / curseforge-source / mirror / proxy / proxy-url / concurrency / log-level)"
            ),
        };
        Ok(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_config_has_no_microsoft_application() {
        let config: Config = toml::from_str("concurrency = 4").unwrap();
        assert!(config.microsoft_client_id.is_empty());
    }

    #[test]
    fn application_id_validation_never_uses_a_title_id() {
        const UUID: &str = "12345678-1234-4234-8234-123456789abc";
        assert_eq!(
            parse_microsoft_client_id(UUID).unwrap().as_deref(),
            Some(UUID)
        );
        assert_eq!(
            parse_microsoft_client_id(&UUID.to_ascii_uppercase())
                .unwrap()
                .as_deref(),
            Some(UUID)
        );
        assert_eq!(parse_microsoft_client_id("").unwrap(), None);
        for invalid in [
            "0123456789abcdef",
            "00000000-0000-0000-0000-000000000000",
            "not-a-client-id",
            "12345678123442348234123456789abc",
        ] {
            let error = parse_microsoft_client_id(invalid).unwrap_err().to_string();
            assert!(!error.contains(invalid));
        }
    }

    #[test]
    fn environment_id_overrides_config_and_never_falls_back_on_invalid_input() {
        const CONFIG_ID: &str = "12345678-1234-4234-8234-123456789abc";
        const ENV_ID: &str = "12345678-1234-4234-8234-123456789abd";
        let config = Config {
            microsoft_client_id: CONFIG_ID.to_owned(),
            ..Config::default()
        };
        assert_eq!(
            config
                .microsoft_client_id_with_env(Err(std::env::VarError::NotPresent))
                .unwrap()
                .as_deref(),
            Some(CONFIG_ID)
        );
        assert_eq!(
            config
                .microsoft_client_id_with_env(Ok(ENV_ID.to_owned()))
                .unwrap()
                .as_deref(),
            Some(ENV_ID)
        );
        assert_eq!(
            config
                .microsoft_client_id_with_env(Ok(String::new()))
                .unwrap(),
            None
        );
        assert!(
            config
                .microsoft_client_id_with_env(Ok("not-an-app-id".to_owned()))
                .is_err()
        );
    }
}

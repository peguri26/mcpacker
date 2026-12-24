use anyhow::{Context, Result, bail};
use chrono::{DateTime, Utc};
use clap::ValueEnum;
use reqwest::Url;
use serde::{Deserialize, Serialize};

pub const USER_AGENT: &str = concat!("mcv/", env!("CARGO_PKG_VERSION"));
pub const CURSEFORGE_API: &str = "https://api.curseforge.com/v1";
pub const MCIM_API: &str = "https://mod.mcimirror.top/curseforge/v1";
pub const MCIM_REGISTRY: &str = "https://github.com/mcmod-info-mirror/mcim-rust-api/issues/12";
const MCIM_REGISTERED: bool = false;

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum CurseForgeSource {
    #[default]
    Auto,
    Mcim,
    Official,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CurseForgeProvider {
    Mcim,
    Official,
}

impl CurseForgeSource {
    pub fn from_config(cfg: &crate::core::config::Config) -> Self {
        match cfg.curseforge_source.as_str() {
            "mcim" => Self::Mcim,
            "official" => Self::Official,
            _ => Self::Auto,
        }
    }

    pub fn resolve(self, has_key: bool) -> CurseForgeProvider {
        match self {
            Self::Official => CurseForgeProvider::Official,
            Self::Mcim => CurseForgeProvider::Mcim,
            Self::Auto if has_key => CurseForgeProvider::Official,
            Self::Auto => CurseForgeProvider::Mcim,
        }
    }
}

impl CurseForgeProvider {
    pub fn label(self) -> &'static str {
        match self {
            Self::Mcim => "MCIM",
            Self::Official => "CurseForge official",
        }
    }

    pub fn ensure_registered(self) -> Result<()> {
        if self == Self::Mcim && !MCIM_REGISTERED {
            bail!(
                "MCIM integration is awaiting required launcher registration at {MCIM_REGISTRY}. No MCIM request was sent. Until registration is completed, configure CURSEFORGE_API_KEY and use --curseforge-source official."
            );
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum DownloadOrigin {
    Modrinth,
    CurseForgeOfficial,
    Mcim,
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
pub enum MinecraftSource {
    #[default]
    Auto,
    Official,
    Bmclapi,
    Lightspeed,
}

impl MinecraftSource {
    pub fn from_config(cfg: &crate::core::config::Config) -> Self {
        match cfg.mirror.as_str() {
            "official" => Self::Official,
            "bmclapi" => Self::Bmclapi,
            "lightspeed" => Self::Lightspeed,
            _ => Self::Auto,
        }
    }

    pub fn loader_mirrors(self) -> &'static [(&'static str, &'static str)] {
        crate::net::provider::loader_mirrors(self)
    }
}

pub(crate) fn key_from_config(cfg: &crate::core::config::Config) -> Option<String> {
    select_key(
        std::env::var("CURSEFORGE_API_KEY").ok(),
        &cfg.curseforge_key,
    )
}

fn select_key(env: Option<String>, stored: &str) -> Option<String> {
    env.filter(|v| !v.trim().is_empty())
        .or_else(|| (!stored.trim().is_empty()).then(|| stored.to_owned()))
}

pub(crate) fn key_header(value: Option<String>) -> Result<reqwest::header::HeaderValue> {
    let value = value.ok_or_else(|| anyhow::anyhow!(
        "CurseForge manifest downloads require an authorized CURSEFORGE_API_KEY (or mcv config curseforge-key)"
    ))?;
    let mut header = reqwest::header::HeaderValue::from_str(&value)
        .map_err(|_| anyhow::anyhow!("Invalid CurseForge API key header value"))?;
    header.set_sensitive(true);
    Ok(header)
}

pub fn has_api_key() -> bool {
    std::env::var("CURSEFORGE_API_KEY").is_ok_and(|v| !v.trim().is_empty())
        || crate::core::config::Config::load()
            .ok()
            .is_some_and(|cfg| key_from_config(&cfg).is_some())
}

pub fn read_api_key() -> Result<reqwest::header::HeaderValue> {
    let value = match std::env::var("CURSEFORGE_API_KEY")
        .ok()
        .filter(|v| !v.trim().is_empty())
    {
        Some(value) => Some(value),
        None => key_from_config(&crate::core::config::Config::load()?),
    };
    key_header(value)
}

pub(crate) fn cached_time(value: Option<&str>, now: DateTime<Utc>) -> Result<DateTime<Utc>> {
    let value = value.context("MCIM cache timestamp is missing")?;
    let stamp = DateTime::parse_from_rfc3339(value)
        .context("Invalid MCIM cache timestamp")?
        .with_timezone(&Utc);
    if stamp > now + chrono::Duration::minutes(5) {
        bail!("MCIM cache timestamp is in the future");
    }
    Ok(stamp)
}

pub(crate) struct DistributionPermission<'a> {
    pub id: u32,
    pub game_id: u32,
    pub is_available: Option<bool>,
    pub allow_mod_distribution: Option<bool>,
    pub checked_at: Option<&'a str>,
    pub sync_at: Option<&'a str>,
}

pub(crate) fn validate_mcim_project(
    project_id: u32,
    project: DistributionPermission<'_>,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>> {
    if project.id != project_id
        || project.game_id != 432
        || project.is_available != Some(true)
        || project.allow_mod_distribution != Some(true)
    {
        bail!(
            "MCIM project {} does not affirmatively permit available third-party Minecraft distribution; use an authorized source",
            project_id
        );
    }
    let stamp = cached_time(project.checked_at.or(project.sync_at), now)?;
    if now - stamp > chrono::Duration::days(7) {
        bail!(
            "MCIM project {} distribution metadata is older than 7 days; use the official CurseForge API to confirm",
            project_id
        );
    }
    Ok(stamp)
}

pub(crate) fn mcim_download_url(url: &str, file_id: u32, filename: &str) -> Result<String> {
    let mut parsed = Url::parse(url).context("Invalid MCIM upstream download URL")?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("MCIM requires an unsigned public HTTPS CDN URL");
    }
    let segments: Vec<_> = parsed
        .path_segments()
        .context("Invalid MCIM CDN path")?
        .collect();
    if segments.len() != 4
        || segments[0] != "files"
        || segments[1].parse::<u32>().ok() != Some(file_id / 1000)
        || segments[2].parse::<u32>().ok() != Some(file_id % 1000)
        || urlencoding::decode(segments[3]).ok().as_deref() != Some(filename)
    {
        bail!("MCIM upstream URL does not match the manifest file ID and filename");
    }
    match parsed.host_str() {
        Some("edge.forgecdn.net") => {
            parsed
                .set_host(Some("mod.mcimirror.top"))
                .map_err(|_| anyhow::anyhow!("Invalid MCIM mirror URL"))?;
        }
        Some("mediafilez.forgecdn.net") => {}
        _ => bail!("MCIM upstream file is not on a documented CurseForge CDN"),
    }
    Ok(parsed.to_string())
}

#[cfg(test)]
mod tests {
    use super::{CurseForgeProvider, CurseForgeSource};

    #[test]
    fn environment_key_takes_priority_and_header_is_sensitive() {
        assert_eq!(
            super::select_key(Some("env".into()), "stored").as_deref(),
            Some("env")
        );
        assert_eq!(
            super::select_key(Some(" ".into()), "stored").as_deref(),
            Some("stored")
        );
        assert!(super::select_key(None, "").is_none());
        assert!(
            super::key_header(Some("fixture-secret".into()))
                .unwrap()
                .is_sensitive()
        );
        assert!(super::key_header(Some("bad\nheader".into())).is_err());
    }

    #[test]
    fn mcim_is_default_without_key_and_official_is_selected_with_key() {
        assert_eq!(
            CurseForgeSource::default().resolve(false),
            CurseForgeProvider::Mcim
        );
        assert_eq!(
            CurseForgeSource::default().resolve(true),
            CurseForgeProvider::Official
        );
        assert_eq!(
            CurseForgeSource::Mcim.resolve(true),
            CurseForgeProvider::Mcim
        );
        assert_eq!(
            CurseForgeSource::Official.resolve(false),
            CurseForgeProvider::Official
        );
    }
}

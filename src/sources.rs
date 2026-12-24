use anyhow::{Result, bail};
use clap::ValueEnum;
use serde::{Deserialize, Serialize};

pub const USER_AGENT: &str = concat!("mcpacker/", env!("CARGO_PKG_VERSION"));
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
    pub fn loader_mirrors(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::Auto | Self::Bmclapi => &[("BMCLAPI", "https://bmclapi2.bangbang93.com")],
            Self::Lightspeed => &[
                ("MC Lightspeed main", "https://bsmirror.hkmc.online"),
                ("MC Lightspeed EO", "https://mirror.hkmc.online"),
            ],
            Self::Official => &[],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{CurseForgeProvider, CurseForgeSource};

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

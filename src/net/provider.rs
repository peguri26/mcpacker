use crate::core::config::Config;

/// 下载源：把官方 URL 重写为镜像 URL
pub trait DownloadProvider: Send + Sync {
    fn rewrite(&self, url: &str) -> String;
}

pub struct Official;

impl DownloadProvider for Official {
    fn rewrite(&self, url: &str) -> String {
        url.to_string()
    }
}

/// BMCLAPI 国内镜像。映射表照抄 HMCL：换域名前缀，路径不变。
pub struct Bmclapi;

impl DownloadProvider for Bmclapi {
    fn rewrite(&self, url: &str) -> String {
        const MAP: &[(&str, &str)] = &[
            (
                "https://piston-meta.mojang.com",
                "https://bmclapi2.bangbang93.com",
            ),
            (
                "https://piston-data.mojang.com",
                "https://bmclapi2.bangbang93.com",
            ),
            // ≤1.8.9 still points client jars and asset indexes at these two hosts; BMCLAPI
            // serves both under its root prefix (documented mapping, path preserved).
            (
                "https://launcher.mojang.com",
                "https://bmclapi2.bangbang93.com",
            ),
            (
                "https://launchermeta.mojang.com",
                "https://bmclapi2.bangbang93.com",
            ),
            (
                "https://libraries.minecraft.net",
                "https://bmclapi2.bangbang93.com/libraries",
            ),
            (
                "https://resources.download.minecraft.net",
                "https://bmclapi2.bangbang93.com/assets",
            ),
            (
                "https://maven.neoforged.net/releases/",
                "https://bmclapi2.bangbang93.com/maven/",
            ),
            (
                "https://meta.fabricmc.net",
                "https://bmclapi2.bangbang93.com/fabric-meta",
            ),
            (
                "https://maven.fabricmc.net",
                "https://bmclapi2.bangbang93.com/maven",
            ),
        ];
        for (from, to) in MAP {
            if let Some(rest) = url.strip_prefix(from) {
                return format!("{to}{rest}");
            }
        }
        url.to_string()
    }
}

pub fn provider_for(cfg: &Config) -> Box<dyn DownloadProvider> {
    match cfg.mirror.as_str() {
        "bmclapi" => Box::new(Bmclapi),
        _ => Box::new(Official),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bmclapi() -> Bmclapi {
        Bmclapi
    }

    #[test]
    fn meta_rewritten() {
        assert_eq!(
            bmclapi().rewrite("https://piston-meta.mojang.com/mc/game/version_manifest_v2.json"),
            "https://bmclapi2.bangbang93.com/mc/game/version_manifest_v2.json"
        );
    }

    /// 1.8.9 and older point at these two hosts, which the mirror serves under its root
    #[test]
    fn legacy_launcher_hosts_rewritten() {
        let p = Bmclapi;
        assert_eq!(
            p.rewrite("https://launcher.mojang.com/v1/objects/abc/client.jar"),
            "https://bmclapi2.bangbang93.com/v1/objects/abc/client.jar"
        );
        assert_eq!(
            p.rewrite("https://launchermeta.mojang.com/v1/packages/abc/1.8.json"),
            "https://bmclapi2.bangbang93.com/v1/packages/abc/1.8.json"
        );
    }

    #[test]
    fn libraries_rewritten() {
        assert_eq!(
            bmclapi()
                .rewrite("https://libraries.minecraft.net/org/lwjgl/lwjgl/3.4.1/lwjgl-3.4.1.jar"),
            "https://bmclapi2.bangbang93.com/libraries/org/lwjgl/lwjgl/3.4.1/lwjgl-3.4.1.jar"
        );
    }

    #[test]
    fn unknown_unchanged() {
        assert_eq!(
            bmclapi().rewrite("https://example.com/x.jar"),
            "https://example.com/x.jar"
        );
    }
}

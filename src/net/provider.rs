use crate::core::config::Config;
use crate::server_pack::sources::MinecraftSource;
use reqwest::Url;

pub trait DownloadProvider: Send + Sync {
    fn targets(&self, url: &str, expected_hash: Option<&str>) -> Vec<String>;
}

struct LoaderProvider(MinecraftSource);

pub fn loader_mirrors(source: MinecraftSource) -> &'static [(&'static str, &'static str)] {
    match source {
        MinecraftSource::Auto | MinecraftSource::Bmclapi => {
            &[("BMCLAPI", "https://bmclapi2.bangbang93.com")]
        }
        MinecraftSource::Lightspeed => &[
            ("MC Lightspeed main", "https://bsmirror.hkmc.online"),
            ("MC Lightspeed EO", "https://mirror.hkmc.online"),
        ],
        MinecraftSource::Official => &[],
    }
}

fn loader_artifact_path(url: &str) -> Option<String> {
    let url = Url::parse(url).ok()?;
    if url.scheme() != "https"
        || url.port_or_known_default() != Some(443)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.path();
    let namespace = match url.host_str()? {
        "maven.minecraftforge.net" => "/net/minecraftforge/forge/",
        "maven.neoforged.net" => "/releases/net/neoforged/neoforge/",
        _ => return None,
    };
    let rem = path.strip_prefix(namespace)?;
    let (version, jar) = rem.split_once('/')?;
    if version.is_empty()
        || !version
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_' | b'+'))
    {
        return None;
    }
    let artifact = if namespace.contains("neoforged") {
        "neoforge"
    } else {
        "forge"
    };
    if jar != format!("{artifact}-{version}-installer.jar") {
        return None;
    }
    Some(format!(
        "/maven{}",
        path.strip_prefix("/releases").unwrap_or(path)
    ))
}

impl DownloadProvider for LoaderProvider {
    fn targets(&self, url: &str, expected_hash: Option<&str>) -> Vec<String> {
        let mut result = Vec::new();
        if expected_hash.is_some_and(|hash| {
            matches!(hash.len(), 40 | 64 | 128) && hash.bytes().all(|b| b.is_ascii_hexdigit())
        }) && let Some(path) = loader_artifact_path(url)
        {
            result.extend(
                loader_mirrors(self.0)
                    .iter()
                    .map(|(_, base)| format!("{base}{path}")),
            );
        }
        result.push(url.to_owned());
        result
    }
}

pub fn provider_for(cfg: &Config) -> Box<dyn DownloadProvider> {
    Box::new(LoaderProvider(MinecraftSource::from_config(cfg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_only_exact_checksum_pinned_loader_installers() {
        let p = LoaderProvider(MinecraftSource::Auto);
        let forge = "https://maven.minecraftforge.net/net/minecraftforge/forge/1.20.1-47.3.0/forge-1.20.1-47.3.0-installer.jar";
        let neo = "https://maven.neoforged.net/releases/net/neoforged/neoforge/21.1.181/neoforge-21.1.181-installer.jar";
        let hash = "a".repeat(40);
        assert_eq!(
            p.targets(forge, Some(&hash))[0],
            "https://bmclapi2.bangbang93.com/maven/net/minecraftforge/forge/1.20.1-47.3.0/forge-1.20.1-47.3.0-installer.jar"
        );
        assert_eq!(p.targets(neo, Some(&hash)).len(), 2);
        assert_eq!(p.targets(forge, None), [forge]);
        for url in [
            "https://maven.minecraftforge.net.evil.invalid/net/minecraftforge/forge/x/forge-x-installer.jar",
            "https://piston-data.mojang.com/v1/objects/abc/client.jar",
            "https://edge.forgecdn.net/files/1/2/foo.jar",
            "https://maven.neoforged.net/releases/net/neoforged/neoforge/x/neoforge-x-universal.jar",
        ] {
            assert_eq!(p.targets(url, Some(&hash)), [url]);
        }
    }
}

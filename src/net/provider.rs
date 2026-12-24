use crate::core::config::Config;
use crate::server_pack::sources::MinecraftSource;
use reqwest::Url;

pub trait DownloadProvider: Send + Sync {
    fn targets(&self, url: &str, expected_hash: Option<&str>) -> Vec<String>;
}

struct MinecraftProvider(MinecraftSource);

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

fn official_https_url(url: &str) -> Option<Url> {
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
    if url.path().contains(['%', '\\']) {
        return None;
    }
    Some(url)
}

fn loader_artifact_path(url: &Url) -> Option<String> {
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

fn maven_token(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_' | b'+'))
}

/// Only published, independently redistributable libraries. Mojang's game JARs, game assets,
/// version JSON and non-redistributable libraries are left at the authorized official source.
/// BMCLAPI's published libraries/Fabric Maven routes use /maven, not /libraries.
fn library_artifact_path(url: &Url) -> Option<String> {
    let host = url.host_str()?;
    if !matches!(host, "libraries.minecraft.net" | "maven.fabricmc.net") {
        return None;
    }
    let segments: Vec<_> = url.path_segments()?.collect();
    if segments.len() < 4 || segments.iter().any(|part| !maven_token(part)) {
        return None;
    }
    let [group @ .., artifact, version, filename] = &segments[..] else {
        return None;
    };
    let group = group.join("/");
    let library_allowed = match (host, group.as_str(), *artifact) {
        // Official Fabric profiles list these published Apache/MIT/BSD/CC0 artifacts.
        (
            "maven.fabricmc.net",
            "net/fabricmc",
            "fabric-loader" | "intermediary" | "sponge-mixin",
        ) => true,
        (
            "maven.fabricmc.net" | "libraries.minecraft.net",
            "org/ow2/asm",
            "asm" | "asm-analysis" | "asm-commons" | "asm-tree" | "asm-util",
        ) => true,
        // Explicit public third-party library families in Mojang manifests.
        ("libraries.minecraft.net", "com/google/code/gson", "gson") => true,
        ("libraries.minecraft.net", "com/google/guava", "guava" | "failureaccess") => true,
        ("libraries.minecraft.net", "com/github/oshi", "oshi-core") => true,
        ("libraries.minecraft.net", "com/ibm/icu", "icu4j") => true,
        ("libraries.minecraft.net", "it/unimi/dsi", "fastutil") => true,
        ("libraries.minecraft.net", "org/joml", "joml") => true,
        ("libraries.minecraft.net", "org/lz4", "lz4-java") => true,
        ("libraries.minecraft.net", "org/slf4j", "slf4j-api") => true,
        ("libraries.minecraft.net", "net/java/dev/jna", "jna" | "jna-platform") => version
            .split('.')
            .next()
            .and_then(|major| major.parse::<u32>().ok())
            .is_some_and(|major| major >= 4),
        ("libraries.minecraft.net", "net/sf/jopt-simple", "jopt-simple") => true,
        ("libraries.minecraft.net", "commons-codec", "commons-codec") => true,
        ("libraries.minecraft.net", "commons-io", "commons-io") => true,
        ("libraries.minecraft.net", "commons-logging", "commons-logging") => true,
        (
            "libraries.minecraft.net",
            "org/apache/commons",
            "commons-compress" | "commons-lang3" | "commons-collections4" | "commons-text",
        ) => true,
        (
            "libraries.minecraft.net",
            "org/apache/logging/log4j",
            "log4j-api" | "log4j-core" | "log4j-slf4j2-impl" | "log4j-slf4j-impl",
        ) => true,
        (
            "libraries.minecraft.net",
            "io/netty",
            "netty-all"
            | "netty-buffer"
            | "netty-codec"
            | "netty-common"
            | "netty-handler"
            | "netty-resolver"
            | "netty-transport"
            | "netty-transport-classes-epoll"
            | "netty-transport-native-epoll"
            | "netty-transport-native-unix-common",
        ) => true,
        (
            "libraries.minecraft.net",
            "org/lwjgl",
            "lwjgl" | "lwjgl-glfw" | "lwjgl-jemalloc" | "lwjgl-openal" | "lwjgl-opengl"
            | "lwjgl-stb" | "lwjgl-tinyfd",
        ) => true,
        // Mojang publishes these two libraries separately under the MIT license.
        ("libraries.minecraft.net", "com/mojang", "brigadier" | "datafixerupper") => true,
        _ => false,
    };
    if !library_allowed {
        return None;
    }
    let jar = format!("{artifact}-{version}");
    let tail = filename.strip_prefix(&jar)?;
    let classifier_allowed = match (group.as_str(), *artifact, tail) {
        (_, _, ".jar") => true,
        // Mac/Linux native distributions of permissively licensed bindings. OpenAL native bundles
        // and unverified classifiers stay official.
        (
            "org/lwjgl",
            "lwjgl" | "lwjgl-glfw" | "lwjgl-jemalloc" | "lwjgl-opengl" | "lwjgl-stb"
            | "lwjgl-tinyfd",
            "-natives-macos.jar"
            | "-natives-macos-arm64.jar"
            | "-natives-linux.jar"
            | "-natives-linux-arm64.jar"
            | "-natives-linux-arm32.jar",
        ) => true,
        (
            "io/netty",
            "netty-transport-native-epoll",
            "-linux-aarch_64.jar" | "-linux-x86_64.jar",
        ) => true,
        _ => false,
    };
    classifier_allowed.then(|| format!("/maven{}", url.path()))
}

fn mirror_artifact_path(url: &str) -> Option<String> {
    let official = official_https_url(url)?;
    loader_artifact_path(&official).or_else(|| library_artifact_path(&official))
}

pub(crate) fn mirror_source_name(url: &str) -> Option<&'static str> {
    match Url::parse(url).ok()?.host_str()? {
        "bmclapi2.bangbang93.com" => Some("BMCLAPI"),
        "bsmirror.hkmc.online" => Some("MC Lightspeed main"),
        "mirror.hkmc.online" => Some("MC Lightspeed EO"),
        _ => None,
    }
}

impl DownloadProvider for MinecraftProvider {
    fn targets(&self, url: &str, expected_hash: Option<&str>) -> Vec<String> {
        let mut result = Vec::new();
        if expected_hash.is_some_and(|hash| {
            matches!(hash.len(), 40 | 64 | 128) && hash.bytes().all(|b| b.is_ascii_hexdigit())
        }) && let Some(path) = mirror_artifact_path(url)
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
    Box::new(MinecraftProvider(MinecraftSource::from_config(cfg)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mirror_only_exact_checksum_pinned_loader_installers() {
        let p = MinecraftProvider(MinecraftSource::Auto);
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

    #[test]
    fn documented_redistributable_client_libraries_are_mirrored_only_with_digest() {
        let bmcl = MinecraftProvider(MinecraftSource::Bmclapi);
        let official = MinecraftProvider(MinecraftSource::Official);
        let light = MinecraftProvider(MinecraftSource::Lightspeed);
        let url = "https://libraries.minecraft.net/com/google/guava/failureaccess/1.0.1/failureaccess-1.0.1.jar";
        let sha = "1dcf1de382a0bf95a3d8b0849546c88bac1292c9";
        let path = "/maven/com/google/guava/failureaccess/1.0.1/failureaccess-1.0.1.jar";
        assert_eq!(
            bmcl.targets(url, Some(sha)),
            [
                format!("https://bmclapi2.bangbang93.com{path}"),
                url.to_owned()
            ]
        );
        assert_eq!(
            light.targets(url, Some(sha)),
            [
                format!("https://bsmirror.hkmc.online{path}"),
                format!("https://mirror.hkmc.online{path}"),
                url.to_owned()
            ]
        );
        assert_eq!(official.targets(url, Some(sha)), [url]);
        assert_eq!(bmcl.targets(url, None), [url]);
        assert_eq!(bmcl.targets(url, Some("not-a-checksum")), [url]);

        for url in [
            "https://maven.fabricmc.net/net/fabricmc/fabric-loader/0.16.14/fabric-loader-0.16.14.jar",
            "https://maven.fabricmc.net/org/ow2/asm/asm/9.8/asm-9.8.jar",
            "https://libraries.minecraft.net/org/lwjgl/lwjgl-glfw/3.3.3/lwjgl-glfw-3.3.3-natives-macos-arm64.jar",
            "https://libraries.minecraft.net/com/mojang/brigadier/1.3.10/brigadier-1.3.10.jar",
        ] {
            assert_eq!(bmcl.targets(url, Some(sha)).len(), 2, "{url}");
        }
        for url in [
            "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json",
            "https://piston-data.mojang.com/v1/objects/abc/client.jar",
            "https://launcher.mojang.com/v1/objects/abc/server.jar",
            "https://resources.download.minecraft.net/aa/aa000",
            "https://libraries.minecraft.net/com/mojang/authlib/6.0.54/authlib-6.0.54.jar",
            "https://libraries.minecraft.net/org/lwjgl/lwjgl-openal/3.3.3/lwjgl-openal-3.3.3-natives-linux.jar",
            "https://libraries.minecraft.net/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar?token=fixture",
            "https://libraries.minecraft.net/org/slf4j/slf4j-private/2.0.9/slf4j-private-2.0.9.jar",
            "https://libraries.minecraft.net.evil.invalid/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar",
            "https://libraries.minecraft.net:8443/org/slf4j/slf4j-api/2.0.9/slf4j-api-2.0.9.jar",
            "https://maven.fabricmc.net/net/fabricmc/fabric-loader/0.16.14/wrong.jar",
        ] {
            assert_eq!(bmcl.targets(url, Some(sha)), [url], "{url}");
        }
    }
}

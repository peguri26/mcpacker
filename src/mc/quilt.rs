use anyhow::{Context, Result, bail};
use futures::{StreamExt, TryStreamExt};
use reqwest::Url;
use serde::Deserialize;

use crate::mc::manifest::{Artifact, Library, LibraryDownloads, VersionJson, maven_path};
use crate::mc::version::{
    ensure_libraries, load_cached_profile, validate_version_id, write_profile_atomic,
};
use crate::net::download::Downloader;
use crate::server_pack::utils::validate_relative_path;

const META: &str = "https://meta.quiltmc.org/v3/versions/loader";

#[derive(Deserialize)]
struct LoaderEntry {
    loader: Loader,
}
#[derive(Deserialize)]
struct Loader {
    version: String,
}

/// Metadata order is newest compatible first; an explicit version never uses this lookup.
pub async fn latest_version_for_mc(dl: &Downloader, mc: &str) -> Result<String> {
    validate_version_id(mc)?;
    let url = format!("{META}/{}", urlencoding::encode(mc));
    let list: Vec<LoaderEntry> =
        serde_json::from_str(&dl.get_text(&url).await?).context("invalid Quilt loader metadata")?;
    let loader = list
        .into_iter()
        .next()
        .context("No Quilt loader for this Minecraft version")?
        .loader
        .version;
    validate_version_id(&loader)?;
    Ok(loader)
}

pub(crate) fn profile_id(mc: &str, loader: &str) -> String {
    format!("quilt-loader-{loader}-{mc}")
}

pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    validate_version_id(mc)?;
    let loader = match loader_ver {
        Some(v) => v.to_owned(),
        None => latest_version_for_mc(dl, mc).await?,
    };
    validate_version_id(&loader)?;
    let id = profile_id(mc, &loader);
    if let Some(profile) = load_cached_profile(&id, mc)? {
        validate_loader_profile(&profile, mc, &loader)?;
        for lib in &profile.libraries {
            let artifact = lib
                .downloads
                .as_ref()
                .and_then(|d| d.artifact.as_ref())
                .context("cached Quilt profile has a library without a checked artifact")?;
            validate_artifact(artifact)?;
        }
        ensure_libraries(dl, &profile.libraries).await?;
        return Ok(profile);
    }

    let url = format!(
        "{META}/{}/{}/profile/json",
        urlencoding::encode(mc),
        urlencoding::encode(&loader)
    );
    let mut profile: VersionJson = serde_json::from_str(&dl.get_text(&url).await?)
        .context("invalid Quilt client launch profile")?;
    validate_loader_profile(&profile, mc, &loader)?;

    // Quilt profile libraries generally use a Maven base URL without a digest.
    // Resolve each official Maven digest before downloading bytes via the common
    // verified downloader. Keep the profile's rules and inheritance intact.
    profile.libraries = futures::stream::iter(std::mem::take(&mut profile.libraries))
        .map(|lib| async move { pin_library(dl, lib).await })
        .buffered(dl.concurrency.clamp(1, 8))
        .try_collect()
        .await?;
    ensure_libraries(dl, &profile.libraries).await?;
    write_profile_atomic(&profile)?;
    crate::util::info(format!("installed Quilt loader {loader}"));
    Ok(profile)
}

fn validate_loader_profile(v: &VersionJson, mc: &str, loader: &str) -> Result<()> {
    if v.id != profile_id(mc, loader)
        || v.inherits_from.as_deref() != Some(mc)
        || v.main_class.as_deref().is_none_or(str::is_empty)
        || !v
            .libraries
            .iter()
            .any(|l| l.name == format!("org.quiltmc:quilt-loader:{loader}"))
    {
        bail!("Quilt client profile does not match requested Minecraft/loader versions");
    }
    Ok(())
}

fn validated_maven_path(name: &str) -> Result<String> {
    let parts: Vec<_> = name.split(':').collect();
    if !(parts.len() == 3 || parts.len() == 4)
        || parts
            .iter()
            .any(|part| part.is_empty() || part.contains(['/', '\\', '%', '?', '#']))
    {
        bail!("Invalid Quilt Maven coordinate");
    }
    let rel = maven_path(name);
    validate_relative_path(&rel)?;
    Ok(rel)
}

fn validate_maven_url(url: &str) -> Result<()> {
    let parsed = Url::parse(url).map_err(|_| anyhow::anyhow!("Invalid Quilt Maven URL"))?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || !matches!(
            parsed.host_str(),
            Some(
                "maven.quiltmc.org"
                    | "maven.fabricmc.net"
                    | "libraries.minecraft.net"
                    | "repo.maven.apache.org"
                    | "repo1.maven.org"
            )
        )
    {
        bail!("Quilt profile references an unsupported Maven source");
    }
    Ok(())
}

fn validate_artifact(a: &Artifact) -> Result<()> {
    validate_maven_url(&a.url)?;
    validate_relative_path(
        a.path
            .as_deref()
            .context("Quilt artifact missing Maven path")?,
    )?;
    if !crate::util::is_hex_hash(&a.sha1, 40) || a.sha1.len() != 40 {
        bail!("Quilt artifact missing a valid SHA-1 checksum");
    }
    Ok(())
}

fn checksum(text: &str) -> Result<String> {
    let field = text
        .split_whitespace()
        .next()
        .context("Missing Quilt artifact checksum")?;
    if field.len() != 40 || !field.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Invalid Quilt artifact SHA-1 checksum");
    }
    Ok(field.to_ascii_lowercase())
}

async fn pin_library(dl: &Downloader, mut lib: Library) -> Result<Library> {
    let rel = validated_maven_path(&lib.name)?;
    let mut downloads = lib.downloads.take().unwrap_or(LibraryDownloads {
        artifact: None,
        classifiers: None,
    });
    let mut artifact = match downloads.artifact.take() {
        Some(mut artifact) => {
            if artifact.path.as_ref().is_some_and(|path| path != &rel) {
                bail!("Quilt library path disagrees with its Maven coordinate");
            }
            artifact.path = Some(rel.clone());
            artifact
        }
        None => {
            let base = lib
                .url
                .as_deref()
                .context("Quilt library missing Maven URL")?;
            validate_maven_url(base)?;
            Artifact {
                url: format!("{}/{}", base.trim_end_matches('/'), rel),
                sha1: String::new(),
                size: 0,
                path: Some(rel),
            }
        }
    };
    validate_maven_url(&artifact.url)?;
    if artifact.sha1.is_empty() {
        artifact.sha1 = checksum(&dl.get_text(&format!("{}.sha1", artifact.url)).await?)?;
    }
    validate_artifact(&artifact)?;
    if let Some(classifiers) = downloads.classifiers.as_mut() {
        for a in classifiers.values_mut() {
            validate_artifact(a)?;
        }
    }
    downloads.artifact = Some(artifact);
    lib.downloads = Some(downloads);
    lib.url = None;
    Ok(lib)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn exact_profile_identity_and_loader_are_required() {
        let profile: VersionJson = serde_json::from_str(r#"{
            "id":"quilt-loader-0.28.1-1.20.1","inheritsFrom":"1.20.1",
            "mainClass":"org.quiltmc.loader.impl.launch.knot.KnotClient",
            "libraries":[{"name":"org.quiltmc:quilt-loader:0.28.1","url":"https://maven.quiltmc.org/repository/release/"}]
        }"#).unwrap();
        assert!(validate_loader_profile(&profile, "1.20.1", "0.28.1").is_ok());
        assert!(validate_loader_profile(&profile, "1.21.1", "0.28.1").is_err());
        assert!(validate_loader_profile(&profile, "1.20.1", "0.28.2").is_err());
        assert_eq!(
            validated_maven_path(&profile.libraries[0].name).unwrap(),
            "org/quiltmc/quilt-loader/0.28.1/quilt-loader-0.28.1.jar"
        );
    }

    #[test]
    fn rejects_unsafe_maven_paths_and_untrusted_urls() {
        for coordinate in [
            "org.quiltmc:../../out:1",
            "org.quiltmc:test:..",
            "bad:one",
            "org..example:jar:1",
        ] {
            assert!(validated_maven_path(coordinate).is_err(), "{coordinate}");
        }
        assert!(validate_maven_url("https://maven.quiltmc.org/repository/release/").is_ok());
        for url in [
            "https://maven.quiltmc.org.evil.invalid/a",
            "http://maven.quiltmc.org/a",
            "https://maven.fabricmc.net/a?secret=credential",
        ] {
            assert!(validate_maven_url(url).is_err());
        }
        assert_eq!(checksum(&"a".repeat(40)).unwrap(), "a".repeat(40));
        assert!(checksum("not-a-hash").is_err());
    }
}

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cache;
use crate::mc::manifest::{
    Arguments, Artifact, Downloads, Library, LibraryDownloads, VersionJson, maven_path,
};
use crate::net::download::Downloader;

#[derive(Deserialize)]
struct FabricEntry {
    loader: FabricLoader,
}

#[derive(Deserialize)]
struct FabricLoader {
    version: String,
}

#[derive(Deserialize)]
struct FabricProfileJson {
    #[serde(default)]
    #[serde(rename = "inheritsFrom")]
    inherits_from: Option<String>,
    #[serde(default)]
    #[serde(rename = "mainClass")]
    main_class: Option<String>,
    #[serde(default)]
    arguments: Arguments,
    #[serde(default)]
    libraries: Vec<FabricProfileLib>,
}

#[derive(Deserialize)]
struct FabricProfileLib {
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    size: i64,
}

/// Ensure Fabric loader is installed (idempotent), returning patch VersionJson
pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    let loader_version = match loader_ver {
        Some(v) => v.to_string(),
        None => {
            let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc}");
            let text = dl.get_text(&url).await?;
            let entries: Vec<FabricEntry> =
                serde_json::from_str(&text).context("failed to parse Fabric metadata")?;
            let entry = entries
                .first()
                .context("no available Fabric loader version for this Minecraft version")?;
            entry.loader.version.clone()
        }
    };

    let id = format!("{mc}-fabric-loader-{loader_version}");
    let json_path = cache::version_json_path(&id);

    if json_path.exists() {
        let text = std::fs::read_to_string(&json_path)?;
        let vj: VersionJson = serde_json::from_str(&text)?;
        ensure_libraries(dl, &vj.libraries).await?;
        return Ok(vj);
    }

    // Fetch official complete profile json from Fabric meta
    let profile_url =
        format!("https://meta.fabricmc.net/v2/versions/loader/{mc}/{loader_version}/profile/json");
    let profile_text = dl.get_text(&profile_url).await?;
    let profile: FabricProfileJson =
        serde_json::from_str(&profile_text).context("failed to parse Fabric profile json")?;

    let libraries: Vec<Library> = profile
        .libraries
        .iter()
        .map(fabric_profile_lib_to_library)
        .collect();

    let vj = VersionJson {
        id: id.clone(),
        inherits_from: profile.inherits_from.or_else(|| Some(mc.to_string())),
        main_class: profile
            .main_class
            .or_else(|| Some("net.fabricmc.loader.impl.launch.knot.KnotClient".to_string())),
        arguments: profile.arguments,
        minecraft_arguments: None,
        asset_index: None,
        assets: None,
        java_version: None,
        libraries,
        downloads: Downloads::default(),
        logging: None,
        kind: "release".to_string(),
        minimum_launcher_version: None,
    };

    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&json_path, serde_json::to_string_pretty(&vj)?)?;
    ensure_libraries(dl, &vj.libraries).await?;
    crate::util::info(format!("installed Fabric loader {loader_version}"));
    Ok(vj)
}

fn fabric_profile_lib_to_library(l: &FabricProfileLib) -> Library {
    let rel = maven_path(&l.name);
    let base_url = if l.url.is_empty() {
        "https://maven.fabricmc.net/"
    } else {
        &l.url
    };
    let clean_base = base_url.trim_end_matches('/');
    Library {
        name: l.name.clone(),
        url: None,
        downloads: Some(LibraryDownloads {
            artifact: Some(Artifact {
                url: format!("{clean_base}/{rel}"),
                sha1: l.sha1.clone(),
                size: l.size,
                path: Some(rel),
            }),
            classifiers: None,
        }),
        rules: None,
        extract: None,
        natives: None,
    }
}

#[allow(unused_imports)]
pub use crate::mc::version::{ensure_libraries, library_jobs, natives_classifier_key};

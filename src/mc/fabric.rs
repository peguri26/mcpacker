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

/// 下载库列表（幂等：已存在且 sha1 正确则跳过；url 空 = 本地生成文件，跳过）
pub async fn ensure_libraries(dl: &Downloader, libs: &[Library]) -> Result<usize> {
    let jobs = library_jobs(libs);
    let done = dl.download_many(jobs).await?;
    Ok(done)
}

/// 收集库下载任务（调用方需已过滤 rules；natives 老格式 classifier 一并处理）
pub fn library_jobs(libs: &[Library]) -> Vec<crate::net::download::Job> {
    use crate::mc::rules::rules_match;

    let mut jobs = Vec::new();
    for lib in libs {
        if let Some(rules) = &lib.rules
            && !rules_match(rules)
        {
            continue;
        }
        if let Some(d) = &lib.downloads {
            if let Some(a) = &d.artifact {
                if a.url.is_empty() {
                    continue; // 本地生成文件（如 NeoForge patched jar）
                }
                let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
                let sha1 = if a.sha1.is_empty() {
                    None
                } else {
                    Some(a.sha1.clone())
                };
                jobs.push(crate::net::download::Job {
                    url: a.url.clone(),
                    dest: cache::library_path(&rel, &a.sha1),
                    sha1,
                });
            }
            // 老格式 natives（1.20 及以前）
            if let Some(natives) = &lib.natives
                && let Some(cs) = &d.classifiers
                && let Some(key) = natives_classifier_key(natives, cs)
                && let Some(a) = cs.get(&key)
            {
                let rel = a
                    .path
                    .clone()
                    .unwrap_or_else(|| crate::mc::manifest::classifier_path(&lib.name, &key));
                jobs.push(crate::net::download::Job {
                    url: a.url.clone(),
                    dest: cache::library_path(&rel, &a.sha1),
                    sha1: Some(a.sha1.clone()),
                });
            }
        } else if let Some(base) = &lib.url {
            // 老库：url 前缀 + 坐标，无 sha1
            let rel = maven_path(&lib.name);
            jobs.push(crate::net::download::Job {
                url: format!("{base}{rel}"),
                dest: cache::library_path(&rel, ""),
                sha1: None,
            });
        }
    }
    jobs
}

/// 老格式 natives：按当前平台从 classifiers 里挑 key（优先带 arch 的）
fn natives_classifier_key(
    natives: &std::collections::BTreeMap<String, String>,
    classifiers: &std::collections::BTreeMap<String, Artifact>,
) -> Option<String> {
    let base = natives.get(crate::util::mojang_os())?;
    let with_arch = format!("{base}-{}", crate::util::mojang_arch());
    if classifiers.contains_key(&with_arch) {
        Some(with_arch)
    } else if classifiers.contains_key(base) {
        Some(base.clone())
    } else {
        None
    }
}

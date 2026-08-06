use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cache;
use crate::mc::manifest::{maven_path, Artifact, Arguments, Downloads, Library, LibraryDownloads, VersionJson};
use crate::net::download::Downloader;

#[derive(Deserialize)]
struct FabricEntry {
    loader: FabricLoader,
    #[allow(dead_code)]
    intermediary: FabricIntermediary,
    #[serde(rename = "launcherMeta")]
    launcher_meta: LauncherMeta,
}

#[derive(Deserialize)]
struct FabricLoader {
    version: String,
    maven: String,
}

#[derive(Deserialize)]
struct FabricIntermediary {
    #[allow(dead_code)]
    maven: String,
    #[allow(dead_code)]
    version: String,
}

#[derive(Deserialize)]
struct LauncherMeta {
    #[serde(rename = "mainClass")]
    main_class: MainClass,
    libraries: LauncherLibraries,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum MainClass {
    Pair { client: String, server: String },
    Single(String),
}

impl MainClass {
    fn client(&self) -> &str {
        match self {
            MainClass::Pair { client, .. } => client,
            MainClass::Single(s) => s,
        }
    }
}

#[derive(Deserialize)]
struct LauncherLibraries {
    #[serde(default)]
    client: Vec<FabricLib>,
    #[serde(default)]
    common: Vec<FabricLib>,
}

#[derive(Deserialize)]
struct FabricLib {
    name: String,
    #[serde(default)]
    url: String,
    #[serde(default)]
    sha1: String,
    #[serde(default)]
    size: i64,
}

/// 确保 Fabric loader 已安装（幂等），返回补丁版本 JSON。
/// 安装 = 拼补丁 JSON（inheritsFrom 主版本）+ 下载 loader 与库，纯 HTTP。
pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc}");
    let text = dl.get_text(&url).await?;
    let entries: Vec<FabricEntry> = serde_json::from_str(&text).context("解析 Fabric meta")?;
    let entry = match loader_ver {
        Some(v) => entries
            .iter()
            .find(|e| e.loader.version == v)
            .with_context(|| format!("Fabric loader {v} 不支持 Minecraft {mc}"))?,
        None => entries.first().context("Fabric 无可用 loader 版本")?,
    };

    let id = format!("{mc}-fabric-loader-{}", entry.loader.version);
    let json_path = cache::version_json_path(&id);

    if json_path.exists() {
        let text = std::fs::read_to_string(&json_path)?;
        let vj: VersionJson = serde_json::from_str(&text)?;
        ensure_libraries(dl, &vj.libraries).await?;
        return Ok(vj);
    }

    // 生成补丁 JSON：fabric-loader 本体（meta 的 libraries 不含它）+ common 库
    let loader_rel = maven_path(&entry.loader.maven);
    let mut libraries = vec![Library {
        name: entry.loader.maven.clone(),
        url: None,
        downloads: Some(LibraryDownloads {
            artifact: Some(Artifact {
                url: format!("https://maven.fabricmc.net/{loader_rel}"),
                sha1: String::new(),
                size: 0,
                path: Some(loader_rel),
            }),
            classifiers: None,
        }),
        rules: None,
        extract: None,
        natives: None,
    }];
    for l in &entry.launcher_meta.libraries.common {
        libraries.push(fabric_lib_to_library(l));
    }

    let vj = VersionJson {
        id: id.clone(),
        inherits_from: Some(mc.to_string()),
        main_class: Some(entry.launcher_meta.main_class.client().to_string()),
        arguments: Arguments::default(),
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
    println!("已安装 Fabric loader {}", entry.loader.version);
    Ok(vj)
}

/// meta 的库（url 前缀 + sha1）转标准 Library 格式
fn fabric_lib_to_library(l: &FabricLib) -> Library {
    let rel = maven_path(&l.name);
    Library {
        name: l.name.clone(),
        url: None,
        downloads: Some(LibraryDownloads {
            artifact: Some(Artifact {
                url: format!("{}{}", l.url, rel),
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
            && !rules_match(rules) {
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
                        && let Some(a) = cs.get(&key) {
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

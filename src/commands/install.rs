use anyhow::{Context, Result};

use crate::cache;
use crate::core::paths;
use crate::mc::manifest::{classifier_path, resolve_version, VersionJson, VersionManifest};
use crate::mc::rules::rules_match;
use crate::net::download::{Downloader, Job};
use crate::util;

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

pub async fn run(version: String, r#type: Option<&str>) -> Result<()> {
    let cfg = crate::core::config::Config::load()?;
    let dl = Downloader::new(&cfg);
    println!("获取版本清单...");
    let vj = ensure_version(&dl, &version, r#type).await?;
    println!("完成：{} 已就绪", vj.id);
    Ok(())
}

/// 确保版本已安装到缓存（幂等）：manifest → 版本 JSON → client jar → libraries → 资源索引。
/// 返回解析后的版本 JSON。
pub async fn ensure_version(
    dl: &Downloader,
    spec: &str,
    type_filter: Option<&str>,
) -> Result<VersionJson> {
    let text = dl.get_text(MANIFEST_URL).await?;
    let manifest: VersionManifest = serde_json::from_str(&text).context("解析版本清单")?;
    let v = resolve_version(&manifest, spec, type_filter)?;

    // 1. 版本 JSON（manifest 中的 sha1 校验）
    let vj_path = cache::version_json_path(&v.id);
    dl.download_to(&v.url, &vj_path, Some(&v.sha1)).await?;
    let vtext = std::fs::read_to_string(&vj_path)?;
    let vj: VersionJson = serde_json::from_str(&vtext).context("解析版本 JSON")?;

    // 2. client jar + libraries（rules 过滤）+ 资源索引
    let mut jobs = Vec::new();
    if let Some(client) = &vj.downloads.client {
        jobs.push(Job {
            url: client.url.clone(),
            dest: cache::version_jar_path(&v.id),
            sha1: Some(client.sha1.clone()),
        });
    }
    for lib in &vj.libraries {
        if let Some(rules) = &lib.rules
            && !rules_match(rules) {
                continue;
            }
        if let Some(d) = &lib.downloads {
            if let Some(a) = &d.artifact {
                let rel = crate::mc::manifest::artifact_path(lib);
                jobs.push(Job {
                    url: a.url.clone(),
                    dest: cache::library_path(&rel, &a.sha1),
                    sha1: Some(a.sha1.clone()),
                });
            }
            // 老格式 natives（1.20 及以前）：natives 映射 + classifiers 按平台挑选
            if let Some(natives) = &lib.natives
                && let Some(cs) = &d.classifiers
                    && let Some(key) = natives_classifier_key(natives, cs)
                        && let Some(a) = cs.get(&key) {
                            let rel = a
                                .path
                                .clone()
                                .unwrap_or_else(|| classifier_path(&lib.name, &key));
                            jobs.push(Job {
                                url: a.url.clone(),
                                dest: cache::library_path(&rel, &a.sha1),
                                sha1: Some(a.sha1.clone()),
                            });
                        }
        } else if let Some(base) = &lib.url {
            // 老库：只有 url 前缀 + 坐标，无 sha1
            let rel = crate::mc::manifest::artifact_path(lib);
            jobs.push(Job {
                url: format!("{base}{rel}"),
                dest: cache::library_path(&rel, ""),
                sha1: None,
            });
        }
    }

    let mut index_job: Option<Job> = None;
    if let Some(ai) = &vj.asset_index {
        index_job = Some(Job {
            url: ai.url.clone(),
            dest: paths::assets_indexes_dir().join(format!("{}.json", ai.id)),
            sha1: Some(ai.sha1.clone()),
        });
    }

    dl.download_many(jobs).await?;
    if let Some(j) = index_job {
        dl.download_to(&j.url, &j.dest, j.sha1.as_deref()).await?;
    }
    Ok(vj)
}

/// 老格式 natives：按当前平台从 classifiers 里挑 key（优先带 arch 的）
fn natives_classifier_key(
    natives: &std::collections::BTreeMap<String, String>,
    classifiers: &std::collections::BTreeMap<String, crate::mc::manifest::Artifact>,
) -> Option<String> {
    let base = natives.get(util::mojang_os())?;
    let with_arch = format!("{base}-{}", util::mojang_arch());
    if classifiers.contains_key(&with_arch) {
        Some(with_arch)
    } else if classifiers.contains_key(base) {
        Some(base.clone())
    } else {
        None
    }
}

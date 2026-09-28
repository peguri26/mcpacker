use anyhow::{Context, Result};

use crate::cache;
use crate::core::paths;
use crate::mc::fabric::library_jobs;
use crate::mc::manifest::{VersionJson, VersionManifest, resolve_version};
use crate::net::download::{Downloader, Job};

const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

pub async fn run(version: String, r#type: Option<&str>) -> Result<()> {
    // 整合包安装：本地 .mrpack/.zip 文件或 URL
    let is_pack =
        version.ends_with(".mrpack") || version.ends_with(".zip") || version.starts_with("http");
    if is_pack {
        let cfg = crate::core::config::Config::load()?;
        let dl = Downloader::new(&cfg);
        let dir = std::env::current_dir()?;
        if version.starts_with("http") {
            let tmp = std::env::temp_dir().join("mcv-pack-download");
            dl.download_to(&version, &tmp, None).await?;
            return crate::mc::modpack::install_zip(&dl, &dir, &tmp).await;
        }
        return crate::mc::modpack::install_zip(&dl, &dir, std::path::Path::new(&version)).await;
    }

    let cfg = crate::core::config::Config::load()?;
    let dl = Downloader::new(&cfg);
    crate::util::info("fetching version manifest...");
    let vj = ensure_version(&dl, &version, r#type).await?;
    crate::util::info(format!("done: {} is ready", vj.id));
    Ok(())
}

/// Ensure version is installed into cache (idempotent): manifest -> version JSON -> client jar -> libraries -> asset index
pub async fn ensure_version(
    dl: &Downloader,
    spec: &str,
    type_filter: Option<&str>,
) -> Result<VersionJson> {
    let text = dl.get_text(MANIFEST_URL).await?;
    let manifest: VersionManifest =
        serde_json::from_str(&text).context("failed to parse version manifest")?;
    let v = resolve_version(&manifest, spec, type_filter)?;

    // 1. Version JSON
    let vj_path = cache::version_json_path(&v.id);
    dl.download_to(&v.url, &vj_path, Some(&v.sha1)).await?;
    let vtext = std::fs::read_to_string(&vj_path)?;
    let vj: VersionJson = serde_json::from_str(&vtext).context("failed to parse version JSON")?;

    // 2. client jar + libraries（rules 过滤）+ 资源索引
    let mut jobs = Vec::new();
    if let Some(client) = &vj.downloads.client {
        jobs.push(Job {
            url: client.url.clone(),
            dest: cache::version_jar_path(&v.id),
            sha1: Some(client.sha1.clone()),
        });
    }
    jobs.extend(library_jobs(&vj.libraries));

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

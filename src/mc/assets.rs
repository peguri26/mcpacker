use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cache;
use crate::net::download::{Downloader, Job};

/// assets/indexes/<id>.json 资源索引
#[derive(Deserialize)]
pub struct AssetIndex {
    pub objects: BTreeMap<String, AssetObject>,
    #[serde(rename = "virtual", default)]
    pub virtual_: bool,
}

#[derive(Deserialize)]
pub struct AssetObject {
    pub hash: String,
    pub size: i64,
}

/// 确保索引中全部资源已下载（缺失才下）。返回 (本次下载数, 总数, 下载字节数)
pub async fn ensure_assets(
    dl: &Downloader,
    index_path: &Path,
    _index_id: &str,
) -> Result<(usize, usize, u64)> {
    let text = std::fs::read_to_string(index_path).context("读取资源索引")?;
    let idx: AssetIndex = serde_json::from_str(&text).context("解析资源索引")?;
    let total = idx.objects.len();

    let mut jobs = Vec::new();
    let mut missing = 0usize;
    let mut missing_size = 0u64;
    for obj in idx.objects.values() {
        let dest = cache::asset_object_path(&obj.hash);
        if dest.exists() {
            continue;
        }
        let url = format!(
            "https://resources.download.minecraft.net/{}/{}",
            &obj.hash[..2],
            obj.hash
        );
        jobs.push(Job {
            url,
            dest,
            sha1: Some(obj.hash.clone()),
        });
        missing += 1;
        missing_size += obj.size.max(0) as u64;
    }
    if missing == 0 {
        return Ok((0, total, 0));
    }
    println!(
        "下载游戏资源 {missing}/{total}（约 {:.1} MB）...",
        missing_size as f64 / 1e6
    );
    dl.download_many(jobs).await?;
    Ok((missing, total, missing_size))
}

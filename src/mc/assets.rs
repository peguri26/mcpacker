use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::cache;
use crate::core::paths;
use crate::net::download::{Downloader, Job};

/// assets/indexes/<id>.json 资源索引
#[derive(Deserialize)]
pub struct AssetIndex {
    pub objects: BTreeMap<String, AssetObject>,
    /// Pre-1.7 indexes are not a content store: the game looks assets up by their logical name,
    /// so the launcher has to materialise a readable tree.
    #[serde(default, rename = "virtual")]
    pub virtual_: bool,
    /// pre-1.6 mode: the tree lives in `<gameDir>/resources` instead
    #[serde(default)]
    pub map_to_resources: bool,
}

#[derive(Deserialize)]
pub struct AssetObject {
    pub hash: String,
    pub size: i64,
}

/// Ensure all assets in index are downloaded. Returns (downloaded_count, total_count, total_bytes)
pub async fn ensure_assets(
    dl: &Downloader,
    index_path: &Path,
    _index_id: &str,
) -> Result<(usize, usize, u64)> {
    let idx = read_index(index_path)?;
    let total = idx.objects.len();

    let mut jobs = Vec::new();
    let mut missing = 0usize;
    let mut missing_size = 0u64;
    let mut seen = std::collections::HashSet::new();
    for obj in idx.objects.values() {
        if !seen.insert(obj.hash.clone()) {
            continue;
        }
        let dest = cache::asset_object_path(&obj.hash);
        if dest.exists() {
            continue;
        }
        let url = format!(
            "https://resources.download.minecraft.net/{}/{}",
            crate::util::prefix(&obj.hash, 2),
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
    crate::util::info(format!(
        "downloading game assets {missing}/{total} (~{:.1} MB)...",
        missing_size as f64 / 1e6
    ));
    dl.download_many(jobs).await?;
    Ok((missing, total, missing_size))
}

pub fn read_index(index_path: &Path) -> Result<AssetIndex> {
    let text = std::fs::read_to_string(index_path).context("failed to read asset index")?;
    serde_json::from_str(&text).context("failed to parse asset index")
}

/// Where this version expects its assets to live.
///
/// Modern versions read the `objects/` store through the index. The `legacy` index
/// (`virtual: true`, 1.6.x-1.7.x) and `pre-1.6` (`map_to_resources: true`) are name-keyed, so
/// the game is pointed at a materialised tree instead.
pub fn assets_root_for(index_id: &str) -> std::path::PathBuf {
    let index_path = paths::assets_indexes_dir().join(format!("{index_id}.json"));
    let Ok(idx) = read_index(&index_path) else {
        return paths::assets_dir();
    };
    if idx.virtual_ {
        return paths::assets_dir().join("virtual").join(index_id);
    }
    if idx.map_to_resources {
        // pre-1.6 resolves against the instance directory, not the shared cache
        return std::env::current_dir()
            .unwrap_or_else(|_| paths::assets_dir())
            .join("resources");
    }
    paths::assets_dir()
}

/// Materialise the name-keyed tree a legacy index describes, hard-linking from the object store.
/// Returns the number of entries created.
pub fn materialize_virtual_tree(index_path: &Path, index_id: &str) -> Result<usize> {
    let idx = read_index(index_path)?;
    let root = if idx.virtual_ {
        paths::assets_dir().join("virtual").join(index_id)
    } else if idx.map_to_resources {
        std::env::current_dir()?.join("resources")
    } else {
        return Ok(0);
    };

    let mut created = 0usize;
    for (name, obj) in &idx.objects {
        let Some(rel) = crate::util::safe_file_name(name).map(|f| {
            // keep the directory part of the logical name, then the file
            let dir = name.trim_end_matches(&f).trim_end_matches('/');
            (dir.to_string(), f)
        }) else {
            continue;
        };
        let (dir, file) = rel;
        let src = crate::core::paths::asset_object_path(&obj.hash);
        if !src.exists() {
            continue;
        }
        let dst = if dir.is_empty() {
            root.join(&file)
        } else {
            match crate::util::safe_join(&root, &format!("{dir}/{file}")) {
                Ok(p) => p,
                Err(_) => continue,
            }
        };
        if dst.exists() || dst == src {
            continue;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        if std::fs::hard_link(&src, &dst).is_err() && std::fs::copy(&src, &dst).is_err() {
            continue;
        }
        created += 1;
    }
    Ok(created)
}

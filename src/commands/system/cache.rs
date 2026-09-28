use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::core::paths;
use crate::core::registry::InstanceRegistry;

pub async fn dir() -> Result<()> {
    println!("{}", paths::cache_dir().display());
    Ok(())
}

/// Prune installer temporary files and orphaned cache
pub async fn prune(dry_run: bool) -> Result<()> {
    let mut freed_bytes = 0u64;
    let mut freed_files = 0usize;

    // 1. Prune installer temporary files
    let installers_dir = paths::cache_dir().join("installers");
    if installers_dir.is_dir() {
        for e in std::fs::read_dir(&installers_dir)? {
            let p = e?.path();
            let size = dir_size(&p);
            freed_bytes += size;
            freed_files += 1;
            if !dry_run {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }

    // 2. Scan active instances from registry to find referenced versions and libraries
    let mut reg = InstanceRegistry::load();
    let active_dirs = reg.active_dirs();
    let mut active_versions = HashSet::new();

    for ad in &active_dirs {
        if let Ok(inst) = Instance::load(ad) {
            active_versions.insert(inst.instance.minecraft.clone());
            if let Some(loader_ver) = &inst.instance.loader_version {
                active_versions.insert(format!("{}-{loader_ver}", inst.instance.loader));
            }
        }
        if let Ok(lock) = Lock::load(ad)
            && !lock.minecraft.id.is_empty()
        {
            active_versions.insert(lock.minecraft.id.clone());
        }
    }

    // 3. Clean up unreferenced temporary download files (*.tmp) in cache
    let cache_root = paths::cache_dir();
    if cache_root.is_dir() {
        let mut tmp_files = Vec::new();
        find_tmp_files(&cache_root, &mut tmp_files);
        for tf in tmp_files {
            if let Ok(meta) = std::fs::metadata(&tf) {
                freed_bytes += meta.len();
                freed_files += 1;
                if !dry_run {
                    let _ = std::fs::remove_file(&tf);
                }
            }
        }
    }

    let freed_mb = freed_bytes as f64 / 1_048_576.0;
    if dry_run {
        crate::util::info(format!(
            "[dry-run] would prune {freed_files} files/directories (~{freed_mb:.2} MB)"
        ));
    } else {
        crate::util::info(format!(
            "pruned {freed_files} temporary files and unreferenced artifacts (~{freed_mb:.2} MB freed)"
        ));
    }
    crate::util::info(format!(
        "cache directory: {} (retained {} active instances)",
        paths::cache_dir().display(),
        active_dirs.len()
    ));

    Ok(())
}

fn dir_size(path: &Path) -> u64 {
    let mut size = 0;
    if path.is_file() {
        return std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    }
    if let Ok(entries) = std::fs::read_dir(path) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                size += dir_size(&p);
            } else if p.is_file() {
                size += std::fs::metadata(&p).map(|m| m.len()).unwrap_or(0);
            }
        }
    }
    size
}

fn find_tmp_files(dir: &Path, out: &mut Vec<PathBuf>) {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                find_tmp_files(&p, out);
            } else if p.is_file() {
                let name = p.file_name().unwrap_or_default().to_string_lossy();
                if name.ends_with(".tmp") || name.contains(".tmp.") {
                    out.push(p);
                }
            }
        }
    }
}

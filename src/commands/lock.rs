use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::modrinth;
use crate::net::download::Downloader;

/// Resolve dependencies from mcv.toml and generate mcv.lock
pub async fn run(update: Option<&str>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    if inst.instance.loader == "none" {
        anyhow::bail!("instance has no mod loader configured, no mods to lock");
    }
    let vanilla =
        crate::commands::install::ensure_version(&dl, &inst.instance.minecraft, None).await?;
    let mc_version = vanilla.id.clone();
    let loader = inst.instance.loader.clone();

    let mut lock = Lock::load_or_new(&dir)?;
    // 本地文件条目（无下载源）不随声明重建，保留
    let local_mods: Vec<LockedMod> = lock
        .mods
        .iter()
        .filter(|m| m.url.is_empty())
        .cloned()
        .collect();
    lock.minecraft.id = mc_version.clone();
    lock.minecraft.sha1 = vanilla
        .downloads
        .client
        .as_ref()
        .map(|c| c.sha1.clone())
        .unwrap_or_default();
    if update.is_none() {
        lock.mods.clear();
    } else if let Some(target) = update {
        lock.mods.retain(|m| m.slug != target);
    }

    for (slug, range) in &inst.dependencies {
        if update.is_some_and(|u| u != slug) {
            continue;
        }
        let resolved = modrinth::resolve(&dl, slug, &loader, &mc_version, range).await?;
        let mut declared = resolved.declared.clone();
        declared.declared = true;

        if let Some(existing) = lock.mods.iter_mut().find(|e| e.slug == declared.slug) {
            *existing = declared;
        } else {
            lock.mods.push(declared);
        }

        for t in resolved.transitive {
            if let Some(existing) = lock.mods.iter_mut().find(|e| e.slug == t.slug) {
                if !existing.declared {
                    *existing = t;
                }
            } else {
                lock.mods.push(t);
            }
        }
    }
    // 合并本地文件（避免重复）
    for lm in local_mods {
        if !lock.mods.iter().any(|m| m.filename == lm.filename) {
            lock.mods.push(lm);
        }
    }

    lock.save(&dir)?;
    crate::util::info(format!("locked {} mods", lock.mods.len()));
    Ok(())
}

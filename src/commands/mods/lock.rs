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
    let vanilla = crate::mc::version::ensure_version(&dl, &inst.instance.minecraft, None).await?;
    let mc_version = vanilla.id.clone();
    let loader = inst.instance.loader.clone();

    let mut lock = Lock::load_or_new(&dir)?;
    // Entries no declared dependency reaches (modpack installs, local files, --no-save adds)
    // exist only in the lockfile, so a relock must carry them over instead of rebuilding
    // from mcv.toml alone.
    let unmanaged: Vec<LockedMod> = crate::mc::modsync::ModSync::unmanaged_entries(&inst, &lock);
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
    // Carry unmanaged entries over unless the relock produced the same mod itself
    let mut carried = 0usize;
    for um in unmanaged {
        if !lock
            .mods
            .iter()
            .any(|m| m.slug == um.slug || m.filename == um.filename)
        {
            lock.mods.push(um);
            carried += 1;
        }
    }
    if carried > 0 {
        crate::util::info(format!(
            "kept {carried} entries not declared in mcv.toml (modpack or local files)"
        ));
    }

    lock.save(&dir)?;
    crate::util::info(format!("locked {} mods", lock.mods.len()));
    Ok(())
}

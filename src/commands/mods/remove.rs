use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modsync::ModSync;
use crate::net::download::Downloader;

/// Remove mod: delete file + clean up orphaned dependencies + update lockfile + remove toml declaration
pub async fn run(target: &str) -> Result<()> {
    let dir = std::env::current_dir()?;
    let mut inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let removed_mod = lock
        .mods
        .iter()
        .find(|m| m.slug == target || m.filename == target)
        .ok_or_else(|| {
            anyhow::anyhow!("mod '{target}' not found (run 'mcv list' or 'mcv lock' to inspect)")
        })?;

    let slug = removed_mod.slug.clone();
    let name = removed_mod.name.clone();

    // 1. Remove from declared dependencies if present
    if inst.dependencies.remove(&slug).is_some() {
        inst.save(&dir)?;
    }

    // 2. Compute plan to delete mod and any orphaned transitive dependencies
    let plan = ModSync::plan_remove(&dir, &inst, &lock, &slug)?;

    // 3. Apply deletions and update lockfile
    ModSync::apply(&dl, &dir, &plan).await?;

    if plan.pruned_orphans > 0 {
        crate::util::info(format!(
            "removed: {name} ({slug}) and pruned {} orphaned dependencies",
            plan.pruned_orphans
        ));
    } else {
        crate::util::info(format!("removed: {name} ({slug})"));
    }

    Ok(())
}

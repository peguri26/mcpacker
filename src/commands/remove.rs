use anyhow::Result;

use crate::core::instance::Instance;
use crate::core::lock::Lock;

/// Remove mod: delete file + update lockfile + remove toml declaration
pub async fn run(target: &str) -> Result<()> {
    let dir = std::env::current_dir()?;
    let mut inst = Instance::load(&dir)?;
    let mut lock = Lock::load(&dir)?;

    let idx = lock
        .mods
        .iter()
        .position(|m| m.slug == target || m.filename == target)
        .ok_or_else(|| {
            anyhow::anyhow!("mod '{target}' not found (run 'mcv list' or 'mcv lock' to inspect)")
        })?;
    let removed = lock.mods.remove(idx);

    // Delete file
    let f = dir.join(&removed.path).join(&removed.filename);
    if f.exists() {
        std::fs::remove_file(&f)?;
    }

    if inst.dependencies.remove(&removed.slug).is_some() {
        inst.save(&dir)?;
    }
    lock.save(&dir)?;
    crate::util::info(format!("removed: {} ({})", removed.name, removed.filename));
    Ok(())
}

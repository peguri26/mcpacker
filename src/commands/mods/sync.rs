use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modsync::{ModSync, SideFilter};
use crate::net::download::Downloader;

/// Sync instance files against mcv.lock.
///
/// `--locked` mirrors uv: refuse to act when the lock no longer matches the declaration.
/// `--dry-run` reports what would happen without touching disk.
pub async fn run(dry_run: bool, locked: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // The prerelease policy is not part of this command, so it is not judged here.
    if locked {
        match crate::mc::plan::lock_state(
            &inst,
            &lock,
            &crate::mc::plan::SolveRequest::default(),
        ) {
            crate::mc::plan::LockState::Current => {}
            crate::mc::plan::LockState::Stale(reason) => {
                anyhow::bail!("--locked: {reason} (run 'mcv lock')")
            }
            crate::mc::plan::LockState::Unverifiable(reason) => {
                anyhow::bail!("--locked: cannot verify the lock: {reason} (run 'mcv lock')")
            }
        }
    }

    let plan = ModSync::plan_sync(&dir, &lock, SideFilter::All)?;
    if plan.to_download.is_empty() && plan.to_delete.is_empty() {
        crate::util::info("all mods are up to date and in sync");
        return Ok(());
    }

    if dry_run {
        crate::util::info(format!(
            "would download {} files, delete {} files",
            plan.to_download.len(),
            plan.to_delete.len()
        ));
        for job in &plan.to_download {
            crate::util::info(format!("  + {}", job.dest.display()));
        }
        for path in &plan.to_delete {
            crate::util::info(format!("  - {}", path.display()));
        }
        return Ok(());
    }

    ModSync::apply(&dl, &dir, &plan).await?;
    crate::util::info("sync complete.");
    Ok(())
}

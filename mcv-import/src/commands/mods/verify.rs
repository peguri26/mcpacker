use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modsync::{ModSync, SideFilter};
use crate::net::download::Downloader;

/// Verify file integrity against mcv.lock
pub async fn run(fix: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _ = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let plan = ModSync::plan_sync(&dir, &lock, SideFilter::All)?;
    if plan.to_download.is_empty() && plan.unrepairable.is_empty() {
        crate::util::info(format!(
            "all {} files are intact and verified",
            lock.mods.len()
        ));
        return Ok(());
    }

    if !plan.to_download.is_empty() {
        crate::util::warn(format!(
            "{} files corrupted or missing:",
            plan.to_download.len()
        ));
        for job in &plan.to_download {
            if let Some(name) = job.dest.file_name().and_then(|n| n.to_str()) {
                println!("  {name}");
            }
        }
    }
    if !plan.unrepairable.is_empty() {
        crate::util::warn(format!(
            "{} local files are missing and cannot be repaired (no download URL):",
            plan.unrepairable.len()
        ));
        for name in &plan.unrepairable {
            println!("  {name}");
        }
    }

    if fix && !plan.to_download.is_empty() {
        crate::util::info(format!("repairing {} files...", plan.to_download.len()));
        ModSync::apply(&dl, &dir, &plan).await?;
        crate::util::info("repair complete.");
    }

    // A verify that found problems must be usable as a gate
    if fix && !plan.unrepairable.is_empty() {
        anyhow::bail!(
            "{} local files are still missing after repair",
            plan.unrepairable.len()
        );
    } else if !fix {
        anyhow::bail!(
            "{} files failed verification",
            plan.to_download.len() + plan.unrepairable.len()
        );
    }
    Ok(())
}

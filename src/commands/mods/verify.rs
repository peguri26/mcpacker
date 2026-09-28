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
    if plan.to_download.is_empty() {
        crate::util::info(format!(
            "all {} files are intact and verified",
            lock.mods.len()
        ));
        return Ok(());
    }

    crate::util::warn(format!(
        "{} files corrupted or missing:",
        plan.to_download.len()
    ));
    for job in &plan.to_download {
        if let Some(name) = job.dest.file_name().and_then(|n| n.to_str()) {
            println!("  {name}");
        }
    }

    if fix {
        crate::util::info(format!("repairing {} files...", plan.to_download.len()));
        ModSync::apply(&dl, &dir, &plan).await?;
        crate::util::info("repair complete.");
    }
    Ok(())
}

use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modsync::{ModSync, SideFilter};
use crate::net::download::Downloader;

/// Sync instance files against mcv.lock
pub async fn run() -> Result<()> {
    let dir = std::env::current_dir()?;
    let _inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let plan = ModSync::plan_sync(&dir, &lock, SideFilter::All)?;
    if plan.to_download.is_empty() && plan.to_delete.is_empty() {
        crate::util::info("all mods are up to date and in sync");
        return Ok(());
    }

    ModSync::apply(&dl, &dir, &plan).await?;
    crate::util::info("sync complete.");
    Ok(())
}

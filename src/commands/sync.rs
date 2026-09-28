use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::{Downloader, Job};

/// Sync instance files against mcv.lock
pub async fn run() -> Result<()> {
    let dir = std::env::current_dir()?;
    let _inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let mut jobs = Vec::new();
    let mut missing = 0usize;
    for m in &lock.mods {
        let dest = dir.join(&m.path).join(&m.filename);
        let ok = if dest.exists() {
            crate::util::sha1_file(&dest)? == m.sha1
        } else {
            false
        };
        if !ok {
            if m.url.is_empty() {
                crate::util::info(format!(
                    "skipping local file (no download URL): {}",
                    m.filename
                ));
                continue;
            }
            jobs.push(Job {
                url: m.url.clone(),
                dest,
                sha1: Some(m.sha1.clone()),
            });
            missing += 1;
        }
    }
    if jobs.is_empty() {
        crate::util::info("all mods are up to date and in sync");
        return Ok(());
    }
    crate::util::info(format!("syncing {missing} missing or corrupted files..."));
    dl.download_many(jobs).await?;
    crate::util::info("sync complete.");
    Ok(())
}

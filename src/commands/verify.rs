use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::{Downloader, Job};

/// Verify file integrity against mcv.lock
pub async fn run(fix: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _ = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let mut bad = Vec::new();
    for m in &lock.mods {
        let f = dir.join(&m.path).join(&m.filename);
        let ok = match crate::util::sha1_file(&f) {
            Ok(sha) => sha == m.sha1,
            Err(_) => false,
        };
        if !ok {
            bad.push(m);
        }
    }
    if bad.is_empty() {
        crate::util::info(format!(
            "all {} files are intact and verified",
            lock.mods.len()
        ));
        return Ok(());
    }
    crate::util::warn(format!("{} files corrupted or missing:", bad.len()));
    for m in &bad {
        println!("  {}", m.filename);
    }
    if fix {
        let jobs: Vec<Job> = bad
            .iter()
            .filter(|m| !m.url.is_empty())
            .map(|m| Job {
                url: m.url.clone(),
                dest: dir.join(&m.path).join(&m.filename),
                sha1: Some(m.sha1.clone()),
            })
            .collect();
        crate::util::info(format!("repairing {} files...", jobs.len()));
        dl.download_many(jobs).await?;
        crate::util::info("repair complete.");
    }
    Ok(())
}

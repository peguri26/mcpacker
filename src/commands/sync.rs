use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::{Downloader, Job};

/// 按 lock 补全实例缺失/损坏的 mod 文件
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
                println!("跳过本地文件（无下载源）: {}", m.filename);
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
        println!("全部 mod 已就绪");
        return Ok(());
    }
    println!("补全 {missing} 个文件...");
    dl.download_many(jobs).await?;
    println!("完成");
    Ok(())
}

use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::{Downloader, Job};

/// 完整性校验：lock 内全部 mod 文件 sha1 对照；--fix 重新下载损坏文件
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
        println!("全部 {} 个文件完好", lock.mods.len());
        return Ok(());
    }
    println!("{} 个文件损坏/缺失:", bad.len());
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
        println!("修复 {} 个文件...", jobs.len());
        dl.download_many(jobs).await?;
    }
    Ok(())
}

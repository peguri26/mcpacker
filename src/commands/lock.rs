use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::modrinth;
use crate::net::download::Downloader;

/// 按 mcv.toml 声明重新解析并生成 mcv.lock（--update <目标> = 仅该目标强制重解析）
pub async fn run(update: Option<&str>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    if inst.instance.loader == "none" {
        anyhow::bail!("实例没有加载器，无需锁定 mod");
    }
    let vanilla =
        crate::commands::install::ensure_version(&dl, &inst.instance.minecraft, None).await?;
    let mc_version = vanilla.id.clone();
    let loader = inst.instance.loader.clone();

    let mut lock = Lock::load_or_new(&dir)?;
    lock.minecraft.id = mc_version.clone();
    lock.minecraft.sha1 = vanilla
        .downloads
        .client
        .as_ref()
        .map(|c| c.sha1.clone())
        .unwrap_or_default();
    lock.mods.clear();

    for (slug, range) in &inst.dependencies {
        if update.is_some_and(|u| u != slug) {
            continue;
        }
        let resolved = modrinth::resolve(&dl, slug, &loader, &mc_version, range).await?;
        let mut declared = resolved.declared.clone();
        declared.declared = true;
        lock.mods.push(declared);
        lock.mods.extend(resolved.transitive);
    }

    lock.save(&dir)?;
    println!("已锁定 {} 个 mod", lock.mods.len());
    Ok(())
}

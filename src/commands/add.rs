use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::modrinth;
use crate::net::download::{Downloader, Job};
use crate::util;

pub async fn run(target: String, r#type: Option<&str>, no_deps: bool, no_save: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let mut inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // 本地文件：复制进对应目录 + lock 记录（不进 toml 声明）
    let p = PathBuf::from(&target);
    if p.exists() {
        let subdir = r#type.unwrap_or("mods");
        let dest = dir.join(subdir).join(
            p.file_name()
                .context("invalid file name")?
                .to_string_lossy()
                .to_string(),
        );
        std::fs::create_dir_all(dest.parent().unwrap())?;
        std::fs::copy(&p, &dest)?;
        let sha1 = util::sha1_file(&dest)?;
        let mut lock = Lock::load_or_new(&dir)?;
        lock.mods.push(LockedMod {
            slug: dest.file_name().unwrap().to_string_lossy().to_string(),
            project_id: String::new(),
            version_id: String::new(),
            name: String::new(),
            filename: dest.file_name().unwrap().to_string_lossy().to_string(),
            sha1,
            url: String::new(),
            size: 0,
            path: subdir.to_string(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".to_string(),
        });
        lock.save(&dir)?;
        crate::util::info(format!("added local file: {}", dest.display()));
        return Ok(());
    }

    // Online slug (Modrinth)
    let loader = inst.instance.loader.clone();
    if loader == "none" {
        bail!(
            "instance has no mod loader configured (mcv.toml loader). Set 'fabric' or 'neoforge' first."
        );
    }
    // Specific MC version
    let vanilla =
        crate::commands::install::ensure_version(&dl, &inst.instance.minecraft, None).await?;
    let mc_version = vanilla.id.clone();
    let version_range = "*";
    let resolve_loader = match r#type {
        Some("shader") | Some("resourcepack") => "none",
        _ => &loader,
    };

    crate::util::info(format!(
        "resolving {target} (mc={mc_version}, loader={resolve_loader})..."
    ));
    let resolved =
        modrinth::resolve(&dl, &target, resolve_loader, &mc_version, version_range).await?;

    // 下载全部（声明 + 传递）
    let mut all = vec![resolved.declared.clone()];
    if !no_deps {
        all.extend(resolved.transitive.clone());
    }
    let mut jobs = Vec::new();
    for m in &all {
        let dest = dir.join(&m.path).join(&m.filename);
        jobs.push(Job {
            url: m.url.clone(),
            dest,
            sha1: Some(m.sha1.clone()),
        });
    }
    dl.download_many(jobs).await?;

    // 写 toml 声明
    if !no_save {
        inst.dependencies
            .insert(resolved.declared.slug.clone(), "*".to_string());
        inst.save(&dir)?;
    }

    // 写 lock（保留现有；直接声明的标记 declared，清理旧版本文件）
    let mut lock = Lock::load_or_new(&dir)?;
    for m in &all {
        let mut m = m.clone();
        m.declared = inst.dependencies.contains_key(&m.slug) || m.slug == resolved.declared.slug;
        if let Some(existing) = lock.mods.iter_mut().find(|e| e.slug == m.slug) {
            // 版本升级/替换时，清理同 mod 旧文件
            if existing.filename != m.filename {
                let old_file = dir.join(&existing.path).join(&existing.filename);
                if old_file.exists() {
                    let _ = std::fs::remove_file(&old_file);
                }
            }
            *existing = m;
        } else {
            lock.mods.push(m);
        }
    }
    lock.save(&dir)?;

    crate::util::info(format!(
        "added {} ({} files, {} transitive dependencies)",
        resolved.declared.name,
        all.len(),
        all.len() - 1
    ));
    Ok(())
}

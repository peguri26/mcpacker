use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::net::download::Downloader;

/// 检查 / 执行升级（M3：mod 升级；整合包升级走 mcv update --target modpack）
pub async fn run(check: bool, target: Option<&str>, all: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let lock = Lock::load_or_new(&dir)?;

    match target {
        Some("modpack") => {
            return update_modpack(&dl, &dir).await;
        }
        Some(t) if t != "mod" => {
            anyhow::bail!("未知目标: {t}（可用: mod / modpack）")
        }
        _ => {}
    }
    let _ = all;

    if inst.instance.loader == "none" {
        anyhow::bail!("实例没有加载器，没有可更新的 mod");
    }
    let vanilla =
        crate::commands::install::ensure_version(&dl, &inst.instance.minecraft, None).await?;
    let mc_version = vanilla.id.clone();
    let loader = inst.instance.loader.clone();

    let mut has_update = false;
    for m in &lock.mods {
        if !m.declared {
            continue;
        }
        // 查该项目最新可用版本
        let latest =
            match crate::mc::modrinth::latest_matching(&dl, &m.slug, &loader, &mc_version).await {
                Ok(v) => v,
                Err(_) => continue,
            };
        if latest != m.version_id {
            has_update = true;
            if check {
                println!("[可更新] {}: {} → {}", m.name, m.version_id, latest);
            }
        }
    }
    if check {
        if !has_update {
            println!("全部 mod 已是最新");
        }
        return Ok(());
    }

    // 执行升级：按声明范围重新解析，下载新版替换旧文件，更新 lock（旧 lock 备份）
    let old_mods = lock.mods.clone();
    // 本地文件条目（无下载源）不随声明重建，保留
    let local_mods: Vec<LockedMod> = old_mods
        .iter()
        .filter(|m| m.url.is_empty())
        .cloned()
        .collect();
    let bak = dir.join("mcv.lock.bak");
    if lock.mods.iter().any(|m| m.declared) {
        std::fs::copy(dir.join("mcv.lock"), &bak).ok();
        println!("已备份旧 lock → mcv.lock.bak");
    }

    let mut new_lock = Lock::load_or_new(&dir)?;
    new_lock.minecraft = lock.minecraft.clone();
    new_lock.mods.clear();
    let mut changed = 0usize;
    for (slug, range) in &inst.dependencies {
        let resolved = crate::mc::modrinth::resolve(&dl, slug, &loader, &mc_version, range).await?;
        let mut declared = resolved.declared.clone();
        declared.declared = true;
        let old = old_mods.iter().find(|m| m.slug.as_str() == slug);
        if old.map(|m| m.version_id.as_str()) != Some(declared.version_id.as_str()) {
            changed += 1;
            println!(
                "升级 {}: {} → {}",
                declared.name,
                old.map(|m| m.version_id.as_str()).unwrap_or("新装"),
                declared.version_id
            );
            // 删旧文件 + 下载新版
            if let Some(o) = old {
                let of = dir.join(&o.path).join(&o.filename);
                if of.exists() {
                    std::fs::remove_file(&of)?;
                }
            }
            let dest = dir.join(&declared.path).join(&declared.filename);
            dl.download_to(&declared.url, &dest, Some(&declared.sha1))
                .await?;
        }
        new_lock.mods.push(declared);
        new_lock.mods.extend(resolved.transitive);
    }
    new_lock.mods.extend(local_mods);
    if changed == 0 {
        println!("全部 mod 已是最新");
        return Ok(());
    }
    new_lock.save(&dir)?;
    println!("已升级 {changed} 个 mod");
    Ok(())
}

/// 整合包更新检查：Modrinth 源按名称搜索项目对比版本；CurseForge 源提示手动
async fn update_modpack(dl: &Downloader, dir: &std::path::Path) -> Result<()> {
    let inst = Instance::load(dir)?;
    let Some(mp) = &inst.modpack else {
        anyhow::bail!("当前实例不是整合包安装的（mcv.toml 无 [modpack] 段）");
    };
    if mp.source != "modrinth" {
        anyhow::bail!(
            "CurseForge 整合包暂不支持自动升级检查，请到 CurseForge 网站手动下载新版 zip 重新安装"
        );
    }
    // 搜索项目（按名称）
    let url = format!(
        "https://api.modrinth.com/v2/search?query={}&facets=%5B%5B%22project_type%3Amodpack%22%5D%5D",
        urlencode(&mp.name)
    );
    let text = dl.get_text(&url).await?;
    let search: serde_json::Value = serde_json::from_str(&text)?;
    let slug = search["hits"][0]["slug"]
        .as_str()
        .context("Modrinth 搜不到该整合包项目")?;
    // 最新版本
    let vtext = dl
        .get_text(&format!(
            "https://api.modrinth.com/v2/project/{slug}/version"
        ))
        .await?;
    let versions: Vec<serde_json::Value> = serde_json::from_str(&vtext)?;
    let latest = versions
        .iter()
        .find(|v| v["version_number"].as_str().is_some())
        .context("没有版本信息")?;
    let latest_ver = latest["version_number"].as_str().unwrap_or("");
    if latest_ver == mp.version {
        println!("整合包已是最新（{}）", mp.version);
    } else {
        println!(
            "[可更新] {}: {} → {}（重新下载 zip 后 mcv install 安装）",
            mp.name, mp.version, latest_ver
        );
    }
    Ok(())
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b' ' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

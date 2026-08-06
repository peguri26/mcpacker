use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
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

    // 执行升级：重新 lock（范围仍为 *）
    let lock_count = lock.mods.len();
    let lock = Lock::load_or_new(&dir)?;
    let _ = lock_count;
    let _ = lock;
    anyhow::bail!("升级执行暂未实现，先 mcv lock 重新解析")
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

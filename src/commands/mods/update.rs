use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::Downloader;

/// Check or perform updates
pub async fn run(check: bool, target: Option<&str>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let lock = Lock::load_or_new(&dir)?;

    match target {
        Some("modpack") => {
            return update_modpack(&dl, &dir).await;
        }
        Some("mc") => {
            return update_mc(&dl, &dir, check).await;
        }
        Some("loader") => {
            return update_loader(&dl, &dir, check).await;
        }
        Some("mod") | None => {}
        Some(t) => {
            anyhow::bail!("unknown target: {t} (valid: mc / loader / mod / modpack)")
        }
    }

    if inst.instance.loader == "none" {
        anyhow::bail!("instance has no mod loader configured, no mods to update");
    }
    let vanilla = crate::mc::version::ensure_version(&dl, &inst.instance.minecraft, None).await?;
    let mc_version = vanilla.id.clone();
    let loader = inst.instance.loader.clone();

    let mut has_update = false;
    for m in &lock.mods {
        if !m.declared {
            continue;
        }
        // Respect the range the mod is declared with: otherwise `--check` advertises a
        // release the update itself would refuse to install.
        let range = inst
            .dependencies
            .get(&m.slug)
            .map(String::as_str)
            .unwrap_or("*");
        let latest =
            match crate::mc::modrinth::latest_matching(&dl, &m.slug, &loader, &mc_version, range)
                .await
            {
                Ok(v) => v,
                Err(_) => continue,
            };
        if latest != m.version_id {
            has_update = true;
            if check {
                crate::util::info(format!(
                    "[update available] {}: {} -> {}",
                    m.name, m.version_id, latest
                ));
            }
        }
    }
    if check {
        if !has_update {
            crate::util::info("all mods are up to date");
        }
        return Ok(());
    }

    let bak = dir.join("mcv.lock.bak");
    if lock.mods.iter().any(|m| m.declared) {
        std::fs::copy(dir.join("mcv.lock"), &bak).ok();
        crate::util::info("backed up current lockfile to mcv.lock.bak");
    }

    let plan = crate::mc::modsync::ModSync::plan_update(
        &dl,
        &dir,
        &inst,
        &lock,
        None,
        crate::mc::modsync::SideFilter::All,
    )
    .await?;

    if plan.updated_mods == 0 && plan.to_download.is_empty() {
        crate::util::info("all mods are up to date");
        return Ok(());
    }

    let report = crate::mc::modsync::ModSync::apply(&dl, &dir, &plan).await?;
    let del_note = if report.deleted > 0 {
        format!(" ({} obsolete files removed)", report.deleted)
    } else {
        String::new()
    };
    crate::util::info(format!(
        "updated {} mods ({} files downloaded, {} total active mods){del_note}",
        plan.updated_mods, report.downloaded, report.target_mod_count
    ));
    Ok(())
}

/// Modpack update checker
async fn update_modpack(dl: &Downloader, dir: &std::path::Path) -> Result<()> {
    let inst = Instance::load(dir)?;
    let Some(mp) = &inst.modpack else {
        anyhow::bail!("current instance was not installed from a modpack (no [modpack] section)");
    };
    if mp.source != "modrinth" {
        anyhow::bail!(
            "CurseForge modpacks cannot be updated automatically yet. Please download the latest zip from CurseForge manually."
        );
    }
    let url = format!(
        "https://api.modrinth.com/v2/search?query={}&facets=%5B%5B%22project_type%3Amodpack%22%5D%5D",
        urlencode(&mp.name)
    );
    let text = dl.get_text(&url).await?;
    let search: serde_json::Value = serde_json::from_str(&text)?;
    let slug = search["hits"][0]["slug"]
        .as_str()
        .context("modpack project not found on Modrinth")?;
    let vtext = dl
        .get_text(&format!(
            "https://api.modrinth.com/v2/project/{slug}/version"
        ))
        .await?;
    let versions: Vec<serde_json::Value> = serde_json::from_str(&vtext)?;
    let latest = versions
        .iter()
        .find(|v| v["version_number"].as_str().is_some())
        .context("no versions found")?;
    let latest_ver = latest["version_number"].as_str().unwrap_or("");
    if latest_ver == mp.version {
        crate::util::info(format!("modpack is up to date ({})", mp.version));
    } else {
        crate::util::info(format!(
            "[update available] {}: {} -> {} (download the new zip and run 'mcv install' to upgrade)",
            mp.name, mp.version, latest_ver
        ));
    }
    Ok(())
}

async fn update_mc(dl: &Downloader, dir: &std::path::Path, check: bool) -> Result<()> {
    let mut inst = Instance::load(dir)?;
    const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";
    let text = dl.get_text(MANIFEST_URL).await?;
    let manifest: crate::mc::manifest::VersionManifest =
        serde_json::from_str(&text).context("failed to parse version manifest")?;
    let latest_release = manifest.latest.release.clone();

    let current = &inst.instance.minecraft;
    if current == &latest_release {
        crate::util::info(format!(
            "Minecraft is already at latest release ({current})"
        ));
        return Ok(());
    }

    if check {
        crate::util::info(format!(
            "[update available] Minecraft: {current} -> {latest_release}"
        ));
        return Ok(());
    }

    let toml_path = dir.join("mcv.toml");
    let lock_path = dir.join("mcv.lock");
    std::fs::copy(&toml_path, dir.join("mcv.toml.bak")).ok();
    if lock_path.exists() {
        std::fs::copy(&lock_path, dir.join("mcv.lock.bak")).ok();
    }
    crate::util::info("backed up current mcv.toml and mcv.lock to .bak files");

    crate::util::info(format!(
        "updating Minecraft version: {current} -> {latest_release}..."
    ));
    inst.instance.minecraft = latest_release.clone();
    inst.save(dir)?;

    let vanilla = crate::mc::version::ensure_version(dl, &latest_release, None).await?;
    crate::util::info(format!("installed Minecraft {}", vanilla.id));

    if inst.instance.loader != "none" && !inst.dependencies.is_empty() {
        crate::util::info(format!(
            "re-resolving dependencies against Minecraft {}...",
            vanilla.id
        ));
        if let Err(e) = crate::commands::mods::lock::run(None).await {
            crate::util::warn(format!(
                "some mods might not yet be compatible with {latest_release}: {e:#}"
            ));
        } else {
            crate::util::info("dependencies locked successfully for new Minecraft version.");
        }
    }

    crate::util::info(format!(
        "Minecraft successfully updated to {latest_release}."
    ));
    Ok(())
}

async fn update_loader(dl: &Downloader, dir: &std::path::Path, check: bool) -> Result<()> {
    let mut inst = Instance::load(dir)?;
    let loader = &inst.instance.loader;
    if loader == "none" {
        anyhow::bail!("instance has no mod loader configured (loader = 'none')");
    }

    let vanilla = crate::mc::version::ensure_version(dl, &inst.instance.minecraft, None).await?;
    let mc = &vanilla.id;

    match loader.as_str() {
        "fabric" => {
            let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc}");
            let text = dl.get_text(&url).await?;
            let entries: Vec<serde_json::Value> = serde_json::from_str(&text)?;
            let latest = entries
                .first()
                .and_then(|e| e["loader"]["version"].as_str())
                .context("no Fabric loader versions found for this Minecraft version")?;

            let current_loader = inst.instance.loader_version.as_deref().unwrap_or("default");
            if current_loader == latest {
                crate::util::info(format!("Fabric loader is already at latest ({latest})"));
                return Ok(());
            }

            if check {
                crate::util::info(format!(
                    "[update available] Fabric loader: {current_loader} -> {latest}"
                ));
                return Ok(());
            }

            crate::util::info(format!(
                "updating Fabric loader: {current_loader} -> {latest}..."
            ));
            inst.instance.loader_version = Some(latest.to_string());
            inst.save(dir)?;
            crate::mc::fabric::ensure_installed(dl, mc, Some(latest)).await?;
            crate::util::info(format!("Fabric loader updated to {latest}."));
        }
        "neoforge" => {
            let latest = crate::mc::neoforge::latest_version_for_mc(dl, mc).await?;
            let current_loader = inst.instance.loader_version.as_deref().unwrap_or("default");
            if current_loader == latest {
                crate::util::info(format!("NeoForge is already at latest ({latest})"));
                return Ok(());
            }

            if check {
                crate::util::info(format!(
                    "[update available] NeoForge: {current_loader} -> {latest}"
                ));
                return Ok(());
            }

            crate::util::info(format!(
                "updating NeoForge: {current_loader} -> {latest}..."
            ));
            inst.instance.loader_version = Some(latest.clone());
            inst.save(dir)?;
            if dir.join("server.jar").exists() {
                // A dedicated server directory needs the server side installed (patched server
                // jar + launcher arguments), not just the client version JSON.
                crate::mc::neoforge::install_server(dl, dir, mc, Some(&latest)).await?;
            } else {
                crate::mc::neoforge::ensure_installed(dl, mc, Some(&latest)).await?;
            }
            crate::util::info(format!("NeoForge updated to {latest}."));
        }
        other => anyhow::bail!("unknown loader: {other}"),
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

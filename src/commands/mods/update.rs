use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::Downloader;

/// Check or perform updates
pub async fn run(check: bool, target: Option<&str>, json: bool) -> Result<()> {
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

    // Updating mods *is* `mcv lock --upgrade` plus `mcv sync`: one resolver, uv's name for it.
    let target = crate::mc::resolve::Target {
        minecraft: inst.instance.minecraft.clone(),
        loader: inst.instance.loader.clone(),
        prerelease: crate::mc::resolve::Prerelease::IfNecessary,
        exclude_newer: None,
        upgrade: crate::mc::resolve::Upgrade::All,
        with_dependencies: true,
    };
    let plan = crate::commands::mods::lock::plan_for(
        &dir,
        &inst,
        &lock,
        &target,
        crate::mc::index::Budget::default(),
    )
    .await?;

    if check {
        crate::commands::mods::lock::report(&plan, &target, json);
        if !json {
            let moved = plan
                .changes
                .iter()
                .filter(|c| !matches!(c, crate::mc::resolve::Change::Kept(_)))
                .count();
            match moved {
                0 => crate::util::info("all mods are up to date"),
                // A query, not a gate: `mcv lock --check` is what CI should use for consistency.
                n => crate::util::info(format!("{n} mod(s) can be updated (run 'mcv update')")),
            }
        }
        return Ok(());
    }

    crate::commands::mods::lock::report(&plan, &target, false);
    if !plan.complete {
        anyhow::bail!("mcv.lock was left unchanged");
    }

    // Do not publish a new lock (or claim success) if any selected file cannot be
    // repaired. ModSync applies the candidate and saves it after downloads succeed.
    let prepared =
        crate::commands::mods::lock::prepare_lock(&dir, &inst, lock.clone(), &plan, &target)
            .await?;
    let sync_plan = crate::mc::modsync::ModSync::plan_sync(
        &dir,
        &prepared,
        crate::mc::modsync::SideFilter::All,
    )?;
    let report = apply_upgrade(&dl, &dir, &lock, &sync_plan).await?;
    let del_note = if report.deleted > 0 {
        format!(" ({} obsolete files removed)", report.deleted)
    } else {
        String::new()
    };
    let reused_note = match report.reused {
        0 => String::new(),
        n => format!(", {n} reused from the resolver cache"),
    };
    crate::util::info(format!(
        "updated mods: locked {} total active mods ({} files downloaded{reused_note}){del_note}",
        report.target_mod_count, report.downloaded
    ));
    Ok(())
}

async fn apply_upgrade(
    dl: &Downloader,
    dir: &std::path::Path,
    old: &Lock,
    plan: &crate::mc::modsync::SyncPlan,
) -> Result<crate::mc::modsync::SyncReport> {
    plan.ensure_repairable()?;
    if old.mods.iter().any(|m| m.declared) {
        use crate::server_pack::utils::checked_destination;
        use std::path::Path;
        let original = checked_destination(dir, Path::new("mcv.lock"))?;
        let backup = checked_destination(dir, Path::new("mcv.lock.bak"))?;
        let mut staged = tempfile::NamedTempFile::new_in(dir)?;
        std::io::copy(&mut std::fs::File::open(original)?, staged.as_file_mut())?;
        staged.as_file().sync_all()?;
        staged.persist(backup)?;
        crate::util::info("backed up current lockfile to mcv.lock.bak");
    }
    crate::mc::modsync::ModSync::apply(dl, dir, plan).await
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
    let inst = Instance::load(dir)?;
    let text = dl.get_text(crate::mc::version::MANIFEST_URL).await?;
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
            "[update available] Minecraft: {current} -> {latest_release} (run 'mcv update --target mc')"
        ));
        return Ok(());
    }

    crate::util::info(format!(
        "updating Minecraft version: {current} -> {latest_release}..."
    ));
    // Delegate to the pin path: it updates the declaration and refuses to write a lock that still
    // has blockers, instead of the old "warn and leave a half-updated instance" behaviour.
    let opts = crate::commands::mods::pin::Options {
        mc: &latest_release,
        loader: None,
        lock: true,
        dry_run: false,
        prerelease: "if-necessary",
        exclude_newer: None,
        json: false,
    };
    crate::commands::mods::pin::run(&opts).await
}

async fn update_loader(dl: &Downloader, dir: &std::path::Path, check: bool) -> Result<()> {
    if dir.join(crate::server_pack::launch::FILE).exists() {
        anyhow::bail!("This is a managed server; use mcvx init --loader-version <version>");
    }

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
            crate::mc::neoforge::ensure_installed(dl, mc, Some(&latest)).await?;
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lock::LockedMod;
    use crate::mc::modsync::{ModSync, SideFilter};

    #[tokio::test]
    async fn upgrade_with_unrepairable_file_preserves_the_previous_lock() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let old = Lock::new("1.21.1", "");
        old.save(dir).unwrap();
        let original = std::fs::read(dir.join("mcv.lock")).unwrap();
        let mut new = old.clone();
        new.mods.push(LockedMod {
            slug: "local".into(),
            project_id: "".into(),
            version_id: "".into(),
            version_number: "".into(),
            name: "local".into(),
            filename: "missing.jar".into(),
            sha1: "".into(),
            url: "".into(),
            fallback_urls: Vec::new(),
            size: 0,
            path: "mods".into(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".into(),
            client_env: None,
            server_env: None,
        });
        let plan = ModSync::plan_sync(dir, &new, SideFilter::All).unwrap();
        assert!(plan.to_download.is_empty() && plan.to_delete.is_empty());
        assert!(!plan.unrepairable.is_empty());
        let dl = Downloader::new(&Config::default());
        assert!(apply_upgrade(&dl, dir, &old, &plan).await.is_err());
        assert_eq!(std::fs::read(dir.join("mcv.lock")).unwrap(), original);
        assert!(!dir.join("mcv.lock.bak").exists());
    }
}

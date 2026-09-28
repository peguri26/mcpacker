use std::path::PathBuf;

use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::modsync::{ModSync, SideFilter};
use crate::net::download::Downloader;
use crate::util;

pub async fn run(target: String, r#type: Option<&str>, no_deps: bool, no_save: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let mut inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // Local file: copy into corresponding subdir + record in lock (not in toml)
    let p = PathBuf::from(&target);
    if p.exists() {
        // The type names are singular on the CLI; Minecraft's directories are plural
        let subdir = match r#type {
            Some("resourcepack") | Some("resourcepacks") => "resourcepacks",
            Some("shader") | Some("shaderpack") | Some("shaderpacks") => "shaderpacks",
            _ => "mods",
        };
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

    // Online slug via Modrinth
    let lock = Lock::load_or_new(&dir)?;
    let version_range = "*";

    let plan = ModSync::plan_add(
        &dl,
        &dir,
        &inst,
        Some(&lock),
        &target,
        r#type,
        version_range,
        no_deps,
        SideFilter::All,
    )
    .await?;

    // Record in mcv.toml [dependencies], under the canonical slug: `mcv add AANobbMI` must not
    // store the project id, or later reachability checks (remove/relock) cannot match the lock.
    if !no_save {
        let slug = plan.declared_slug.clone().unwrap_or_else(|| target.clone());
        inst.dependencies.insert(slug.clone(), "*".to_string());
        inst.save(&dir)?;
        // plan_add marked `declared` before the toml write; keep the lock consistent with it
        if slug != target {
            crate::util::info(format!("resolved '{target}' to '{slug}'"));
        }
    }

    let report = ModSync::apply(&dl, &dir, &plan).await?;

    let del_note = if report.deleted > 0 {
        format!(" ({} obsolete files removed)", report.deleted)
    } else {
        String::new()
    };

    crate::util::info(format!(
        "added mod '{target}' ({} files downloaded, {} total active mods){del_note}",
        report.downloaded, report.target_mod_count
    ));

    Ok(())
}

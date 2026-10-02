use std::path::PathBuf;

use anyhow::{Context, Result, bail};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::index::{self, Budget, MetadataCache};
use crate::mc::modsync::{ModSync, SideFilter};
use crate::mc::resolve::{Declared, Prerelease, Target, Upgrade};
use crate::net::download::Downloader;
use crate::util;

pub async fn run(
    target: String,
    r#type: Option<&str>,
    no_deps: bool,
    no_save: bool,
    no_fetch: bool,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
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
            version_number: String::new(),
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

    // Online slug: solve the whole declaration (existing mods plus this one) through the same
    // resolver `mcv lock` uses, so adding a mod that cannot follow produces the same derivation
    // instead of a one-off error. Nothing is written until the plan is complete.
    let cache = MetadataCache::new();
    let entry = match index::project_meta(&dl, &cache, &target).await {
        Ok(entry) => entry,
        Err(e) => bail!("'{target}' is not in the index (Modrinth): {e}"),
    };
    let slug = entry.slug.clone();
    if slug != target {
        crate::util::info(format!("resolved '{target}' to '{slug}'"));
    }

    let mut declared_inst = inst.clone();
    declared_inst.dependencies.insert(slug.clone(), "*".to_string());

    let lock = Lock::load_or_new(&dir)?;
    let target_spec = Target {
        minecraft: inst.instance.minecraft.clone(),
        loader: inst.instance.loader.clone(),
        prerelease: Prerelease::IfNecessary,
        exclude_newer: None,
        upgrade: Upgrade::None,
        with_dependencies: !no_deps,
    };
    let declared: Vec<Declared> = declared_inst
        .dependencies
        .iter()
        .map(|(slug, range)| Declared {
            project: slug.clone(),
            requirement: super::lock::parse_requirement(range),
        })
        .collect();

    let installed = index::installed_facts(&dir, &lock);
    let budget = match no_fetch {
        true => Budget::cached_only(),
        false => Budget::default(),
    };
    let resolution =
        index::solve(&dl, &cache, &target_spec, &declared, &lock, installed, budget).await?;
    let mut plan = crate::mc::plan::TargetPlan::new(
        &lock,
        resolution,
        &target_spec,
        super::lock::instance_side(&dir),
    );
    super::lock::report(&plan, &target_spec, false);
    if !plan.complete {
        bail!("'{slug}' was not added");
    }

    // `--no-save` means "install it, do not declare it": the entry must not claim to be declared,
    // or the next `lock --check` would call the lock stale.
    if no_save {
        for m in &mut plan.mods {
            if m.names(&slug) {
                m.declared = false;
            }
        }
    }

    if !no_save {
        declared_inst.save(&dir)?;
    }

    // One writer for the lockfile, shared with `mcv lock` and `mcv pin --lock`.
    crate::commands::mods::lock::write_lock(&dir, &declared_inst, lock, &plan, &target_spec).await?;

    // Materialize the files: plan_sync also removes what this lock superseded.
    let lock = Lock::load(&dir)?;
    let sync_plan = ModSync::plan_sync(&dir, &lock, SideFilter::All)?;
    let report = ModSync::apply(&dl, &dir, &sync_plan).await?;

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
        "added mod '{slug}' ({} files downloaded{reused_note}, {} total active mods){del_note}",
        report.downloaded, report.target_mod_count
    ));
    Ok(())
}

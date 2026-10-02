use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::index::{self, Budget, MetadataCache};
use crate::mc::modsync::{ModSync, SideFilter};
use crate::mc::modrinth;
use crate::mc::resolve::{Declared, Prerelease, Target, Upgrade};
use crate::net::download::Downloader;
use crate::util;

/// A jar handed over directly, and what a registry says about its bytes.
struct LocalJar {
    /// Where it now lives inside the instance: the fingerprints are computed from these bytes, so
    /// the path travels with the entry rather than being rebuilt from its parts.
    path: PathBuf,
    /// The name it keeps inside the instance. The bytes are already here, so renaming them to the
    /// registry's convention would only force a pointless re-download.
    filename: String,
    subdir: String,
    sha1: String,
    /// The published version these bytes are, when a registry claims them.
    identified: Option<(index::CachedProject, modrinth::Version)>,
}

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
    let cache = MetadataCache::new();
    let target_spec = Target {
        minecraft: inst.instance.minecraft.clone(),
        loader: inst.instance.loader.clone(),
        prerelease: Prerelease::IfNecessary,
        exclude_newer: None,
        upgrade: Upgrade::None,
        with_dependencies: !no_deps,
    };

    // A path with a file behind it is a local install; anything else is a registry slug.
    let mut local = copy_local(&dir, &target, r#type)?;
    if let Some(jar) = local.as_mut() {
        if no_fetch {
            util::info(format!("not identifying {}: --no-fetch", jar.filename));
        } else {
            jar.identified = identify(&dl, &cache, jar, Some(&target_spec)).await;
        }
        // Nobody publishes these bytes: the lock entry is the only record of the file, and the
        // dependency graph simply has a hole where it is.
        if jar.identified.is_none() {
            record_local(&dir, jar)?;
            util::info(format!("added local file: {}", jar.filename));
            return Ok(());
        }
    }

    // Online slug: solve the whole declaration (existing mods plus this one) through the same
    // resolver `mcv lock` uses, so adding a mod that cannot follow produces the same derivation
    // instead of a one-off error. Nothing is written until the plan is complete.
    let lock = Lock::load_or_new(&dir)?;

    // These exact bytes are already installed under another name. Two jars holding one mod id is
    // what a loader reports as a duplicate at startup, so the copy is undone rather than recorded.
    if let Some(jar) = &local
        && let Some(existing) = lock
            .mods
            .iter()
            .find(|m| !m.sha1.is_empty() && m.sha1 == jar.sha1)
    {
        if existing.path != jar.subdir || existing.filename != jar.filename {
            std::fs::remove_file(dir.join(&jar.subdir).join(&jar.filename)).ok();
        }
        util::info(format!(
            "{} is already installed as {}",
            jar.filename, existing.filename
        ));
        return Ok(());
    }
    let project = match &local {
        Some(jar) => jar
            .identified
            .as_ref()
            .expect("a local jar without an identified version returned above")
            .0
            .clone(),
        None => {
            let (source, key) = crate::mc::source::parse_project(&target);
            let entry = match index::project_meta(&dl, &cache, &key, Some(&target_spec)).await {
                Ok(entry) => entry,
                Err(e) => bail!("'{target}' is not in the index ({}): {e}", source.as_str()),
            };
            if entry.slug != key {
                util::info(format!("resolved '{target}' to '{}'", entry.slug));
            }
            entry
        }
    };
    // The declaration is written in the key a lock entry answers to, which for a non-default
    // registry is the qualified one: `jei` alone means Modrinth, and this project is not that.
    let declared_key = crate::mc::source::qualify(
        crate::mc::source::parse_project(&project.project_id).0,
        &project.slug,
    );
    let slug = project.slug.clone();

    let mut declared_inst = inst.clone();
    declared_inst
        .dependencies
        .insert(declared_key, "*".to_string());

    let already_locked = lock.mods.iter().any(|m| m.names(&slug));

    // The version the user handed over is the version to keep: showing it to the resolver as the
    // current lock is what stops the minimum-change rule from moving the project to whatever is
    // newest and leaving the file they chose as a superseded one.
    let mut solve_lock = lock.clone();
    if let Some(jar) = &local {
        let version = &jar
            .identified
            .as_ref()
            .expect("checked above")
            .1;
        if !fits_target(version, &target_spec) {
            util::warn(format!(
                "{} is {} for {} / {}, which this instance ({} / {}) does not run; the resolution will pick another version",
                jar.filename,
                version.version_number,
                version.game_versions.join(" "),
                version.loaders.join(" "),
                target_spec.minecraft,
                target_spec.loader,
            ));
        }
        solve_lock
            .mods
            .push(locked_from_version(&project, version, jar));
    }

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
    let resolution = index::solve(
        &dl,
        &cache,
        &target_spec,
        &declared,
        &solve_lock,
        installed,
        budget,
    )
    .await?;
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

    // `--no-save` means "install it, do not declare it", and a file the user handed over is the
    // same thing when the project is not already declared — the entry must not claim to be
    // declared, or the next `lock --check` would call the lock stale. A project that *is* declared
    // stays declared: the user asked for it in `mcv.toml`, not for these particular bytes.
    let local_new = local.as_ref().is_some_and(|_| !inst.dependencies.contains_key(&slug));
    let install_only = no_save || local_new;
    for m in &mut plan.mods {
        if !m.names(&slug) {
            continue;
        }
        if install_only {
            m.declared = false;
        }
        // The file keeps the name it arrived under: the bytes are already here, and renaming
        // them to the registry's convention would only force a pointless re-download. An entry
        // the lock already had keeps its own name — a second copy of an installed jar is not
        // the entry that owns it.
        if let Some(jar) = &local
            && !already_locked
        {
            m.filename = jar.filename.clone();
            m.path = jar.subdir.clone();
        }
    }

    if !install_only {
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
    let what = match &local {
        Some(jar) => {
            let version = &jar.identified.as_ref().expect("checked above").1;
            format!("{} as '{slug}' {}", jar.filename, version.version_number)
        }
        None => format!("mod '{slug}'"),
    };
    crate::util::info(format!(
        "added {what} ({} files downloaded{reused_note}, {} total active mods){del_note}",
        report.downloaded, report.target_mod_count
    ));
    Ok(())
}

/// Copy a path the user pointed at into the instance; `Ok(None)` when the argument was not a file.
fn copy_local(dir: &Path, target: &str, r#type: Option<&str>) -> Result<Option<LocalJar>> {
    let p = PathBuf::from(target);
    if !p.exists() {
        return Ok(None);
    }
    // The type names are singular on the CLI; Minecraft's directories are plural
    let subdir = match r#type {
        Some("resourcepack") | Some("resourcepacks") => "resourcepacks",
        Some("shader") | Some("shaderpack") | Some("shaderpacks") => "shaderpacks",
        _ => "mods",
    };
    let filename = p
        .file_name()
        .context("invalid file name")?
        .to_string_lossy()
        .to_string();
    let dest = dir.join(subdir).join(&filename);
    std::fs::create_dir_all(dest.parent().unwrap_or(dir))?;
    std::fs::copy(&p, &dest)?;
    let sha1 = util::sha1_file(&dest)?;
    Ok(Some(LocalJar {
        path: dest,
        filename,
        subdir: subdir.to_string(),
        sha1,
        identified: None,
    }))
}

/// Ask a registry what these bytes are.
///
/// A miss is an answer, not a failure: nobody claiming a hash is normal for a jar built locally,
/// and the honest response is to say so and keep the file as a local entry.
async fn identify(
    dl: &Downloader,
    cache: &MetadataCache,
    jar: &LocalJar,
    target: Option<&Target>,
) -> Option<(index::CachedProject, modrinth::Version)> {
    match modrinth::version_by_hash(dl, &jar.sha1).await {
        Ok(Some(version)) => return finish_identification(dl, cache, jar, version, target).await,
        Ok(None) => {}
        Err(e) => {
            util::warn(format!(
                "could not identify {} on Modrinth: {e:#}",
                jar.filename
            ));
        }
    }

    // Modrinth does not know these bytes. CurseForge might — its lookup exists on its own API
    // alone, so it is asked only when that route is the one in use.
    if dl.curseforge.route == crate::mc::source::Route::Official {
        match std::fs::read(&jar.path) {
            Ok(bytes) => {
                match crate::mc::curseforge::identify_by_bytes(dl, &bytes, &jar.sha1).await {
                    Ok(Some(version)) => {
                        return finish_identification(dl, cache, jar, version, target).await;
                    }
                    Ok(None) => {}
                    Err(e) => util::warn(format!(
                        "could not identify {} on CurseForge: {e:#}",
                        jar.filename
                    )),
                }
            }
            Err(e) => util::warn(format!(
                "could not read {}: {e:#} (kept as a local file)",
                jar.path.display()
            )),
        }
    }

    util::info(format!(
        "{} is not published on the registries this install can read; recorded as a local file",
        jar.filename
    ));
    None
}

/// Finish identifying: name the project whose metadata the version belongs to.
async fn finish_identification(
    dl: &Downloader,
    cache: &MetadataCache,
    jar: &LocalJar,
    version: modrinth::Version,
    target: Option<&Target>,
) -> Option<(index::CachedProject, modrinth::Version)> {
    let source = crate::mc::source::parse_project(&version.project_id).0;
    match index::project_meta(dl, cache, &version.project_id, target).await {
        Ok(project) => {
            util::info(format!(
                "{} is {} {} ({})",
                jar.filename,
                project.slug,
                version.version_number,
                source.as_str(),
            ));
            Some((project, version))
        }
        // The hash is known but the project cannot be read: an index problem, and the entry stays
        // local rather than half-identified.
        Err(e) => {
            util::warn(format!(
                "could not read the project behind {}: {e:#} (kept as a local file)",
                jar.filename
            ));
            None
        }
    }
}

/// Whether the version the user handed over can run on this instance at all.
///
/// Worth saying out loud, because the alternative is a resolution that quietly picks another
/// version and leaves the file they chose behind as a superseded one.
fn fits_target(version: &modrinth::Version, target: &Target) -> bool {
    let mc_ok = version
        .game_versions
        .iter()
        .any(|g| g == &target.minecraft);
    let loader_ok = target.loader == "none"
        || target.loader.is_empty()
        || version.loaders.iter().any(|l| l == &target.loader);
    mc_ok && loader_ok
}

/// The lock entry that says "this exact version is already here", for the resolver's current lock.
fn locked_from_version(
    project: &index::CachedProject,
    version: &modrinth::Version,
    jar: &LocalJar,
) -> LockedMod {
    let file = version
        .files
        .iter()
        .find(|f| f.primary)
        .or_else(|| version.files.first());
    LockedMod {
        slug: project.slug.clone(),
        project_id: project.project_id.clone(),
        version_id: version.id.clone(),
        version_number: version.version_number.clone(),
        name: version.name.clone(),
        filename: jar.filename.clone(),
        sha1: jar.sha1.clone(),
        url: file.map(|f| f.url.clone()).unwrap_or_default(),
        size: file.map(|f| f.size).unwrap_or(0),
        path: jar.subdir.clone(),
        declared: false,
        dependencies: Vec::new(),
        side: "both".to_string(),
    }
}

/// Record a file nobody published: the lock entry is its only record.
///
/// Adding the same file twice replaces its entry instead of stacking a second one on the same
/// destination, which would make `sync` and `verify` fight over which hash that path should have.
fn record_local(dir: &Path, jar: &LocalJar) -> Result<()> {
    let mut lock = Lock::load_or_new(dir)?;
    let entry = LockedMod {
        slug: jar.filename.clone(),
        project_id: String::new(),
        version_id: String::new(),
        version_number: String::new(),
        name: String::new(),
        filename: jar.filename.clone(),
        sha1: jar.sha1.clone(),
        url: String::new(),
        size: 0,
        path: jar.subdir.clone(),
        declared: false,
        dependencies: Vec::new(),
        side: "both".to_string(),
    };
    match lock
        .mods
        .iter_mut()
        .find(|m| m.path == entry.path && m.filename == entry.filename)
    {
        Some(existing) => *existing = entry,
        None => lock.mods.push(entry),
    }
    lock.save(dir)?;
    Ok(())
}

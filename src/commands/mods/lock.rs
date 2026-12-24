use std::path::Path;

use anyhow::{Result, bail};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::index::{self, Budget, MetadataCache};
use crate::mc::modsync::{ModSync, SideFilter};
use crate::mc::plan::{Level, LockState, SolveRequest, TargetPlan, lock_state};
use crate::mc::resolve::{Declared, Prerelease, Requirement, Target, Upgrade};
use crate::net::download::Downloader;

/// Arguments shared by `mcv lock` and `mcv pin --lock`.
pub struct Options<'a> {
    pub check: bool,
    pub upgrade: bool,
    pub upgrade_package: Option<&'a str>,
    pub prerelease: &'a str,
    /// `--exclude-newer <YYYY-MM-DD>`: hide versions published after this date.
    pub exclude_newer: Option<&'a str>,
    pub force: bool,
    /// `--no-fetch`: read no candidate jars, resolving from cached facts alone.
    pub no_fetch: bool,
    pub json: bool,
}

/// Resolve dependencies for the instance target and write `mcv.lock`.
///
/// Named after uv: `--check` answers "is the lock still up to date" offline, and `--upgrade` /
/// `--upgrade-package` are the only things that move a version the lock already pinned.
pub async fn run(opts: &Options<'_>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let lock = Lock::load_or_new(&dir)?;
    let prerelease = parse_prerelease(opts.prerelease)?;
    let request = SolveRequest {
        prerelease: Some(prerelease),
        exclude_newer: opts.exclude_newer.map(str::to_string),
    };

    if opts.check {
        if opts.upgrade || opts.upgrade_package.is_some() {
            bail!("--check cannot be combined with --upgrade / --upgrade-package");
        }
        return check(&inst, &lock, &request, opts.json);
    }

    solve_and_write(&dir, &inst, lock, prerelease, opts).await
}

/// `uv lock --check`: entirely offline, and **a newly released mod version does not make a lock
/// stale** — only the declaration, the constraints, and the solve inputs do.
fn check(inst: &Instance, lock: &Lock, request: &SolveRequest, json: bool) -> Result<()> {
    let state = lock_state(inst, lock, request);
    // Read through the same route chooser the client uses, so the report cannot disagree with it.
    let cfg = Config::load()?;
    let access = crate::net::download::CurseForgeAccess::from_config(&cfg);
    let drift = crate::mc::plan::route_drift(lock, &crate::mc::source::route_specs(access.route));
    let (exit_ok, reason) = match &state {
        LockState::Current => (true, String::new()),
        LockState::Stale(reason) => (false, reason.clone()),
        LockState::Unverifiable(reason) => (false, reason.clone()),
    };
    if json {
        let mut value = match &state {
            LockState::Current => serde_json::json!({ "state": "current" }),
            LockState::Stale(reason) => {
                serde_json::json!({ "state": "stale", "reason": reason })
            }
            LockState::Unverifiable(reason) => {
                serde_json::json!({ "state": "unverifiable", "reason": reason })
            }
        };
        if let Some(drift) = &drift {
            value["route_drift"] = serde_json::json!(drift);
        }
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        match &state {
            LockState::Current => crate::util::info("mcv.lock is up to date with mcv.toml"),
            LockState::Stale(_) => crate::util::error(&reason),
            LockState::Unverifiable(_) => crate::util::warn(format!("cannot verify: {reason}")),
        }
        if let Some(drift) = &drift {
            crate::util::warn(drift);
        }
    }
    if exit_ok {
        Ok(())
    } else {
        bail!("mcv.lock cannot be trusted as it stands (run 'mcv lock')")
    }
}

/// Solve for `target` and build the plan. No writes, no side effects.
pub async fn plan_for(
    dir: &Path,
    inst: &Instance,
    lock: &Lock,
    target: &Target,
    budget: Budget,
) -> Result<TargetPlan> {
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let declared: Vec<Declared> = inst
        .dependencies
        .iter()
        .map(|(slug, range)| Declared {
            project: slug.clone(),
            requirement: parse_requirement(range),
        })
        .collect();

    let cache = MetadataCache::new();
    let installed = index::installed_facts(dir, lock);
    let resolution = index::solve(&dl, &cache, target, &declared, lock, installed, budget).await?;
    Ok(TargetPlan::new(
        lock,
        resolution,
        target,
        instance_side(dir),
    ))
}

/// Solve, report, and write `mcv.lock` when the resolution is complete (or `--force`).
pub async fn solve_and_write(
    dir: &Path,
    inst: &Instance,
    lock: Lock,
    prerelease: Prerelease,
    opts: &Options<'_>,
) -> Result<()> {
    if inst.instance.loader == "none" && !inst.dependencies.is_empty() {
        bail!("instance has no mod loader configured, no mods to lock");
    }
    let target = Target {
        minecraft: inst.instance.minecraft.clone(),
        loader: inst.instance.loader.clone(),
        prerelease,
        exclude_newer: opts.exclude_newer.map(str::to_string),
        upgrade: upgrade_from(opts),
        with_dependencies: true,
    };

    // Entries nothing declares (local files, `--no-save` adds, modpack installs) exist only in the
    // lockfile, so a re-lock has to carry them over instead of rebuilding from mcv.toml alone.
    let plan = plan_for(dir, inst, &lock, &target, budget_of(opts)).await?;

    report(&plan, &target, opts.json);
    if !plan.complete && !opts.force {
        bail!("mcv.lock was left unchanged");
    }

    write_lock(dir, inst, lock, &plan, &target).await?;
    let written = Lock::load(dir)
        .map(|l| l.mods.len())
        .unwrap_or(plan.mods.len());
    crate::util::info(format!("locked {written} mods"));
    Ok(())
}

/// Write the lockfile for a completed plan.
///
/// Shared by `mcv lock`, `mcv pin --lock` and `mcv add`: installs the Minecraft version if needed,
/// then writes `[minecraft]`, `[solve]`, the mods, the carried-over entries and the superseded
/// record in one pass.
pub async fn write_lock(
    dir: &Path,
    inst: &Instance,
    lock: Lock,
    plan: &TargetPlan,
    target: &Target,
) -> Result<()> {
    prepare_lock(dir, inst, lock, plan, target).await?.save(dir)
}

/// Prepare the resolution without publishing it. An operation that also changes the
/// installed files must validate and apply its sync plan before replacing the old lock.
pub(super) async fn prepare_lock(
    dir: &Path,
    inst: &Instance,
    mut lock: Lock,
    plan: &TargetPlan,
    target: &Target,
) -> Result<Lock> {
    // Entries nothing declares (local files, `--no-save` adds, modpack installs) exist only in the
    // lockfile, so a re-lock has to carry them over instead of rebuilding from mcv.toml alone.
    let carried = ModSync::unmanaged_entries(inst, &lock);

    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let vanilla = crate::mc::version::ensure_version(&dl, &target.minecraft, None).await?;
    lock.minecraft.id = vanilla.id.clone();
    lock.minecraft.sha1 = vanilla
        .downloads
        .client
        .as_ref()
        .map(|c| c.sha1.clone())
        .unwrap_or_default();

    let mut mods = plan.mods.clone();
    for entry in carried {
        if !mods
            .iter()
            .any(|m| m.is_same_project(&entry) || m.filename == entry.filename)
        {
            mods.push(entry);
        }
    }
    // Record what the new lock no longer owns *before* overwriting the old entries, otherwise the
    // superseded files become untracked local jars and are never cleaned up again.
    lock.superseded = crate::mc::plan::superseded_entries(&lock, &mods);
    // Which route answered is a property of this installation, so the command layer fills it in:
    // `Source::capabilities` describes what each route *can* answer, and this records what actually
    // did, which is what makes an inherited lock reviewable.
    let mut solve = plan.solve.clone();
    solve.routes = crate::mc::source::route_specs(dl.curseforge.route);
    lock.solve = Some(solve);
    lock.mods = mods;
    lock.validate(dir)?;
    Ok(lock)
}

/// Print the plan: uv-style derivations for blockers, one line per change.
pub fn report(plan: &TargetPlan, target: &Target, json: bool) {
    if json {
        match serde_json::to_string_pretty(&plan.json(target)) {
            Ok(text) => println!("{text}"),
            Err(e) => crate::util::error(format!("failed to render json: {e}")),
        }
        return;
    }
    for line in &plan.lines {
        match line.level {
            Level::Info => crate::util::info(&line.text),
            Level::Warning => crate::util::warn(&line.text),
            Level::Error => crate::util::error(&line.text),
        }
    }
}

/// What this invocation may spend to read the versions it selected.
///
pub fn budget_of(opts: &Options<'_>) -> Budget {
    match opts.no_fetch {
        true => Budget::cached_only(),
        false => Budget::default(),
    }
}

pub fn parse_prerelease(name: &str) -> Result<Prerelease> {
    match name {
        "if-necessary" => Ok(Prerelease::IfNecessary),
        "allow" => Ok(Prerelease::Allow),
        "disallow" => Ok(Prerelease::Disallow),
        other => bail!("unknown prerelease policy: {other} (if-necessary / allow / disallow)"),
    }
}

/// A declared value in `mcv.toml [dependencies]` is a prefix range (`0.8`) or `*`.
pub fn parse_requirement(range: &str) -> Requirement {
    let range = range.trim();
    if range.is_empty() || range == "*" {
        Requirement::Any
    } else {
        Requirement::Range(range.to_string())
    }
}

/// Translate the command-line flags into the solver's upgrade input.
pub fn upgrade_from(opts: &Options<'_>) -> Upgrade {
    if opts.upgrade {
        Upgrade::All
    } else if let Some(slug) = opts.upgrade_package {
        Upgrade::Packages(vec![slug.to_string()])
    } else {
        Upgrade::None
    }
}

/// The lock is universal; this only decides which side-specific findings get reported.
pub fn instance_side(dir: &Path) -> SideFilter {
    if dir.join("server.jar").exists() {
        SideFilter::ServerOnly
    } else {
        SideFilter::All
    }
}

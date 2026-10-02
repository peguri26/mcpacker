//! `mcv pin` — declare which Minecraft version and loader this instance runs, like
//! `uv python pin`. It only edits `mcv.toml`; `--lock` additionally resolves, and `--dry-run`
//! reports what a target change would cost without writing anything.

use anyhow::{Context, Result};

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::manifest::{VersionManifest, resolve_version};
use crate::mc::plan::declaration_delta;
use crate::mc::resolve::{Target, Upgrade};
use crate::net::download::Downloader;

pub struct Options<'a> {
    pub mc: &'a str,
    pub loader: Option<&'a str>,
    pub lock: bool,
    pub dry_run: bool,
    pub prerelease: &'a str,
    pub exclude_newer: Option<&'a str>,
    pub json: bool,
}

pub async fn run(opts: &Options<'_>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let prerelease = super::lock::parse_prerelease(opts.prerelease)?;

    let target = Target {
        minecraft: canonical_mc(&dl, opts.mc).await?,
        loader: opts
            .loader
            .map(str::to_string)
            .unwrap_or_else(|| inst.instance.loader.clone()),
        prerelease,
        exclude_newer: opts.exclude_newer.map(str::to_string),
        upgrade: Upgrade::None,
        with_dependencies: true,
    };

    if opts.dry_run {
        let lock = Lock::load_or_new(&dir)?;
        let plan = super::lock::plan_for(
            &dir,
            &inst,
            &lock,
            &target,
            crate::mc::index::Budget::default(),
        )
        .await?;
        super::lock::report(&plan, &target, opts.json);
        return match plan.complete {
            true => Ok(()),
            false => anyhow::bail!("nothing was written"),
        };
    }

    // The declaration is the only thing that changes here, so a pin that changes nothing is a
    // no-op rather than a re-resolution.
    match declaration_delta(&inst, &target) {
        Some(updated) => {
            std::fs::copy(dir.join("mcv.toml"), dir.join("mcv.toml.bak")).ok();
            if dir.join("mcv.lock").exists() {
                std::fs::copy(dir.join("mcv.lock"), dir.join("mcv.lock.bak")).ok();
            }
            updated.save(&dir)?;
            crate::util::info(format!(
                "pinned minecraft {} ({})",
                target.minecraft, target.loader
            ));
        }
        None => crate::util::info(format!(
            "already pinned to minecraft {} ({})",
            target.minecraft, target.loader
        )),
    }

    if opts.lock {
        let inst = Instance::load(&dir)?;
        let lock = Lock::load_or_new(&dir)?;
        let lock_opts = super::lock::Options {
            check: false,
            upgrade: false,
            upgrade_package: None,
            prerelease: opts.prerelease,
            exclude_newer: opts.exclude_newer,
            force: false,
            no_fetch: false,
            json: opts.json,
        };
        super::lock::solve_and_write(&dir, &inst, lock, prerelease, &lock_opts).await?;
    } else {
        crate::util::info("mcv.lock is now out of date (run 'mcv lock')");
    }
    Ok(())
}

/// Turn `latest-release`, a range like `26.x`, or a version id into a concrete version id.
///
/// Only the version manifest is fetched — no client jar, no libraries — so pinning stays cheap.
async fn canonical_mc(dl: &Downloader, spec: &str) -> Result<String> {
    let text = dl
        .get_text(crate::mc::version::MANIFEST_URL)
        .await
        .context("failed to fetch the Minecraft version manifest")?;
    let manifest: VersionManifest =
        serde_json::from_str(&text).context("failed to parse version manifest")?;
    let version = resolve_version(&manifest, spec, None)
        .with_context(|| format!("unknown Minecraft version: {spec}"))?;
    Ok(version.id.clone())
}

use anyhow::{Context, Result, bail};

use crate::auth;
use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::core::paths;
use crate::launch::{self, AuthInfo};
use crate::mc::assets;
use crate::net::download::Downloader;
use crate::util;

pub async fn run(
    offline: bool,
    account: Option<&str>,
    username: Option<&str>,
    log_level: Option<&str>,
) -> Result<()> {
    if !offline && username.is_some() {
        bail!("--username can only be used with --offline mode");
    }
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;

    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);
    let log_level = crate::logfilter::resolve(log_level, &cfg.log_level)?;

    // 1. Ensure vanilla version is installed
    let vanilla = crate::mc::version::ensure_version(&dl, &inst.instance.minecraft, None).await?;

    // 1b. Ensure loader is installed
    let root_id = match inst.instance.loader.as_str() {
        "none" => vanilla.id.clone(),
        "fabric" => {
            crate::mc::fabric::ensure_installed(
                &dl,
                &vanilla.id,
                inst.instance.loader_version.as_deref(),
            )
            .await?
            .id
        }
        "neoforge" => {
            crate::mc::neoforge::ensure_installed(
                &dl,
                &vanilla.id,
                inst.instance.loader_version.as_deref(),
            )
            .await?
            .id
        }
        other => bail!("unknown loader: {other}"),
    };

    // 2. Write lockfile
    let client_sha1 = vanilla
        .downloads
        .client
        .as_ref()
        .map(|c| c.sha1.clone())
        .unwrap_or_default();
    let mut lock = Lock::load_or_new(&dir)?;
    record_client_runtime(
        &mut lock,
        &vanilla.id,
        &root_id,
        &client_sha1,
        &inst.instance.loader,
    )?;
    lock.save(&dir)?;

    // 3. Account
    let auth_info = if offline {
        let name = username.unwrap_or("Steve").to_string();
        AuthInfo {
            // Same name, same UUID every launch, as vanilla's offline accounts do — a fresh
            // random one would make every start a brand-new player in the world.
            uuid: util::offline_uuid(&name),
            username: name,
            access_token: "0".to_string(),
            user_type: "legacy".to_string(),
        }
    } else {
        let mut auth = auth::load_auth();
        let acc = auth::valid_account(&mut auth, account).await?;
        AuthInfo {
            username: acc.username,
            uuid: acc.uuid,
            access_token: acc.access_token,
            user_type: "msa".to_string(),
        }
    };

    // 4. Merge chain and ensure assets
    let chain = launch::load_chain(&root_id)?;
    let merged = launch::merge(&chain)?;
    let asset_index = merged
        .asset_index
        .clone()
        .context("version chain missing assetIndex")?;
    let index_path = paths::assets_indexes_dir().join(format!("{}.json", asset_index.id));
    if !index_path.exists() {
        bail!(
            "asset index missing: {} (run 'mcv install {}')",
            index_path.display(),
            asset_index.id
        );
    }
    assets::ensure_assets(&dl, &index_path, &asset_index.id).await?;
    // Legacy indexes are name-keyed (`virtual` / `map_to_resources`): the game reads a real
    // directory tree, so materialise it from the object store before launching.
    match assets::materialize_virtual_tree(&index_path, &asset_index.id) {
        Ok(n) if n > 0 => crate::util::info(format!(
            "materialized {n} legacy asset entries for index '{}'",
            asset_index.id
        )),
        Ok(_) => {}
        Err(e) => crate::util::warn(format!("failed to prepare legacy assets: {e:#}")),
    }

    // 5. Launch
    let code = launch::launch(&dl, &merged, &inst, &dir, &cfg, &auth_info, log_level).await?;
    if code != 0 {
        bail!("game process exited with code {code}");
    }
    Ok(())
}

/// The resolver locks a concrete Minecraft version, not a loader's inherited
/// launch profile. Older clients accidentally stored the profile ID instead;
/// repair that case only when the resolved profile and vanilla checksum agree.
fn record_client_runtime(
    lock: &mut Lock,
    minecraft: &str,
    profile: &str,
    sha1: &str,
    loader: &str,
) -> Result<()> {
    let has_resolution =
        !lock.mods.is_empty() || lock.solve.is_some() || !lock.superseded.is_empty();
    if has_resolution {
        if let Some(solve) = &lock.solve
            && !solve.loader.is_empty()
            && solve.loader != loader
        {
            bail!("mcv.lock targets a different loader; run 'mcv lock' before launching");
        }
        if !lock.minecraft.sha1.is_empty() && !lock.minecraft.sha1.eq_ignore_ascii_case(sha1) {
            bail!("The Minecraft client checksum no longer agrees with mcv.lock; run 'mcv lock'");
        }
        if !lock.minecraft.id.is_empty() && lock.minecraft.id != minecraft {
            let legacy_profile = lock.minecraft.id == profile
                && !sha1.is_empty()
                && lock.minecraft.sha1.eq_ignore_ascii_case(sha1);
            if !legacy_profile {
                bail!(
                    "mcv.lock targets a different Minecraft version; run 'mcv lock' before launching"
                );
            }
        }
    }
    lock.update_minecraft(minecraft, sha1);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lock::SolveLock;

    const SHA1: &str = "0123456789abcdef0123456789abcdef01234567";

    #[test]
    fn launching_modded_client_preserves_the_locked_minecraft_version() {
        for (loader, profile) in [
            ("fabric", "1.21.1-fabric-loader-0.16.14"),
            ("neoforge", "neoforge-21.1.218"),
        ] {
            let mut lock = Lock::new("1.21.1", SHA1);
            lock.solve = Some(SolveLock {
                loader: loader.into(),
                ..Default::default()
            });
            record_client_runtime(&mut lock, "1.21.1", profile, SHA1, loader).unwrap();
            assert_eq!(lock.minecraft.id, "1.21.1");
            assert_eq!(lock.minecraft.sha1, SHA1);
            assert_eq!(lock.solve.as_ref().unwrap().loader, loader);
            let instance = Instance::new("test".into(), "1.21.1".into(), loader.into());
            assert!(
                crate::mc::plan::lock_staleness(
                    &instance,
                    &lock,
                    &crate::mc::plan::SolveRequest::default(),
                )
                .is_none()
            );

            // Existing locks written by the old launch code are repairable.
            lock.minecraft.id = profile.into();
            record_client_runtime(&mut lock, "1.21.1", profile, SHA1, loader).unwrap();
            assert_eq!(lock.minecraft.id, "1.21.1");
        }
    }

    #[test]
    fn launching_does_not_relabel_a_resolution_for_another_version_or_loader() {
        let mut lock = Lock::new("1.20.1", SHA1);
        lock.solve = Some(SolveLock {
            loader: "fabric".into(),
            ..Default::default()
        });
        assert!(
            record_client_runtime(&mut lock, "1.21.1", "fabric-profile", SHA1, "fabric").is_err()
        );
        assert_eq!(lock.minecraft.id, "1.20.1");
        assert!(
            record_client_runtime(&mut lock, "1.20.1", "quilt-profile", SHA1, "quilt").is_err()
        );
        assert_eq!(lock.solve.as_ref().unwrap().loader, "fabric");
        assert!(
            record_client_runtime(
                &mut lock,
                "1.20.1",
                "fabric-profile",
                "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
                "fabric",
            )
            .is_err()
        );
        assert_eq!(lock.minecraft.sha1, SHA1);
    }
}

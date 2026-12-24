use anyhow::{Result, bail};

use crate::auth;
use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::launch::{self, AuthInfo};
use crate::net::download::Downloader;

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

    // Check authentication and entitlement provenance before downloading or
    // preparing a launch. Installation-only commands remain available without login.
    let mut accounts = auth::load_auth()?;
    if offline {
        auth::offline_account(&accounts, account.or(username))?;
        // No local identity may authorize game launch in the absence of a
        // verified Minecraft entitlement flow.
        bail!("offline Minecraft launch is unavailable pending approved authentication");
    }
    let acc = auth::valid_account(&mut accounts, account).await?;
    let auth_info = AuthInfo {
        username: acc.username,
        uuid: acc.uuid,
        access_token: acc.access_token,
        user_type: "msa".into(),
    };

    // 1. Ensure vanilla version is installed
    let vanilla = crate::mc::version::ensure_version(&dl, &inst.instance.minecraft, None).await?;

    // 1b. Ensure loader is installed
    let root_id = super::ensure_client_loader(
        &dl,
        &vanilla.id,
        &inst.instance.loader,
        inst.instance.loader_version.as_deref(),
    )
    .await?;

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

    // 3. Merge chain and ensure assets
    let chain = launch::load_chain(&root_id)?;
    let merged = launch::merge(&chain)?;
    super::prepare_assets(&dl, &merged).await?;

    // 4. Launch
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

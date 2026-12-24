use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use crate::server_pack::utils::{checked_destination, checked_plan_path, safe_destination};
use anyhow::{Context, Result, bail};

use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::net::download::{Downloader, Job};
use crate::util;

/// Environment filter for mod synchronization
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SideFilter {
    /// Allow all mods (client-only, both, server-only)
    All,
    /// Dedicated server: only "both" and "server" mods (clean up and skip "client" mods)
    ServerOnly,
}

/// Collapse entries that resolve to the same destination file, keeping the declared one.
///
/// Two lock entries pointing at one path make `sync`/`verify` oscillate between their hashes.
fn dedupe_destinations(lock: &mut Lock) {
    let mut keep: Vec<crate::core::lock::LockedMod> = Vec::new();
    for m in lock.mods.drain(..) {
        match keep
            .iter_mut()
            .find(|k| k.path == m.path && k.filename == m.filename)
        {
            Some(existing) => {
                if m.declared && !existing.declared {
                    *existing = m;
                }
            }
            None => keep.push(m),
        }
    }
    lock.mods = keep;
}

/// Whether a lock entry's file is present and matches its recorded hash.
///
/// An entry without a hash (a local file, or a pack index that omitted `sha1`) can only be
/// checked for existence — passing `Some("")` to a downloader would make it permanently
/// "corrupt", and reporting it as verified would be a lie.
fn entry_file_ok(dest: &Path, m: &crate::core::lock::LockedMod) -> bool {
    if !dest.exists() {
        return false;
    }
    if m.sha1.trim().is_empty() {
        return true;
    }
    util::sha1_file(dest)
        .map(|s| s.eq_ignore_ascii_case(&m.sha1))
        .unwrap_or(false)
}

/// A download job for a lock entry, dropping an empty hash instead of demanding it.
fn entry_job(m: &crate::core::lock::LockedMod, dest: PathBuf) -> Job {
    Job {
        url: m.url.clone(),
        dest,
        sha1: if m.sha1.trim().is_empty() {
            None
        } else {
            Some(m.sha1.clone())
        },
    }
}

/// A declarative, side-effect-free specification of changes required to synchronize an instance.
#[derive(Debug, Clone)]
pub struct SyncPlan {
    /// Artifacts that need to be downloaded
    pub to_download: Vec<Job>,
    /// Files that are missing or corrupt but have no download URL, so nothing can repair them
    pub unrepairable: Vec<String>,
    /// Obsolete / superseded / client-only files to delete from disk
    pub to_delete: Vec<PathBuf>,
    /// The resulting Lockfile that will be saved on apply
    pub target_lock: Lock,
    /// Number of client-only mods filtered out (on server)
    pub filtered_client_mods: usize,
    /// Number of orphaned transitive mods pruned
    pub pruned_orphans: usize,
    /// Number of superseded mod versions replaced
    #[allow(dead_code)]
    pub updated_mods: usize,
    /// Newly added mods
    #[allow(dead_code)]
    pub added_mods: usize,
}

impl SyncPlan {
    /// A selected locked file is an installation requirement, even if the source pack
    /// originally marked it optional. If it cannot be repaired, report the incomplete
    /// installation before any downloads, deletions or lock updates take place.
    pub fn ensure_repairable(&self) -> Result<()> {
        if !self.unrepairable.is_empty() {
            bail!(
                "selected locked files missing or corrupt and cannot be repaired: {}",
                self.unrepairable.join(", ")
            );
        }
        Ok(())
    }
}

/// Execution summary returned by ModSync::apply
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    /// Files fetched over the network.
    pub downloaded: usize,
    /// Files copied out of the resolver's blob cache instead of being fetched.
    pub reused: usize,
    pub deleted: usize,
    pub target_mod_count: usize,
    pub filtered_client_mods: usize,
}

fn valid_sha1(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

pub struct ModSync;

impl ModSync {
    /// Copy jars the resolver already downloaded to read their metadata, instead of fetching them
    /// again. Returns how many were reused and the jobs that still need the network.
    ///
    /// Verify the actual blob and the staging copy before replacing a destination.
    fn reuse_cached_jars(blobs: &Path, jobs: &[Job]) -> (usize, Vec<Job>) {
        let mut reused = 0usize;
        let mut left = Vec::new();
        for job in jobs {
            let copied = (|| -> Result<bool> {
                let Some(sha1) = job.sha1.as_deref().filter(|hash| valid_sha1(hash)) else {
                    return Ok(false);
                };
                let blob = crate::core::paths::jar_blob_path(blobs, sha1);
                let Ok(meta) = std::fs::symlink_metadata(&blob) else {
                    return Ok(false);
                };
                if !meta.is_file()
                    || meta.file_type().is_symlink()
                    || !util::sha1_file(&blob)?.eq_ignore_ascii_case(sha1)
                {
                    return Ok(false);
                }
                let parent = job
                    .dest
                    .parent()
                    .context("cache destination has no parent")?;
                let staged = tempfile::NamedTempFile::new_in(parent)?;
                std::fs::copy(&blob, staged.path())?;
                if !util::sha1_file(staged.path())?.eq_ignore_ascii_case(sha1) {
                    return Ok(false);
                }
                staged.persist(&job.dest).map_err(|e| e.error)?;
                Ok(true)
            })()
            .unwrap_or(false);
            if copied {
                reused += 1;
            } else {
                left.push(job.clone());
            }
        }
        (reused, left)
    }

    /// Plan disk synchronization against an existing lockfile.
    ///
    /// Verifies existing files against their expected SHA-1 hashes, queues missing
    /// or corrupt files for download, and prunes client-only mods when targeting a server.
    pub fn plan_sync(dir: &Path, lock: &Lock, side_filter: SideFilter) -> Result<SyncPlan> {
        lock.validate(dir)?;
        let mut to_download = Vec::new();
        let mut unrepairable = Vec::new();
        let mut to_delete = Vec::new();
        let mut filtered_client_mods = 0usize;

        for m in &lock.mods {
            let dest = m.destination(dir)?;

            let server_unsupported = match m.server_env.as_deref() {
                Some("unsupported") => true,
                Some(_) => false,
                None => m.side == "client",
            };
            if side_filter == SideFilter::ServerOnly && server_unsupported {
                filtered_client_mods += 1;
                // Clean up any client-only mod file from server mods/ folder
                if dest.exists() {
                    to_delete.push(dest);
                }
                continue;
            }

            // For both or server mods: check existence and SHA-1
            if entry_file_ok(&dest, m) {
                continue;
            }
            if !m.can_download() {
                unrepairable.push(m.filename.clone());
            } else {
                to_download.push(entry_job(m, dest));
            }
        }

        // Files a previous resolution superseded: the lock kept the record, so sync removes them.
        for entry in &lock.superseded {
            let relative = crate::server_pack::utils::validate_relative_path(entry)?;
            let path = checked_destination(dir, &relative)?;
            if path.exists() {
                to_delete.push(path);
            }
        }

        let mut target_lock = lock.clone();
        // Cleared here so a successful apply forgets them; a failed apply keeps the record and the
        // next sync retries.
        target_lock.superseded.clear();

        Ok(SyncPlan {
            to_download,
            unrepairable,
            to_delete,
            target_lock,
            filtered_client_mods,
            pruned_orphans: 0,
            updated_mods: 0,
            added_mods: 0,
        })
    }

    /// Plan mod removal and garbage-collect the orphaned transitive dependencies it owned.
    ///
    /// Only the *dependency cone of the removed mod* is eligible for pruning: every entry that
    /// the removed mod could not have brought in is treated as a root and left alone. That keeps
    /// entries the lock cannot re-derive — modpack installs (nothing is declared in `mcv.toml`),
    /// `add --no-save` mods, and locks written before dependency edges existed — from being
    /// mistaken for orphans, while still cascading when the removed mod's subtree becomes
    /// unreachable.
    pub fn plan_remove(
        dir: &Path,
        inst: &Instance,
        lock: &Lock,
        removed_slug: &str,
    ) -> Result<SyncPlan> {
        lock.validate(dir)?;
        let mod_deps: HashMap<String, Vec<String>> = lock
            .mods
            .iter()
            .map(|m| (m.slug.clone(), m.dependencies.clone()))
            .collect();

        // 1. Everything the removed mod can reach (itself included)
        let mut cone: HashSet<String> = HashSet::new();
        let mut stack = vec![removed_slug.to_string()];
        while let Some(slug) = stack.pop() {
            if cone.insert(slug.clone())
                && let Some(deps) = mod_deps.get(&slug)
            {
                stack.extend(deps.iter().cloned());
            }
        }

        // 2. Roots: the remaining declared dependencies, plus every entry outside the cone
        //    (unmanaged entries are roots by construction — the lock is their only home).
        let mut queue: Vec<String> = inst
            .dependencies
            .keys()
            .filter(|s| s.as_str() != removed_slug)
            .cloned()
            .collect();
        queue.extend(
            lock.mods
                .iter()
                .filter(|m| !cone.contains(&m.slug))
                .map(|m| m.slug.clone()),
        );

        let mut reachable: HashSet<String> = HashSet::new();
        while let Some(slug) = queue.pop() {
            if reachable.insert(slug.clone())
                && let Some(deps) = mod_deps.get(&slug)
            {
                for dep in deps {
                    if !reachable.contains(dep) {
                        queue.push(dep.clone());
                    }
                }
            }
        }

        // 3. Delete the removed mod and any cone member that nothing else still needs
        let mut to_delete = Vec::new();
        let mut pruned_orphans = 0usize;
        let mut remaining_mods: Vec<crate::core::lock::LockedMod> = Vec::new();
        let mut dropped: HashSet<String> = HashSet::new();
        dropped.insert(removed_slug.to_string());

        for m in &lock.mods {
            if m.slug == removed_slug {
                let f = m.destination(dir)?;
                if f.exists() {
                    to_delete.push(f);
                }
                continue;
            }
            if reachable.contains(&m.slug) || !cone.contains(&m.slug) {
                remaining_mods.push(m.clone());
            } else {
                let f = m.destination(dir)?;
                if f.exists() {
                    to_delete.push(f);
                }
                dropped.insert(m.slug.clone());
                pruned_orphans += 1;
            }
        }

        // 4. Drop dangling edges so a later `update` does not silently reinstall them, and say
        //    so when a mod the user is keeping loses a dependency it declared.
        for m in &mut remaining_mods {
            if m.dependencies.iter().any(|d| dropped.contains(d)) {
                let lost: Vec<String> = m
                    .dependencies
                    .iter()
                    .filter(|d| dropped.contains(*d))
                    .cloned()
                    .collect();
                for dep in &lost {
                    if *dep == removed_slug {
                        crate::util::warn(format!(
                            "'{}' requires the mod you removed ('{removed_slug}') and will not load without it",
                            m.name
                        ));
                    } else {
                        crate::util::warn(format!(
                            "'{}' depended on '{dep}', which was pruned as an orphan",
                            m.name
                        ));
                    }
                }
                m.dependencies.retain(|d| !dropped.contains(d));
            }
        }
        let mut target_lock = Lock {
            version: lock.version,
            minecraft: lock.minecraft.clone(),
            solve: lock.solve.clone(),
            superseded: lock.superseded.clone(),
            mods: remaining_mods,
        };
        dedupe_destinations(&mut target_lock);

        Ok(SyncPlan {
            to_download: Vec::new(),
            unrepairable: Vec::new(),
            to_delete,
            target_lock,
            filtered_client_mods: 0,
            pruned_orphans,
            updated_mods: 0,
            added_mods: 0,
        })
    }

    /// Entries the lock owns but `mcv.toml` does not declare and no declared mod reaches:
    /// modpack installs, local files and `--no-save` additions.
    pub fn unmanaged_entries(inst: &Instance, lock: &Lock) -> Vec<crate::core::lock::LockedMod> {
        let mod_deps: HashMap<String, Vec<String>> = lock
            .mods
            .iter()
            .map(|m| (m.slug.clone(), m.dependencies.clone()))
            .collect();
        let mut reachable: HashSet<String> = HashSet::new();
        let mut queue: Vec<String> = inst.dependencies.keys().cloned().collect();
        while let Some(slug) = queue.pop() {
            if reachable.insert(slug.clone())
                && let Some(deps) = mod_deps.get(&slug)
            {
                queue.extend(deps.iter().cloned());
            }
        }
        lock.mods
            .iter()
            .filter(|m| !reachable.contains(&m.slug))
            .cloned()
            .collect()
    }

    /// Apply the synchronization plan: download missing artifacts, delete obsolete files, and
    /// save the updated lockfile.
    ///
    /// Downloads come first on purpose: a plan that replaces a mod schedules the old jar for
    /// deletion and the new one for download, so deleting first meant one failed transfer left
    /// the instance with neither jar while the lock still described the old one.
    pub async fn apply(dl: &Downloader, dir: &Path, plan: &SyncPlan) -> Result<SyncReport> {
        plan.ensure_repairable()?;
        plan.target_lock.validate(dir)?;
        let mut destinations = HashMap::new();
        for m in &plan.target_lock.mods {
            destinations.insert(m.destination(dir)?, m);
        }
        let mut job_paths = HashSet::new();
        for job in &plan.to_download {
            checked_plan_path(dir, &job.dest)?;
            if !job_paths.insert(job.dest.clone()) {
                bail!("duplicate synchronization destination");
            }
            let m = destinations
                .get(&job.dest)
                .context("download is not a locked artifact")?;
            let expected_hash = if m.sha1.trim().is_empty() {
                None
            } else {
                Some(m.sha1.as_str())
            };
            if job.url != m.url || job.sha1.as_deref() != expected_hash {
                bail!("download job does not match the lock");
            }
        }
        for path in &plan.to_delete {
            checked_plan_path(dir, path)?;
            if job_paths.contains(path) {
                bail!("synchronization would both download and delete an artifact");
            }
        }

        let mut reused = 0usize;
        let mut downloaded = 0usize;
        if !plan.to_download.is_empty() {
            let staging = tempfile::tempdir_in(dir)?;
            let mut staged_jobs = Vec::new();
            let mut original_by_stage = HashMap::new();
            for (i, job) in plan.to_download.iter().enumerate() {
                let staged_path = staging.path().join(format!("artifact-{i}"));
                original_by_stage.insert(staged_path.clone(), &job.dest);
                staged_jobs.push(Job {
                    url: job.url.clone(),
                    dest: staged_path,
                    sha1: job.sha1.clone(),
                });
            }
            let (copied, jobs) =
                Self::reuse_cached_jars(&crate::core::paths::jar_cache_dir(), &staged_jobs);
            reused = copied;
            if reused > 0 {
                util::info(format!(
                    "reused {reused} mod file(s) already downloaded while resolving"
                ));
            }
            if !jobs.is_empty() {
                util::info(format!(
                    "downloading {} missing or updated mod files...",
                    jobs.len()
                ));
            }
            let mut generic = Vec::new();
            for job in jobs {
                let original = original_by_stage
                    .get(&job.dest)
                    .context("missing original download destination")?;
                let m = destinations
                    .get(*original)
                    .context("missing locked download artifact")?;
                if crate::mc::source::parse_project(&m.project_id).0
                    == crate::mc::source::SourceId::CurseForge
                {
                    dl.download_curseforge_to(
                        &m.project_id,
                        &m.version_id,
                        &m.url,
                        &job.dest,
                        &m.sha1,
                    )
                    .await?;
                    downloaded += 1;
                    continue;
                }
                if !m.fallback_urls.is_empty() {
                    let sha1 = job
                        .sha1
                        .as_deref()
                        .filter(|hash| hash.eq_ignore_ascii_case(&m.sha1) && valid_sha1(hash))
                        .context("fallback repair requires the locked artifact SHA-1")?;
                    let mut last_error = None;
                    let mut success = false;
                    let mut seen = HashSet::new();
                    for url in std::iter::once(&job.url).chain(&m.fallback_urls) {
                        if url.is_empty() || !seen.insert(url) {
                            continue;
                        }
                        match dl.download_to(url, &job.dest, Some(sha1)).await {
                            Ok(_) => {
                                success = true;
                                break;
                            }
                            Err(error) => last_error = Some(error),
                        }
                    }
                    if !success {
                        return Err(last_error.unwrap_or_else(|| {
                            anyhow::anyhow!("no authorized fallback download URL")
                        }));
                    }
                    downloaded += 1;
                    continue;
                }
                generic.push(job);
            }
            downloaded += dl.download_many(generic).await?;

            // All downloads must have succeeded before touching any existing destination.
            plan.target_lock.validate(dir)?;
            for path in &plan.to_delete {
                checked_plan_path(dir, path)?;
            }
            for job in &staged_jobs {
                let original = original_by_stage
                    .get(&job.dest)
                    .context("missing destination")?;
                checked_plan_path(dir, original)?;
                let meta = std::fs::symlink_metadata(&job.dest)?;
                if !meta.is_file() || meta.file_type().is_symlink() {
                    bail!("staged artifact is not a regular file");
                }
                if let Some(expected) = &job.sha1
                    && !util::sha1_file(&job.dest)?.eq_ignore_ascii_case(expected)
                {
                    bail!("staged artifact SHA-1 mismatch");
                }
            }
            for job in staged_jobs {
                let original = original_by_stage
                    .get(&job.dest)
                    .context("missing destination")?;
                checked_plan_path(dir, original)?;
                let relative = original
                    .strip_prefix(dir)
                    .context("destination is outside instance")?;
                let destination = safe_destination(dir, relative)?;
                std::fs::rename(&job.dest, destination)?;
            }
        }

        let mut deleted = 0usize;
        for path in &plan.to_delete {
            checked_plan_path(dir, path)?;
            if path.exists() {
                if let Err(e) = std::fs::remove_file(path) {
                    util::warn(format!(
                        "failed to remove obsolete file {}: {e}",
                        path.display()
                    ));
                } else {
                    deleted += 1;
                }
            }
        }

        if plan.filtered_client_mods > 0 {
            util::info(format!(
                "filtered out {} client-only mods for dedicated server",
                plan.filtered_client_mods
            ));
        }

        plan.target_lock.validate(dir)?;
        plan.target_lock.save(dir)?;

        Ok(SyncReport {
            downloaded,
            reused,
            deleted,
            target_mod_count: plan.target_lock.mods.len(),
            filtered_client_mods: plan.filtered_client_mods,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::instance::InstanceSection;
    use crate::core::lock::LockedMod;
    use std::collections::BTreeMap;

    fn test_mod(slug: &str, filename: &str, sha1: &str, deps: &[&str], side: &str) -> LockedMod {
        LockedMod {
            slug: slug.to_string(),
            project_id: format!("{slug}-id"),
            version_id: format!("{slug}-v1"),
            version_number: String::new(),
            name: slug.to_string(),
            filename: filename.to_string(),
            sha1: if sha1.is_empty() || valid_sha1(sha1) {
                sha1.to_owned()
            } else {
                util::sha1_hex(sha1.as_bytes())
            },
            url: format!("https://example.com/{filename}"),
            fallback_urls: Vec::new(),
            client_env: None,
            server_env: None,
            size: 1024,
            path: "mods".to_string(),
            declared: false,
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            side: side.to_string(),
        }
    }

    fn test_instance(declared: &[(&str, &str)]) -> Instance {
        let mut deps = BTreeMap::new();
        for (k, v) in declared {
            deps.insert(k.to_string(), v.to_string());
        }
        Instance {
            instance: InstanceSection {
                name: "test-instance".to_string(),
                minecraft: "1.21.1".to_string(),
                loader: "fabric".to_string(),
                loader_version: None,
            },
            dependencies: deps,
            launch: Default::default(),
            modpack: None,
        }
    }

    #[test]
    fn plan_add_matches_a_pack_entry_by_project_id() {
        // Modpack-shaped entry: slug is the project id
        let mut pack_entry = test_mod("AANobbMI", "sodium-fabric-x.jar", "old", &[], "client");
        pack_entry.project_id = "AANobbMI".to_string();
        let mut canonical = test_mod("sodium", "sodium-fabric-x.jar", "new", &[], "client");
        canonical.project_id = "AANobbMI".to_string();

        assert!(
            pack_entry.is_same_project(&canonical),
            "same project id under different slugs must be recognised"
        );

        let mut target = Lock::new("1.21.1", "");
        target.mods.push(pack_entry);
        if let Some(existing) = target
            .mods
            .iter_mut()
            .find(|e| e.is_same_project(&canonical))
        {
            *existing = canonical.clone();
        } else {
            target.mods.push(canonical.clone());
        }
        dedupe_destinations(&mut target);

        assert_eq!(
            target.mods.len(),
            1,
            "one entry per project: {:?}",
            target
                .mods
                .iter()
                .map(|m| m.slug.clone())
                .collect::<Vec<_>>()
        );
        assert_eq!(target.mods[0].sha1, util::sha1_hex(b"new"));
    }

    #[test]
    fn dedupe_destinations_keeps_the_declared_entry() {
        let mut lock = Lock::new("1.21.1", "");
        let mut first = test_mod("AANobbMI", "sodium.jar", "hash-a", &[], "client");
        first.project_id = "AANobbMI".to_string();
        let mut second = test_mod("sodium", "sodium.jar", "hash-b", &[], "client");
        second.project_id = "AANobbMI".to_string();
        second.declared = true;
        lock.mods.push(first);
        lock.mods.push(second);

        dedupe_destinations(&mut lock);
        assert_eq!(lock.mods.len(), 1, "one destination path, one entry");
        assert!(lock.mods[0].declared, "the declared entry wins");
    }

    #[test]
    fn a_curseforge_entry_syncs_with_the_same_contract_as_any_other() {
        // The sync side never learned about registries and should not: a lock entry is a file name,
        // a hash and a URL, and a CurseForge entry arrives at the CDN through exactly the same path.
        let tmp = std::env::temp_dir().join(format!("mcv-test-cf-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut cf = test_mod(
            "jei",
            "jei-1.21.1-fabric-19.51.0.418.jar",
            "cf-sha1",
            &[],
            "both",
        );
        cf.project_id = "cf:238222".to_string();
        cf.version_id = "8792636".to_string();
        cf.url = "https://edge.forgecdn.net/files/8792/636/jei.jar".to_string();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(cf);

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert_eq!(plan.to_download.len(), 1, "a missing file is a download");
        assert!(
            plan.to_download[0]
                .url
                .starts_with("https://edge.forgecdn.net/"),
            "the official CDN, not a mirror's bandwidth: {:?}",
            plan.to_download[0].url
        );

        // A file whose author disabled third-party distribution locks with no URL at all, and sync
        // must say it cannot repair that rather than pretending it can.
        let mut restricted = test_mod(
            "restricted",
            "restricted-1.0.jar",
            "restricted-sha1",
            &[],
            "both",
        );
        restricted.url = String::new();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(restricted);

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert!(plan.to_download.is_empty());
        assert_eq!(plan.unrepairable, vec!["restricted-1.0.jar".to_string()]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn sync_reuses_a_jar_the_resolver_downloaded() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-blob-{}", util::uuid_v4()));
        let blobs = tmp.join("jars");
        let mods = tmp.join("mods");
        std::fs::create_dir_all(&blobs).unwrap();
        std::fs::create_dir_all(&mods).unwrap();

        let bytes = b"jar bytes".to_vec();
        let sha1 = util::sha1_hex(&bytes);
        let blob = blobs.join(format!("{sha1}.jar"));
        std::fs::write(&blob, &bytes).unwrap();
        let job = Job {
            url: "https://example.com/x.jar".to_string(),
            dest: mods.join("x.jar"),
            sha1: Some(sha1.clone()),
        };

        let (reused, left) = ModSync::reuse_cached_jars(&blobs, std::slice::from_ref(&job));
        assert_eq!((reused, left.len()), (1, 0), "the blob is the file");
        assert_eq!(std::fs::read(&job.dest).unwrap(), bytes);

        // A corrupted blob is not trusted: the job goes back to the network, and the bad copy
        // does not stay behind looking like a success.
        std::fs::write(&job.dest, b"previous damaged artifact").unwrap();
        std::fs::write(&blob, b"truncated").unwrap();
        let (reused, left) = ModSync::reuse_cached_jars(&blobs, std::slice::from_ref(&job));
        assert_eq!((reused, left.len()), (0, 1));
        assert_eq!(
            std::fs::read(&job.dest).unwrap(),
            b"previous damaged artifact",
            "a bad cache blob cannot overwrite or delete an existing destination"
        );

        // A file with no hash has no blob to reuse.
        let unhashed = Job {
            sha1: None,
            ..job.clone()
        };
        let (reused, left) = ModSync::reuse_cached_jars(&blobs, &[unhashed]);
        assert_eq!((reused, left.len()), (0, 1));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn apply_rejects_symlink_introduced_after_plan_without_touching_external_bytes() {
        use std::os::unix::fs::symlink;
        let root = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(root.path().join("mods")).unwrap();
        let victim = outside.path().join("bad.jar");
        std::fs::write(&victim, b"untouched").unwrap();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("bad", "bad.jar", "hash", &[], "both"));
        let plan = ModSync::plan_sync(root.path(), &lock, SideFilter::All).unwrap();
        std::fs::remove_dir(root.path().join("mods")).unwrap();
        symlink(outside.path(), root.path().join("mods")).unwrap();
        let dl = Downloader::new(&crate::core::config::Config::default());
        assert!(ModSync::apply(&dl, root.path(), &plan).await.is_err());
        assert_eq!(std::fs::read(victim).unwrap(), b"untouched");
        assert!(!root.path().join("mcv.lock").exists());
    }

    #[test]
    fn plan_rejects_parent_traversal_in_lock_and_superseded_files() {
        let root = tempfile::tempdir().unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut m = test_mod("bad", "bad.jar", "hash", &[], "both");
        m.path = "../other".into();
        lock.mods.push(m);
        assert!(ModSync::plan_sync(root.path(), &lock, SideFilter::All).is_err());
        lock.mods.clear();
        lock.superseded.push("../victim".into());
        assert!(ModSync::plan_sync(root.path(), &lock, SideFilter::All).is_err());
    }

    #[test]
    fn test_plan_sync_clean_when_all_files_match() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let jar_path = mods_dir.join("test-mod.jar");
        std::fs::write(&jar_path, b"test content").unwrap();
        let sha1 = util::sha1_file(&jar_path).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("test-mod", "test-mod.jar", &sha1, &[], "both"));

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert!(
            plan.to_download.is_empty(),
            "expected zero downloads for clean sync"
        );
        assert!(
            plan.to_delete.is_empty(),
            "expected zero deletions for clean sync"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn plan_sync_deletes_files_a_previous_lock_superseded() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-superseded-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let jar = mods_dir.join("sodium-0.7.jar");
        std::fs::write(&jar, b"new").unwrap();
        let sha1 = util::sha1_file(&jar).unwrap();
        let stale = mods_dir.join("sodium-0.6.jar");
        std::fs::write(&stale, b"old").unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("sodium", "sodium-0.7.jar", &sha1, &[], "both"));
        lock.superseded = vec!["mods/sodium-0.6.jar".to_string()];

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();

        assert!(plan.to_delete.contains(&stale), "{:?}", plan.to_delete);
        assert!(
            plan.target_lock.superseded.is_empty(),
            "a successful apply clears the record"
        );
        assert!(plan.to_download.is_empty());

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_sync_schedules_missing_and_corrupted_files() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // 1. Missing file
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod(
            "missing-mod",
            "missing-mod.jar",
            "expected-sha1",
            &[],
            "both",
        ));

        // 2. Corrupt file
        let corrupt_path = mods_dir.join("corrupt-mod.jar");
        std::fs::write(&corrupt_path, b"corrupted content").unwrap();
        lock.mods.push(test_mod(
            "corrupt-mod",
            "corrupt-mod.jar",
            "real-expected-sha1",
            &[],
            "both",
        ));

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::All).unwrap();
        assert_eq!(plan.to_download.len(), 2, "expected 2 download jobs");
        assert_eq!(plan.to_download[0].dest, mods_dir.join("missing-mod.jar"));
        assert_eq!(plan.to_download[1].dest, mods_dir.join("corrupt-mod.jar"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[tokio::test]
    async fn unrepairable_selected_local_files_block_all_sync_mutations() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mods = root.join("mods");
        std::fs::create_dir(&mods).unwrap();
        let stale = mods.join("obsolete.jar");
        std::fs::write(&stale, b"old bytes").unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut local = test_mod("local", "local.jar", "local-expected", &[], "both");
        local.url.clear();
        // Optional in a manifest does not mean optional in the selected installed lock.
        local.server_env = Some("optional".to_owned());
        lock.mods.push(local);
        lock.mods.push(test_mod(
            "remote",
            "remote.jar",
            "remote-expected",
            &[],
            "both",
        ));
        lock.superseded.push("mods/obsolete.jar".to_owned());
        lock.save(root).unwrap();
        let old_lock = std::fs::read(crate::core::lock::lock_file(root)).unwrap();
        let plan = ModSync::plan_sync(root, &lock, SideFilter::ServerOnly).unwrap();
        assert!(plan.ensure_repairable().is_err());
        assert_eq!(plan.to_download.len(), 1);
        assert_eq!(plan.to_delete, vec![stale.clone()]);
        let dl = Downloader::new(&crate::core::config::Config::default());
        assert!(ModSync::apply(&dl, root, &plan).await.is_err());
        assert_eq!(std::fs::read(stale).unwrap(), b"old bytes");
        assert!(!mods.join("remote.jar").exists());
        assert_eq!(
            std::fs::read(crate::core::lock::lock_file(root)).unwrap(),
            old_lock
        );
    }

    #[test]
    fn explicit_unsupported_server_side_is_not_a_missing_requirement() {
        let temp = tempfile::tempdir().unwrap();
        let mut lock = Lock::new("1.21.1", "");
        let mut local = test_mod("client", "client.jar", "expected", &[], "both");
        local.url.clear();
        local.server_env = Some("unsupported".to_owned());
        lock.mods.push(local);
        let server = ModSync::plan_sync(temp.path(), &lock, SideFilter::ServerOnly).unwrap();
        assert!(server.ensure_repairable().is_ok());
        assert_eq!(server.filtered_client_mods, 1);
        // All is used when the selected client-only file is intentionally retained.
        let all = ModSync::plan_sync(temp.path(), &lock, SideFilter::All).unwrap();
        assert!(all.ensure_repairable().is_err());
    }

    #[test]
    fn test_plan_sync_server_side_filtering() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Plant client mod file on disk
        let client_jar = mods_dir.join("sodium.jar");
        std::fs::write(&client_jar, b"client mod content").unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod(
            "sodium",
            "sodium.jar",
            "sha1-sodium",
            &[],
            "client",
        ));
        lock.mods.push(test_mod(
            "fabric-api",
            "fabric-api.jar",
            "sha1-fapi",
            &[],
            "both",
        ));

        let plan = ModSync::plan_sync(&tmp, &lock, SideFilter::ServerOnly).unwrap();

        // Client mod must be scheduled for deletion
        assert_eq!(plan.to_delete, vec![client_jar]);
        assert_eq!(plan.filtered_client_mods, 1);
        // Only fabric-api should be queued for download
        assert_eq!(plan.to_download.len(), 1);
        assert_eq!(plan.to_download[0].dest, mods_dir.join("fabric-api.jar"));

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_prunes_orphaned_transitive_deps() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Mod A depends on Mod B.
        // Mod C depends on Mod D.
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("mod-a", "mod-a.jar", "sha-a", &["mod-b"], "both"));
        lock.mods
            .push(test_mod("mod-b", "mod-b.jar", "sha-b", &[], "both"));
        lock.mods
            .push(test_mod("mod-c", "mod-c.jar", "sha-c", &["mod-d"], "both"));
        lock.mods
            .push(test_mod("mod-d", "mod-d.jar", "sha-d", &[], "both"));

        // Plant files
        for name in &["mod-a.jar", "mod-b.jar", "mod-c.jar", "mod-d.jar"] {
            std::fs::write(mods_dir.join(name), b"jar data").unwrap();
        }

        // Only mod-c remains in declared dependencies (mod-a removed)
        let inst = test_instance(&[("mod-c", "*")]);

        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "mod-a").unwrap();

        // Both mod-a and orphaned mod-b must be scheduled for deletion
        assert_eq!(plan.to_delete.len(), 2);
        assert!(plan.to_delete.contains(&mods_dir.join("mod-a.jar")));
        assert!(plan.to_delete.contains(&mods_dir.join("mod-b.jar")));
        assert_eq!(plan.pruned_orphans, 1);

        // Lockfile should now only contain mod-c and mod-d
        let remaining_slugs: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining_slugs, vec!["mod-c", "mod-d"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_shared_transitive_deps() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Both Mod A and Mod C depend on Mod Shared
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod(
            "mod-a",
            "mod-a.jar",
            "sha-a",
            &["mod-shared"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-c",
            "mod-c.jar",
            "sha-c",
            &["mod-shared"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-shared",
            "mod-shared.jar",
            "sha-s",
            &[],
            "both",
        ));

        for name in &["mod-a.jar", "mod-c.jar", "mod-shared.jar"] {
            std::fs::write(mods_dir.join(name), b"jar data").unwrap();
        }

        // Mod A removed, Mod C remains
        let inst = test_instance(&[("mod-c", "*")]);

        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "mod-a").unwrap();

        // Only mod-a should be deleted. mod-shared must be preserved because mod-c still needs it!
        assert_eq!(plan.to_delete, vec![mods_dir.join("mod-a.jar")]);
        assert_eq!(plan.pruned_orphans, 0);

        let remaining_slugs: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining_slugs, vec!["mod-c", "mod-shared"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_local_manual_mods() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("mod-a", "mod-a.jar", "sha-a", &[], "both"));

        // Local unmanaged mod: empty url
        let mut local_mod = test_mod("custom-mod", "custom.jar", "sha-custom", &[], "both");
        local_mod.url = String::new();
        lock.mods.push(local_mod);

        std::fs::write(mods_dir.join("mod-a.jar"), b"a").unwrap();
        std::fs::write(mods_dir.join("custom.jar"), b"custom").unwrap();

        let inst = test_instance(&[]);

        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "mod-a").unwrap();
        assert_eq!(plan.to_delete, vec![mods_dir.join("mod-a.jar")]);

        // custom.jar must be preserved in lock
        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["custom-mod"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_entries_outside_the_removed_cone() {
        // A modpack instance: nothing is declared in mcv.toml, every entry came from the pack
        // manifest. Removing one must not touch the others.
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        for (slug, file) in [("AANobbMI", "alpha.jar"), ("P7dR8mSH", "beta.jar")] {
            let mut m = test_mod(slug, file, "sha", &[], "both");
            m.project_id = slug.to_string();
            lock.mods.push(m);
        }
        std::fs::write(mods_dir.join("alpha.jar"), b"a").unwrap();
        std::fs::write(mods_dir.join("beta.jar"), b"b").unwrap();

        let inst = test_instance(&[]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "P7dR8mSH").unwrap();

        assert_eq!(plan.to_delete, vec![mods_dir.join("beta.jar")]);
        assert_eq!(plan.pruned_orphans, 0, "pack entries are not orphans");
        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["AANobbMI"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_preserves_lock_only_entries_without_edges() {
        // Locks written before dependency edges existed: `a` is declared, `lib` is not
        // referenced by anything. Removing `b` must not delete `lib`.
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod("a", "a.jar", "sa", &[], "both"));
        lock.mods
            .push(test_mod("lib", "lib.jar", "sl", &[], "both"));
        lock.mods.push(test_mod("b", "b.jar", "sb", &[], "both"));
        for f in ["a.jar", "lib.jar", "b.jar"] {
            std::fs::write(mods_dir.join(f), b"x").unwrap();
        }

        let inst = test_instance(&[("a", "*")]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "b").unwrap();

        assert_eq!(plan.to_delete, vec![mods_dir.join("b.jar")]);
        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["a", "lib"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_strips_dangling_dependency_edges() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        std::fs::create_dir_all(tmp.join("mods")).unwrap();

        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(test_mod("a", "a.jar", "sa", &["b"], "both"));
        lock.mods.push(test_mod("b", "b.jar", "sb", &[], "both"));

        // `b` was declared too, now removed by the user
        let inst = test_instance(&[("a", "*")]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "b").unwrap();

        let a = plan
            .target_lock
            .mods
            .iter()
            .find(|m| m.slug == "a")
            .expect("a must remain");
        assert!(
            a.dependencies.is_empty(),
            "dangling edge to the removed mod must be stripped: {:?}",
            a.dependencies
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn test_plan_remove_diamond_dependency_pruning() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Mod A -> Mod B -> Mod Common
        // Mod C -> Mod Common
        let mut lock = Lock::new("1.21.1", "");
        lock.mods
            .push(test_mod("mod-a", "mod-a.jar", "sha-a", &["mod-b"], "both"));
        lock.mods.push(test_mod(
            "mod-b",
            "mod-b.jar",
            "sha-b",
            &["mod-common"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-c",
            "mod-c.jar",
            "sha-c",
            &["mod-common"],
            "both",
        ));
        lock.mods.push(test_mod(
            "mod-common",
            "mod-common.jar",
            "sha-cmn",
            &[],
            "both",
        ));

        for name in &["mod-a.jar", "mod-b.jar", "mod-c.jar", "mod-common.jar"] {
            std::fs::write(mods_dir.join(name), b"jar data").unwrap();
        }

        // Remove Mod A, Mod C remains declared
        let inst = test_instance(&[("mod-c", "*")]);
        let plan = ModSync::plan_remove(&tmp, &inst, &lock, "mod-a").unwrap();

        // Mod A deleted, Mod B (only needed by A) pruned!
        // Mod Common must NOT be deleted because Mod C still reaches it!
        assert_eq!(plan.to_delete.len(), 2);
        assert!(plan.to_delete.contains(&mods_dir.join("mod-a.jar")));
        assert!(plan.to_delete.contains(&mods_dir.join("mod-b.jar")));
        assert!(!plan.to_delete.contains(&mods_dir.join("mod-common.jar")));

        let remaining: Vec<String> = plan
            .target_lock
            .mods
            .iter()
            .map(|m| m.slug.clone())
            .collect();
        assert_eq!(remaining, vec!["mod-c", "mod-common"]);

        let _ = std::fs::remove_dir_all(&tmp);
    }
}

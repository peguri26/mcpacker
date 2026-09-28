use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use anyhow::{Result, bail};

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

/// Do two lock entries describe the same project?
///
/// Matching on the slug alone is not enough: a modpack install records `slug = project_id`
/// (`AANobbMI`), so `mcv add sodium` used to add a second entry for the same mod — two jars in
/// `mods/` and two entries fighting over one destination path.
fn same_project(a: &crate::core::lock::LockedMod, b: &crate::core::lock::LockedMod) -> bool {
    if !a.slug.is_empty() && a.slug == b.slug {
        return true;
    }
    !a.project_id.is_empty() && a.project_id == b.project_id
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
    util::sha1_file(dest).map(|s| s == m.sha1).unwrap_or(false)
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
    pub updated_mods: usize,
    /// Newly added mods
    #[allow(dead_code)]
    pub added_mods: usize,
    /// The canonical project slug a `plan_add` resolved to (the user may have passed a project
    /// id or alias), so callers can record a name that later reachability checks recognise.
    pub declared_slug: Option<String>,
}

/// Execution summary returned by ModSync::apply
#[derive(Debug, Clone, Default)]
pub struct SyncReport {
    pub downloaded: usize,
    pub deleted: usize,
    pub target_mod_count: usize,
    pub filtered_client_mods: usize,
}

pub struct ModSync;

impl ModSync {
    /// Plan disk synchronization against an existing lockfile.
    ///
    /// Verifies existing files against their expected SHA-1 hashes, queues missing
    /// or corrupt files for download, and prunes client-only mods when targeting a server.
    pub fn plan_sync(dir: &Path, lock: &Lock, side_filter: SideFilter) -> Result<SyncPlan> {
        let mut to_download = Vec::new();
        let mut unrepairable = Vec::new();
        let mut to_delete = Vec::new();
        let mut filtered_client_mods = 0usize;

        for m in &lock.mods {
            let dest = dir.join(&m.path).join(&m.filename);

            if side_filter == SideFilter::ServerOnly && m.side == "client" {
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
            if m.url.is_empty() {
                unrepairable.push(m.filename.clone());
            } else {
                to_download.push(entry_job(m, dest));
            }
        }

        Ok(SyncPlan {
            to_download,
            unrepairable,
            to_delete,
            target_lock: lock.clone(),
            filtered_client_mods,
            pruned_orphans: 0,
            updated_mods: 0,
            added_mods: 0,
            declared_slug: None,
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
                let f = dir.join(&m.path).join(&m.filename);
                if f.exists() {
                    to_delete.push(f);
                }
                continue;
            }
            if reachable.contains(&m.slug) || !cone.contains(&m.slug) {
                remaining_mods.push(m.clone());
            } else {
                let f = dir.join(&m.path).join(&m.filename);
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
            declared_slug: None,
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

    /// Plan adding a mod: resolves online dependencies via Modrinth, replaces superseded
    /// versions, deletes old jar files, and builds download jobs.
    #[allow(clippy::too_many_arguments)]
    pub async fn plan_add(
        dl: &Downloader,
        dir: &Path,
        inst: &Instance,
        current_lock: Option<&Lock>,
        target: &str,
        type_filter: Option<&str>,
        version_range: &str,
        no_deps: bool,
        side_filter: SideFilter,
    ) -> Result<SyncPlan> {
        let vanilla =
            crate::mc::version::ensure_version(dl, &inst.instance.minecraft, None).await?;
        let mc_version = vanilla.id;

        let loader = inst.instance.loader.clone();
        if loader == "none" && type_filter != Some("shader") && type_filter != Some("resourcepack")
        {
            bail!(
                "instance has no mod loader configured (mcv.toml loader). Set 'fabric' or 'neoforge' first."
            );
        }
        let resolve_loader = match type_filter {
            Some("shader") | Some("resourcepack") => "none",
            _ => {
                if loader == "none" {
                    "none"
                } else {
                    loader.as_str()
                }
            }
        };

        crate::util::info(format!(
            "resolving {target} (mc={mc_version}, loader={resolve_loader})..."
        ));
        let resolved =
            crate::mc::modrinth::resolve(dl, target, resolve_loader, &mc_version, version_range)
                .await?;

        let mut all = vec![resolved.declared.clone()];
        if !no_deps {
            all.extend(resolved.transitive);
        }

        let mut target_lock = match current_lock {
            Some(l) => l.clone(),
            None => Lock::load_or_new(dir)?,
        };

        let mut to_delete = Vec::new();
        let mut to_download = Vec::new();
        let mut updated_mods = 0usize;
        let mut added_mods = 0usize;
        let mut filtered_client_mods = 0usize;

        for mut m in all {
            m.declared =
                inst.dependencies.contains_key(&m.slug) || m.slug == resolved.declared.slug;

            // Check if superseded version exists in lock (by slug or by project id)
            if let Some(existing) = target_lock.mods.iter_mut().find(|e| same_project(e, &m)) {
                if existing.filename != m.filename {
                    let old_file = dir.join(&existing.path).join(&existing.filename);
                    if old_file.exists() {
                        to_delete.push(old_file);
                    }
                    updated_mods += 1;
                }
                *existing = m.clone();
            } else {
                target_lock.mods.push(m.clone());
                added_mods += 1;
            }

            let dest = dir.join(&m.path).join(&m.filename);
            if side_filter == SideFilter::ServerOnly && m.side == "client" {
                filtered_client_mods += 1;
                if dest.exists() {
                    to_delete.push(dest);
                }
                continue;
            }

            if !entry_file_ok(&dest, &m) && !m.url.is_empty() {
                to_download.push(entry_job(&m, dest));
            }
        }

        dedupe_destinations(&mut target_lock);
        Ok(SyncPlan {
            to_download,
            unrepairable: Vec::new(),
            to_delete,
            target_lock,
            filtered_client_mods,
            pruned_orphans: 0,
            updated_mods,
            added_mods,
            declared_slug: Some(resolved.declared.slug.clone()),
        })
    }

    /// Plan upgrading declared mods to their latest versions matching constraints.
    pub async fn plan_update(
        dl: &Downloader,
        dir: &Path,
        inst: &Instance,
        current_lock: &Lock,
        target_slug: Option<&str>,
        side_filter: SideFilter,
    ) -> Result<SyncPlan> {
        let vanilla =
            crate::mc::version::ensure_version(dl, &inst.instance.minecraft, None).await?;
        let mc_version = vanilla.id;

        let loader = inst.instance.loader.clone();
        let resolve_loader = if loader == "none" {
            "none"
        } else {
            loader.as_str()
        };

        // Filter declared dependencies if a target slug was specified
        let deps_to_update: Vec<(String, String)> = inst
            .dependencies
            .iter()
            .filter(|(slug, _)| target_slug.map(|t| t == slug.as_str()).unwrap_or(true))
            .map(|(s, r)| (s.clone(), r.clone()))
            .collect();

        if deps_to_update.is_empty()
            && let Some(target) = target_slug
        {
            bail!("mod '{target}' is not declared in mcv.toml");
        }

        let mut target_lock = current_lock.clone();
        let mut to_delete = Vec::new();
        let mut to_download = Vec::new();
        let mut updated_mods = 0usize;
        let mut filtered_client_mods = 0usize;

        for (slug, range) in deps_to_update {
            let resolved =
                crate::mc::modrinth::resolve(dl, &slug, resolve_loader, &mc_version, &range)
                    .await?;

            let mut all = vec![resolved.declared.clone()];
            all.extend(resolved.transitive);

            for mut m in all {
                m.declared = inst.dependencies.contains_key(&m.slug);

                if let Some(existing) = target_lock.mods.iter_mut().find(|e| same_project(e, &m)) {
                    if existing.version_id != m.version_id {
                        updated_mods += 1;
                        if existing.filename != m.filename {
                            let old_file = dir.join(&existing.path).join(&existing.filename);
                            if old_file.exists() {
                                to_delete.push(old_file);
                            }
                        }
                    }
                    *existing = m.clone();
                } else {
                    target_lock.mods.push(m.clone());
                }

                let dest = dir.join(&m.path).join(&m.filename);
                if side_filter == SideFilter::ServerOnly && m.side == "client" {
                    filtered_client_mods += 1;
                    if dest.exists() {
                        to_delete.push(dest);
                    }
                    continue;
                }

                if !entry_file_ok(&dest, &m) && !m.url.is_empty() {
                    to_download.push(entry_job(&m, dest));
                }
            }
        }

        dedupe_destinations(&mut target_lock);
        Ok(SyncPlan {
            to_download,
            unrepairable: Vec::new(),
            to_delete,
            target_lock,
            filtered_client_mods,
            pruned_orphans: 0,
            updated_mods,
            added_mods: 0,
            declared_slug: None,
        })
    }

    /// Apply the synchronization plan: download missing artifacts, delete obsolete files, and
    /// save the updated lockfile.
    ///
    /// Downloads come first on purpose: a plan that replaces a mod schedules the old jar for
    /// deletion and the new one for download, so deleting first meant one failed transfer left
    /// the instance with neither jar while the lock still described the old one.
    pub async fn apply(dl: &Downloader, dir: &Path, plan: &SyncPlan) -> Result<SyncReport> {
        let mut downloaded = 0usize;
        if !plan.to_download.is_empty() {
            util::info(format!(
                "downloading {} missing or updated mod files...",
                plan.to_download.len()
            ));
            downloaded = dl.download_many(plan.to_download.clone()).await?;
        }

        let mut deleted = 0usize;
        for path in &plan.to_delete {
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

        plan.target_lock.save(dir)?;

        Ok(SyncReport {
            downloaded,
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
            name: slug.to_string(),
            filename: filename.to_string(),
            sha1: sha1.to_string(),
            url: format!("https://example.com/{filename}"),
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
            same_project(&pack_entry, &canonical),
            "same project id under different slugs must be recognised"
        );

        let mut target = Lock::new("1.21.1", "dummy");
        target.mods.push(pack_entry);
        if let Some(existing) = target.mods.iter_mut().find(|e| same_project(e, &canonical)) {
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
        assert_eq!(target.mods[0].sha1, "new");
    }

    #[test]
    fn dedupe_destinations_keeps_the_declared_entry() {
        let mut lock = Lock::new("1.21.1", "dummy");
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
    fn test_plan_sync_clean_when_all_files_match() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        let jar_path = mods_dir.join("test-mod.jar");
        std::fs::write(&jar_path, b"test content").unwrap();
        let sha1 = util::sha1_file(&jar_path).unwrap();

        let mut lock = Lock::new("1.21.1", "dummy-sha");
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
    fn test_plan_sync_schedules_missing_and_corrupted_files() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // 1. Missing file
        let mut lock = Lock::new("1.21.1", "dummy-sha");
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

    #[test]
    fn test_plan_sync_server_side_filtering() {
        let tmp = std::env::temp_dir().join(format!("mcv-test-sync-{}", util::uuid_v4()));
        let mods_dir = tmp.join("mods");
        std::fs::create_dir_all(&mods_dir).unwrap();

        // Plant client mod file on disk
        let client_jar = mods_dir.join("sodium.jar");
        std::fs::write(&client_jar, b"client mod content").unwrap();

        let mut lock = Lock::new("1.21.1", "dummy-sha");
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
        let mut lock = Lock::new("1.21.1", "dummy-sha");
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
        let mut lock = Lock::new("1.21.1", "dummy-sha");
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

        let mut lock = Lock::new("1.21.1", "dummy-sha");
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

        let mut lock = Lock::new("1.21.1", "dummy");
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

        let mut lock = Lock::new("1.21.1", "dummy");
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

        let mut lock = Lock::new("1.21.1", "dummy");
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
        let mut lock = Lock::new("1.21.1", "dummy-sha");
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

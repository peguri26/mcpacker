use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::core::paths;
use crate::core::registry::InstanceRegistry;

pub async fn dir() -> Result<()> {
    println!("{}", paths::cache_dir().display());
    Ok(())
}

/// Prune the cache: leftover temp files, installer working directories, and versions or
/// libraries no registered instance still references.
///
/// Unreferenced artifacts are only removed once they are older than `older_than_days`, so a
/// cache built moments ago is never thrown away by a stray `prune`. If no instance is
/// registered the reference set is unknown, and versions/libraries are left alone entirely.
pub async fn prune(dry_run: bool, older_than_days: u64) -> Result<()> {
    let mut freed_bytes = 0u64;
    let mut freed = 0usize;

    // 1. Installer working directories (NeoForge toolchain scratch, extracted blueprints)
    let installers_dir = paths::cache_dir().join("installers");
    if installers_dir.is_dir() {
        for e in std::fs::read_dir(&installers_dir)? {
            let p = e?.path();
            freed_bytes += dir_size(&p);
            freed += 1;
            if !dry_run {
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }

    // 2. Leftover temp files anywhere in the cache
    let mut tmp_files = Vec::new();
    find_tmp_files(&paths::cache_dir(), &mut tmp_files);
    for tf in tmp_files {
        if let Ok(meta) = std::fs::symlink_metadata(&tf) {
            freed_bytes += meta.len();
            freed += 1;
            if !dry_run {
                let _ = std::fs::remove_file(&tf);
            }
        }
    }

    // 3. Reference set from the instances the registry knows about
    let mut reg = InstanceRegistry::load()?;
    let active_dirs = reg.active_dirs();
    let referenced = referenced_artifacts(&active_dirs);

    if referenced.known_instances == 0 {
        crate::util::info(
            "no registered instance, so no cache entry can be proven unused: skipping version/library pruning",
        );
    } else {
        let cutoff = std::time::SystemTime::now()
            .checked_sub(std::time::Duration::from_secs(older_than_days * 86_400))
            .unwrap_or(std::time::UNIX_EPOCH);

        // 3a. Version directories nothing inherits from
        let versions_dir = paths::versions_dir();
        if versions_dir.is_dir() {
            for e in std::fs::read_dir(&versions_dir)? {
                let e = e?;
                let id = e.file_name().to_string_lossy().to_string();
                if referenced.versions.contains(&id) || !older_than(&e.path(), cutoff) {
                    continue;
                }
                freed_bytes += dir_size(&e.path());
                freed += 1;
                if !dry_run {
                    let _ = std::fs::remove_dir_all(e.path());
                }
            }
        }

        // 3b. Library files no kept version declares
        let libs_dir = paths::libraries_dir();
        if libs_dir.is_dir() {
            let mut candidates = Vec::new();
            collect_stale_libraries(&libs_dir, &referenced.libraries, cutoff, &mut candidates);
            for (path, size) in candidates {
                freed_bytes += size;
                freed += 1;
                if !dry_run {
                    let _ = std::fs::remove_file(&path);
                }
            }
            prune_empty_dirs(&libs_dir);
        }
    }

    let freed_mb = freed_bytes as f64 / 1_048_576.0;
    let verb = if dry_run { "would prune" } else { "pruned" };
    crate::util::info(format!(
        "{verb} {freed} files/directories (~{freed_mb:.2} MB{})",
        if dry_run { " would be freed" } else { " freed" }
    ));
    crate::util::info(format!(
        "cache directory: {} ({} registered instances; pruning unreferenced artifacts older than {older_than_days} days)",
        paths::cache_dir().display(),
        referenced.known_instances
    ));

    Ok(())
}

#[derive(Default)]
struct Referenced {
    known_instances: usize,
    versions: HashSet<String>,
    /// Absolute paths of library files (both the content bucket and the flat Maven path)
    libraries: HashSet<PathBuf>,
    /// Natives extraction directories
    natives: HashSet<PathBuf>,
}

/// Walk every registered instance's version chain and collect the cache entries it needs.
fn referenced_artifacts(active_dirs: &[PathBuf]) -> Referenced {
    let mut out = Referenced::default();

    for dir in active_dirs {
        let Ok(inst) = Instance::load(dir) else {
            continue;
        };
        out.known_instances += 1;

        let mut roots: Vec<String> = Vec::new();
        if let Ok(lock) = Lock::load(dir) {
            if !lock.minecraft.id.is_empty() {
                roots.push(lock.minecraft.id.clone());
            }
            // Mods live in the instance, but natives are extracted into the cache
            for m in &lock.mods {
                let _ = m;
            }
        }
        if inst.instance.minecraft != "latest-release"
            && inst.instance.minecraft != "latest-snapshot"
        {
            roots.push(inst.instance.minecraft.clone());
        }
        roots.sort();
        roots.dedup();

        for root in roots {
            let Ok(chain) = crate::launch::load_chain(&root) else {
                // Version not installed (or already pruned): keep the id reserved anyway
                out.versions.insert(root.clone());
                continue;
            };
            for vj in &chain {
                out.versions.insert(vj.id.clone());
                if let Some(parent) = &vj.inherits_from {
                    out.versions.insert(parent.clone());
                }
                out.natives.insert(paths::natives_dir().join(&vj.id));

                for lib in &vj.libraries {
                    let Some(d) = &lib.downloads else {
                        continue;
                    };
                    let mut push = |rel: &str, sha1: &str| {
                        out.libraries.insert(paths::library_path(rel, sha1));
                        out.libraries.insert(paths::flat_library_path(rel));
                    };
                    if let Some(a) = &d.artifact {
                        let rel = a
                            .path
                            .clone()
                            .unwrap_or_else(|| crate::mc::manifest::artifact_path(lib));
                        push(&rel, &a.sha1);
                    }
                    if let Some(cs) = &d.classifiers {
                        for (key, a) in cs {
                            let rel = a.path.clone().unwrap_or_else(|| {
                                crate::mc::manifest::classifier_path(&lib.name, key)
                            });
                            push(&rel, &a.sha1);
                        }
                    }
                }
            }
        }
    }

    out
}

/// Library files not in the reference set and older than the cutoff
fn collect_stale_libraries(
    dir: &Path,
    keep: &HashSet<PathBuf>,
    cutoff: std::time::SystemTime,
    out: &mut Vec<(PathBuf, u64)>,
) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else {
            continue;
        };
        let path = e.path();
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            collect_stale_libraries(&path, keep, cutoff, out);
        } else if path.extension().is_some_and(|x| x == "jar")
            && !keep.contains(&path)
            && older_than(&path, cutoff)
        {
            let size = std::fs::symlink_metadata(&path)
                .map(|m| m.len())
                .unwrap_or(0);
            out.push((path, size));
        }
    }
}

/// Remove directories left empty after pruning (never the cache roots themselves)
fn prune_empty_dirs(root: &Path) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        let is_real_dir = e
            .file_type()
            .map(|t| t.is_dir() && !t.is_symlink())
            .unwrap_or(false);
        if is_real_dir {
            prune_empty_dirs(&path);
            if std::fs::read_dir(&path)
                .map(|mut d| d.next().is_none())
                .unwrap_or(false)
            {
                let _ = std::fs::remove_dir(&path);
            }
        }
    }
}

fn older_than(path: &Path, cutoff: std::time::SystemTime) -> bool {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|t| t < cutoff)
        .unwrap_or(false)
}

fn dir_size(path: &Path) -> u64 {
    let mut size = 0;
    let Ok(meta) = std::fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.is_file() {
        return meta.len();
    }
    if meta.file_type().is_symlink() {
        return 0;
    }
    if let Ok(entries) = std::fs::read_dir(path) {
        for e in entries.flatten() {
            size += dir_size(&e.path());
        }
    }
    size
}

/// Collect leftover `.tmp` files under the cache.
///
/// Uses the directory entry's own type (never `Path::is_dir`, which follows symlinks) so a
/// symlink planted inside the cache cannot make prune walk out of it and delete files
/// anywhere the user can write.
fn find_tmp_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let Ok(kind) = e.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        let p = e.path();
        if kind.is_dir() {
            find_tmp_files(&p, out);
        } else if kind.is_file() {
            let name = p.file_name().unwrap_or_default().to_string_lossy();
            if name.ends_with(".tmp") || name.contains(".tmp.") {
                out.push(p);
            }
        }
    }
}

use crate::server_pack::utils::{
    create_safe_output_root, safe_destination, validate_relative_path,
};
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::path::{Path, PathBuf};

use crate::core::paths;
use crate::mc::manifest::{
    Artifact, Library, VersionJson, VersionManifest, maven_path, resolve_version,
};
use crate::mc::rules::rules_match;
use crate::net::download::{Downloader, Job};

pub const MANIFEST_URL: &str = "https://piston-meta.mojang.com/mc/game/version_manifest_v2.json";

/// Fetch only the verified version manifest, for both clients and dedicated servers.
pub async fn ensure_manifest(
    dl: &Downloader,
    spec: &str,
    type_filter: Option<&str>,
) -> Result<VersionJson> {
    let text = dl.get_text(MANIFEST_URL).await?;
    let manifest: VersionManifest =
        serde_json::from_str(&text).context("failed to parse version manifest")?;
    let v = resolve_version(&manifest, spec, type_filter)?;

    // 1. Version JSON
    validate_version_id(&v.id)?;
    if v.sha1.len() != 40 || !v.sha1.bytes().all(|b| b.is_ascii_hexdigit()) {
        bail!("Version manifest has an invalid SHA-1 digest");
    }
    let vj_path = checked_version_json(&v.id)?;
    dl.download_to(&v.url, &vj_path, Some(&v.sha1)).await?;
    let vtext = std::fs::read_to_string(&vj_path)?;
    let vj: VersionJson = serde_json::from_str(&vtext).context("failed to parse version JSON")?;
    verify_manifest_identity(&vj, &v.id)?;
    Ok(vj)
}

fn verify_manifest_identity(vj: &VersionJson, expected: &str) -> Result<()> {
    if vj.id != expected {
        bail!("Downloaded Minecraft manifest id does not match the selected version");
    }
    Ok(())
}

pub(crate) fn validate_version_id(id: &str) -> Result<()> {
    let path = validate_relative_path(id)?;
    if path.components().count() != 1 {
        bail!("Version id must be one safe path component");
    }
    Ok(())
}

pub(crate) fn checked_version_json(id: &str) -> Result<PathBuf> {
    validate_version_id(id)?;
    let root = paths::versions_dir();
    create_safe_output_root(&root)?;
    safe_destination(&root, &Path::new(id).join(format!("{id}.json")))
}

pub(crate) fn load_cached_profile(id: &str, parent: &str) -> Result<Option<VersionJson>> {
    let path = checked_version_json(id)?;
    if !path.exists() {
        return Ok(None);
    }
    let profile: VersionJson = serde_json::from_str(&std::fs::read_to_string(path)?)?;
    if profile.id != id || profile.inherits_from.as_deref() != Some(parent) {
        bail!("Cached loader profile does not match selected Minecraft/loader versions");
    }
    Ok(Some(profile))
}

pub(crate) fn write_profile_atomic(profile: &VersionJson) -> Result<()> {
    let file = checked_version_json(&profile.id)?;
    let mut temp =
        tempfile::NamedTempFile::new_in(file.parent().context("missing version directory")?)?;
    temp.write_all(&serde_json::to_vec_pretty(profile)?)?;
    temp.persist(file)?;
    Ok(())
}

/// Install client runtime, libraries and asset index after fetching its verified manifest.
pub async fn ensure_version(
    dl: &Downloader,
    spec: &str,
    type_filter: Option<&str>,
) -> Result<VersionJson> {
    let vj = ensure_manifest(dl, spec, type_filter).await?;

    // 2. client jar + libraries (rules filtered) + asset index
    let mut jobs = Vec::new();
    if let Some(client) = &vj.downloads.client {
        jobs.push(Job {
            url: client.url.clone(),
            dest: paths::version_jar_path(&vj.id),
            sha1: Some(client.sha1.clone()),
        });
    }
    jobs.extend(library_jobs(&vj.libraries));

    let mut index_job: Option<Job> = None;
    if let Some(ai) = &vj.asset_index {
        index_job = Some(Job {
            url: ai.url.clone(),
            dest: paths::assets_indexes_dir().join(format!("{}.json", ai.id)),
            sha1: Some(ai.sha1.clone()),
        });
    }

    dl.download_many(jobs).await?;
    publish_flat_layout(&vj.libraries);
    if let Some(j) = index_job {
        dl.download_to(&j.url, &j.dest, j.sha1.as_deref()).await?;
    }
    Ok(vj)
}

/// The loader build already installed for this Minecraft version, read from the version cache.
///
/// `mcv.toml` often leaves the loader unpinned (`mcv run` resolves the newest build), but an
/// exported pack must name the build the instance actually runs — a `.mrpack` without a loader
/// dependency imports as a vanilla instance.
pub fn installed_loader_version(mc: &str, loader: &str) -> Option<String> {
    let mut installed = std::fs::read_dir(paths::versions_dir())
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let id = entry.file_name().into_string().ok()?;
            let ver = match loader {
                "fabric" => id.strip_prefix(&format!("{mc}-fabric-loader-"))?,
                "forge" => id.strip_prefix(&format!("{mc}-forge-"))?,
                "quilt" => id
                    .strip_prefix("quilt-loader-")?
                    .strip_suffix(&format!("-{mc}"))?,
                "neoforge" => id.strip_prefix("neoforge-")?,
                _ => return None,
            }
            .to_string();
            if ver.is_empty() || validate_version_id(&id).is_err() {
                return None;
            }
            let metadata = std::fs::symlink_metadata(entry.path()).ok()?;
            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                return None;
            }
            let profile_path = entry.path().join(format!("{id}.json"));
            let metadata = std::fs::symlink_metadata(&profile_path).ok()?;
            if !metadata.is_file() || metadata.file_type().is_symlink() {
                return None;
            }
            let profile: VersionJson =
                serde_json::from_reader(std::fs::File::open(profile_path).ok()?).ok()?;
            if profile.id != id || profile.inherits_from.as_deref() != Some(mc) {
                return None;
            }
            Some((metadata.modified().ok()?, ver))
        })
        .collect::<Vec<_>>();
    installed.sort();
    installed.pop().map(|(_, version)| version)
}

/// Download libraries concurrently after filtering platform rules, then publish the official
/// flat Maven layout for each one.
pub async fn ensure_libraries(dl: &Downloader, libs: &[Library]) -> Result<usize> {
    let jobs = library_jobs(libs);
    let done = dl.download_many(jobs).await?;
    publish_flat_layout(libs);
    Ok(done)
}

/// Publish the official flat Maven layout for every library that has an artifact on disk.
pub fn publish_flat_layout(libs: &[Library]) {
    for lib in libs {
        if let Some(a) = lib.downloads.as_ref().and_then(|d| d.artifact.as_ref())
            && !a.url.is_empty()
        {
            let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
            materialize_flat_library(&rel, &a.sha1);
        }
    }
}

/// Give a library its official `libraries/<path>` location as well as its content bucket.
///
/// Forge/NeoForge build their module path from `${library_directory}/<maven path>`, which only
/// resolves when that exact path exists. A hard link keeps one copy of the bytes; filesystems
/// without hard links fall back to a copy.
pub fn materialize_flat_library(rel: &str, sha1: &str) {
    let bucketed = crate::core::paths::library_path(rel, sha1);
    let flat = crate::core::paths::flat_library_path(rel);
    if flat == bucketed || flat.exists() || !bucketed.exists() {
        return;
    }
    if let Some(parent) = flat.parent()
        && std::fs::create_dir_all(parent).is_err()
    {
        return;
    }
    if std::fs::hard_link(&bucketed, &flat).is_err() {
        let _ = std::fs::copy(&bucketed, &flat);
    }
}

/// Collect library download jobs (rules checked, native classifiers handled)
pub fn library_jobs(libs: &[Library]) -> Vec<Job> {
    let mut jobs = Vec::new();
    for lib in libs {
        if let Some(rules) = &lib.rules
            && !rules_match(rules)
        {
            continue;
        }
        if let Some(d) = &lib.downloads {
            if let Some(a) = &d.artifact {
                if a.url.is_empty() {
                    continue; // Local generated file (e.g. NeoForge patched jar)
                }
                let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
                let sha1 = if a.sha1.is_empty() {
                    None
                } else {
                    Some(a.sha1.clone())
                };
                jobs.push(Job {
                    url: a.url.clone(),
                    dest: paths::library_path(&rel, &a.sha1),
                    sha1,
                });
            }
            // Legacy natives format (1.20 and earlier)
            if let Some(natives) = &lib.natives
                && let Some(cs) = &d.classifiers
                && let Some(key) = natives_classifier_key(natives, cs)
                && let Some(a) = cs.get(&key)
            {
                let rel = a
                    .path
                    .clone()
                    .unwrap_or_else(|| crate::mc::manifest::classifier_path(&lib.name, &key));
                jobs.push(Job {
                    url: a.url.clone(),
                    dest: paths::library_path(&rel, &a.sha1),
                    sha1: Some(a.sha1.clone()),
                });
            }
        } else if let Some(base) = &lib.url {
            // Legacy library: URL prefix + maven coordinate, no sha1
            let rel = maven_path(&lib.name);
            jobs.push(Job {
                url: format!("{base}{rel}"),
                dest: paths::library_path(&rel, ""),
                sha1: None,
            });
        }
    }
    jobs
}

/// Legacy natives: pick classifier key for current platform
pub fn natives_classifier_key(
    natives: &std::collections::BTreeMap<String, String>,
    classifiers: &std::collections::BTreeMap<String, Artifact>,
) -> Option<String> {
    let base = natives.get(crate::util::mojang_os())?;
    let with_arch = format!("{base}-{}", crate::util::mojang_arch());
    if classifiers.contains_key(&with_arch) {
        Some(with_arch)
    } else if classifiers.contains_key(base) {
        Some(base.clone())
    } else {
        None
    }
}

/// Newest loader build available for this Minecraft version, queried from the loader's own
/// metadata service. Last resort for `export`, which otherwise cannot name a loader (and an
/// unnamed loader means the pack imports as vanilla).
pub async fn latest_loader_version(dl: &Downloader, mc: &str, loader: &str) -> Option<String> {
    match loader {
        "fabric" => {
            let url = format!("https://meta.fabricmc.net/v2/versions/loader/{mc}");
            let text = dl.get_text(&url).await.ok()?;
            let entries: Vec<serde_json::Value> = serde_json::from_str(&text).ok()?;
            entries
                .first()
                .and_then(|e| e["loader"]["version"].as_str())
                .map(|s| s.to_string())
        }
        "forge" => crate::mc::forge::latest_version_for_mc(dl, mc).await.ok(),
        "quilt" => crate::mc::quilt::latest_version_for_mc(dl, mc).await.ok(),
        "neoforge" => crate::mc::neoforge::latest_version_for_mc(dl, mc)
            .await
            .ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn downloaded_vanilla_manifest_must_match_selected_id() {
        let profile: VersionJson = serde_json::from_str(r#"{"id":"1.21.1"}"#).unwrap();
        assert!(verify_manifest_identity(&profile, "1.21.1").is_ok());
        assert!(verify_manifest_identity(&profile, "1.20.1").is_err());
        for invalid in ["../outside", "/tmp/evil", "nested/file", ""] {
            assert!(validate_version_id(invalid).is_err());
        }
    }
}

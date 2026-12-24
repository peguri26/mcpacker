use std::collections::{BTreeSet, HashMap, HashSet};
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::core::config::Config;
use crate::core::instance::{Instance, ModpackSection, instance_file};
use crate::core::lock::{Lock, LockedMod, lock_file};
use crate::net::download::Downloader;
use crate::server_pack::models::{
    LoaderType, ModInfo, PackEntry, PackManifest, ServerContext, SideType,
};

use crate::server_pack::parsers::{curseforge, modrinth};
use crate::server_pack::sources::CurseForgeSource;
use crate::server_pack::utils::{safe_destination, validate_relative_path};

mod upgrade;
pub use upgrade::upgrade_zip;

const MODRINTH_API: &str = "https://api.modrinth.com/v2";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Target {
    Client,
    Server { keep_client: bool },
}

pub(crate) struct PackPlan {
    pub context: ServerContext,
    pub mods: Vec<ModInfo>,
    entries: Vec<PackEntry>,
    name: String,
    version: String,
    source: &'static str,
    overrides: BTreeSet<PathBuf>,
}

/// A pack pins concrete versions and artifacts. Neither target runs the dependency
/// resolver or substitutes a newer file while importing it.
async fn build_plan(
    dl: &Downloader,
    path: &Path,
    target: Target,
    filter_client: bool,
    proxy: Option<&str>,
    source: CurseForgeSource,
) -> Result<PackPlan> {
    let mut manifest = match detect_kind(path)? {
        "modrinth" => modrinth::read_mrpack(path)?,
        "curseforge" => curseforge::read_curseforge(path, filter_client, proxy, source).await?,
        _ => unreachable!("detect_kind only returns known formats"),
    };
    if manifest.name.is_empty() {
        manifest.name = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or("modpack")
            .into();
    }
    if target == Target::Client && manifest.source == "modrinth" {
        manifest.context.override_dirs = vec!["overrides".into(), "client-overrides".into()];
    }
    let sides = if manifest.source == "modrinth" {
        resolve_mrpack_sides(dl, &manifest.entries).await
    } else {
        HashMap::new()
    };
    let overrides = inspect_overrides(path, &manifest.context.override_dirs)?;
    select_plan(manifest, target, sides, overrides)
}

fn select_plan(
    manifest: PackManifest,
    target: Target,
    sides: HashMap<String, SideType>,
    overrides: BTreeSet<PathBuf>,
) -> Result<PackPlan> {
    let mut entries = Vec::new();
    let mut claimed = HashMap::new();
    for relative in &overrides {
        let key = relative.to_string_lossy().to_lowercase();
        if claimed.insert(key, relative.clone()).is_some() {
            bail!("Case-conflicting paths across pack override layers");
        }
    }
    let mut indexed = HashSet::new();
    for mut entry in manifest.entries {
        // A pinned file's explicit per-side requirement is authoritative.
        // Project-level metadata describes current releases, not necessarily
        // the exact version in the archive. Use it only for undeclared sides.
        let side = sides
            .get(&entry.project_id)
            .cloned()
            .unwrap_or(SideType::Both);
        let client = entry
            .client_env
            .as_deref()
            .unwrap_or(if side == SideType::Server {
                "unsupported"
            } else {
                "required"
            });
        let server = entry
            .server_env
            .as_deref()
            .unwrap_or(if side == SideType::Client {
                "unsupported"
            } else {
                "required"
            });
        if client == "unsupported" && server == "unsupported" {
            // Neither side can install it: an undeclared side can be narrowed by
            // registry metadata, but must never enable the explicitly unsupported side.
            continue;
        }
        entry.info.side = match (client, server) {
            (_, "unsupported") => SideType::Client,
            ("unsupported", _) => SideType::Server,
            _ => SideType::Both,
        };
        entry.info.is_required = match target {
            Target::Client => client == "required",
            Target::Server { .. } => server == "required",
        };
        entry.client_env = Some(client.into());
        entry.server_env = Some(server.into());
        let skip = match target {
            Target::Client => entry.info.side == SideType::Server,
            Target::Server { keep_client } => {
                (!keep_client && entry.info.side == SideType::Client)
                    // Preserve the old converter's omission of CurseForge resource packs.
                    || (manifest.source == "curseforge"
                        && entry.info.file_name.to_ascii_lowercase().ends_with(".zip"))
            }
        };
        if skip {
            continue;
        }
        let relative = relative_path(&entry)?;
        let key = relative.to_string_lossy().to_lowercase();
        if !indexed.insert(key.clone()) {
            bail!("Conflicting pack file destination: {}", relative.display());
        }
        if let Some(old) = claimed.get(&key)
            && old != relative
        {
            bail!(
                "Indexed and override artifact destinations disagree on spelling: {}",
                relative.display()
            );
        }
        entries.push(entry);
    }
    // Metadata lookups are concurrent; keep the resulting manifests deterministic.
    entries.sort_by(|a, b| a.info.relative_path.cmp(&b.info.relative_path));
    let mods = entries.iter().map(|entry| entry.info.clone()).collect();
    Ok(PackPlan {
        context: manifest.context,
        mods,
        entries,
        name: manifest.name,
        version: manifest.version,
        source: manifest.source,
        overrides,
    })
}

pub(crate) async fn plan_server(
    path: &Path,
    keep_client: bool,
    filter_client: bool,
    proxy: Option<&str>,
    source: CurseForgeSource,
) -> Result<PackPlan> {
    let mut cfg = Config::load()?;
    if let Some(proxy) = proxy {
        cfg.proxy_url = proxy.into();
    }
    let proxy = if cfg.proxy_url.is_empty() {
        None
    } else {
        Some(cfg.proxy_url.as_str())
    };
    let dl = Downloader::new(&cfg);
    build_plan(
        &dl,
        path,
        Target::Server { keep_client },
        filter_client,
        proxy,
        source,
    )
    .await
}

/// Install a pack into the current client instance directory.
pub async fn install_zip(dl: &Downloader, dir: &Path, zip_path: &Path) -> Result<()> {
    let cfg = Config::load()?;
    let proxy = if cfg.proxy_url.is_empty() {
        None
    } else {
        Some(cfg.proxy_url.as_str())
    };
    let archive_hash = crate::util::sha256_file(zip_path)?;
    let plan = build_plan(
        dl,
        zip_path,
        Target::Client,
        false,
        proxy,
        CurseForgeSource::from_config(&cfg),
    )
    .await?;
    upgrade::install_plan(dl, dir, zip_path, &archive_hash, &plan, proxy).await?;
    crate::core::registry::track_instance(dir);
    crate::util::info("modpack installation complete.");
    Ok(())
}

fn detect_kind(zip_path: &Path) -> Result<&'static str> {
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mr = zip.by_name("modrinth.index.json").is_ok();
    let cf = zip.by_name("manifest.json").is_ok();
    match (mr, cf) {
        (true, false) => Ok("modrinth"),
        (false, true) => Ok("curseforge"),
        (true, true) => bail!("archive declares two incompatible pack formats"),
        (false, false) => {
            bail!("zip archive contains neither modrinth.index.json nor manifest.json")
        }
    }
}

/// Query authoritative Modrinth declared project environments in bulk, as the old
/// client importer did. A missing result is not evidence of incompatibility.
async fn resolve_mrpack_sides(dl: &Downloader, entries: &[PackEntry]) -> HashMap<String, SideType> {
    let mut out = HashMap::new();
    let ids = entries
        .iter()
        .filter_map(|entry| (!entry.project_id.is_empty()).then_some(entry.project_id.as_str()))
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    for chunk in ids.chunks(50) {
        let list = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
        let url = format!("{MODRINTH_API}/projects?ids={}", urlencoding::encode(&list));
        let Ok(text) = dl.get_text(&url).await else {
            continue;
        };
        let Ok(projects) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
            continue;
        };
        for p in projects {
            let Some(id) = p["id"].as_str() else {
                continue;
            };
            let side = match (p["client_side"].as_str(), p["server_side"].as_str()) {
                (_, Some("unsupported")) => SideType::Client,
                (Some("unsupported"), _) => SideType::Server,
                _ => SideType::Both,
            };
            out.insert(id.to_owned(), side);
        }
    }
    out
}

/// Inspect precisely the override layers used by both install targets; paths are
/// validated before any artifacts can be downloaded or an installer executed.
fn inspect_overrides(path: &Path, roots: &[String]) -> Result<BTreeSet<PathBuf>> {
    let mut zip = zip::ZipArchive::new(std::fs::File::open(path)?)?;
    let mut paths = BTreeSet::new();
    for root in roots {
        validate_relative_path(root)?;
        let prefix = format!("{root}/");
        let mut seen = HashSet::new();
        for i in 0..zip.len() {
            let entry = zip.by_index(i)?;
            let Some(relative) = entry.name().strip_prefix(&prefix) else {
                continue;
            };
            if relative.is_empty() {
                continue;
            }
            let relative = validate_relative_path(relative.trim_end_matches('/'))?;
            if entry
                .unix_mode()
                .is_some_and(|mode| mode & 0o170000 == 0o120000)
            {
                bail!("Symbolic link in modpack overrides: {}", entry.name());
            }
            if entry.is_dir() {
                continue;
            }
            if !seen.insert(relative.to_string_lossy().to_lowercase()) {
                bail!("Conflicting override path: {}", entry.name());
            }
            paths.insert(relative);
        }
    }
    Ok(paths)
}

fn relative_path(entry: &PackEntry) -> Result<&Path> {
    entry
        .info
        .relative_path
        .as_deref()
        .context("pack entry has no exact relative path")
}

fn side_name(side: &SideType) -> &'static str {
    match side {
        SideType::Client => "client",
        SideType::Server => "server",
        SideType::Both => "both",
    }
}

fn loader_name(loader: &LoaderType) -> &'static str {
    match loader {
        LoaderType::Vanilla => "none",
        LoaderType::Fabric => "fabric",
        LoaderType::Forge => "forge",
        LoaderType::Quilt => "quilt",
        LoaderType::NeoForge => "neoforge",
    }
}

fn split_destination(relative: &Path) -> Result<(String, String)> {
    let filename = relative
        .file_name()
        .and_then(|s| s.to_str())
        .context("invalid pack file name")?;
    let parent = relative
        .parent()
        .and_then(|p| p.to_str())
        .context("invalid pack directory")?;
    // Lock paths are portable across OSes, while Path internally uses '\\' on Windows.
    Ok((parent.replace('\\', "/"), filename.into()))
}

/// Compare every checksum the manifest supplied, not merely the preferred one
/// used by the downloader. Empty checksums only mean the bytes were not verified.
fn matches_declared_hashes(entry: &PackEntry, dest: &Path, actual_sha1: &str) -> Result<bool> {
    if entry
        .sha1
        .as_deref()
        .is_some_and(|sha| !sha.is_empty() && !sha.eq_ignore_ascii_case(actual_sha1))
    {
        return Ok(false);
    }
    let info = &entry.info;
    if info.hash.is_empty() {
        return Ok(true);
    }
    match info.hash_algo.as_str() {
        "sha1" => Ok(info.hash.eq_ignore_ascii_case(actual_sha1)),
        "sha512" => Ok(info
            .hash
            .eq_ignore_ascii_case(&crate::util::sha512_file(dest)?)),
        other => bail!("Unrecognized hash algorithm '{other}'"),
    }
}

impl PackPlan {
    pub fn validate_output(&self, dir: &Path) -> Result<()> {
        for path in [
            instance_file(dir),
            lock_file(dir),
            dir.join(upgrade::STATE_FILE),
        ] {
            match std::fs::symlink_metadata(&path) {
                Ok(_) => bail!(
                    "Refusing to replace existing instance metadata: {}",
                    path.display()
                ),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(e) => return Err(e.into()),
            }
        }
        Ok(())
    }

    pub fn verify_downloads(&self, dir: &Path) -> Result<()> {
        for entry in &self.entries {
            let dest = safe_destination(dir, relative_path(entry)?)?;
            let sha1 = crate::util::sha1_file(&dest)?;
            if !matches_declared_hashes(entry, &dest, &sha1)? {
                bail!("Manifest checksum mismatch: {}", dest.display());
            }
        }
        Ok(())
    }

    fn instance_and_lock(
        &self,
        dir: &Path,
        receipts: &HashMap<PathBuf, String>,
    ) -> Result<(Instance, Lock)> {
        let mut inst = Instance::new(
            self.name.clone(),
            self.context.minecraft_version.clone(),
            loader_name(&self.context.loader_type).into(),
        );
        inst.instance.loader_version =
            (!self.context.loader_version.is_empty()).then(|| self.context.loader_version.clone());
        inst.modpack = Some(ModpackSection {
            source: self.source.into(),
            name: self.name.clone(),
            version: self.version.clone(),
        });

        // minecraft.sha1 means the client jar, not any mod/installer/dedicated server.
        let mut lock = Lock::new(&self.context.minecraft_version, "");
        let mut locked = BTreeSet::new();
        for entry in &self.entries {
            let relative = relative_path(entry)?;
            let dest = safe_destination(dir, relative)?;
            let sha1 = crate::util::sha1_file(&dest)?;
            let (path, filename) = split_destination(relative)?;
            let info = &entry.info;
            // A layer may overwrite an indexed artifact. Record the bytes actually
            // installed as a local file, not a URL promising a different artifact.
            let local = !matches_declared_hashes(entry, &dest, &sha1)?
                || (info.hash.is_empty() && self.overrides.contains(relative));
            let slug = if local || entry.project_id.is_empty() {
                filename.clone()
            } else {
                entry
                    .project_id
                    .strip_prefix("cf:")
                    .unwrap_or(&entry.project_id)
                    .to_owned()
            };
            let url = if local || self.source == "curseforge" {
                String::new()
            } else {
                // Preserve the URL that actually succeeded, not its possibly
                // temporary redirect target.
                receipts
                    .get(relative)
                    .filter(|url| info.download_urls.contains(url))
                    .cloned()
                    .or_else(|| info.download_urls.first().cloned())
                    .unwrap_or_default()
            };
            // On a checksum-valid cache hit there may be no download receipt.
            // Keep the other URLs so repair still works if the primary is down.
            let mut fallback_urls = Vec::new();
            if !local && self.source == "modrinth" && !info.hash.is_empty() {
                for alternate in &info.download_urls {
                    if alternate != &url && !fallback_urls.contains(alternate) {
                        fallback_urls.push(alternate.clone());
                    }
                }
            }
            lock.mods.push(LockedMod {
                slug,
                project_id: if local {
                    String::new()
                } else {
                    entry.project_id.clone()
                },
                version_id: if local {
                    String::new()
                } else {
                    entry.version_id.clone()
                },
                version_number: String::new(),
                name: info.name.clone(),
                filename,
                sha1,
                url,
                fallback_urls,
                size: std::fs::metadata(&dest)?
                    .len()
                    .try_into()
                    .context("pack file too large")?,
                path,
                declared: false,
                dependencies: Vec::new(),
                side: side_name(&info.side).into(),
                client_env: entry.client_env.clone(),
                server_env: entry.server_env.clone(),
            });
            locked.insert(relative.to_path_buf());
        }
        // Raw artifacts inside override layers are local, not unresolved registry entries.
        for relative in &self.overrides {
            if locked.contains(relative)
                || !relative.components().next().is_some_and(|part| {
                    matches!(
                        part.as_os_str().to_str(),
                        Some("mods" | "resourcepacks" | "shaderpacks")
                    )
                })
            {
                continue;
            }
            let dest = safe_destination(dir, relative)?;
            let (path, filename) = split_destination(relative)?;
            lock.mods.push(LockedMod {
                slug: filename.clone(),
                project_id: String::new(),
                version_id: String::new(),
                version_number: String::new(),
                name: filename.clone(),
                filename,
                sha1: crate::util::sha1_file(&dest)?,
                url: String::new(),
                fallback_urls: Vec::new(),
                size: std::fs::metadata(&dest)?.len().try_into()?,
                path,
                declared: false,
                dependencies: Vec::new(),
                side: "both".into(),
                client_env: None,
                server_env: None,
            });
        }
        Ok((inst, lock))
    }

    pub fn persist_instance(&self, dir: &Path, receipts: &HashMap<PathBuf, String>) -> Result<()> {
        self.persist_instance_owning(dir, receipts, &BTreeSet::new())
    }

    fn persist_instance_owning(
        &self,
        dir: &Path,
        receipts: &HashMap<PathBuf, String>,
        excluded: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        self.validate_output(dir)?;
        let (inst, lock) = self.instance_and_lock(dir, receipts)?;
        let state = upgrade::PackState::capture(self, dir, excluded)?;
        let mut instance_temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut lock_temp = tempfile::NamedTempFile::new_in(dir)?;
        let mut state_temp = tempfile::NamedTempFile::new_in(dir)?;
        instance_temp.write_all(toml::to_string_pretty(&inst)?.as_bytes())?;
        lock_temp.write_all(toml::to_string_pretty(&lock)?.as_bytes())?;
        state_temp.write_all(toml::to_string_pretty(&state)?.as_bytes())?;
        lock_temp.persist_noclobber(lock_file(dir))?;
        if let Err(error) = instance_temp.persist_noclobber(instance_file(dir)) {
            let _ = std::fs::remove_file(lock_file(dir));
            return Err(error.into());
        }
        if let Err(error) = state_temp.persist_noclobber(dir.join(upgrade::STATE_FILE)) {
            let _ = std::fs::remove_file(lock_file(dir));
            let _ = std::fs::remove_file(instance_file(dir));
            return Err(error.into());
        }
        crate::core::registry::track_instance(dir);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_pack::utils::write_fixture_archive;

    #[test]
    fn client_and_server_share_pinned_pack_identity_and_override_selection() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.mrpack");
        let hash = crate::util::sha1_hex(b"mod");
        let index = serde_json::json!({
            "name": "Test", "versionId": "4",
            "dependencies": {"minecraft":"1.20.1", "fabric-loader":"0.16.14"},
            "files": [
                {"path":"mods/deep/one.jar","hashes":{"sha1": hash},
                 "env":{"client":"required","server":"required"},
                 "downloads":["https://cdn.modrinth.com/data/PROJ/versions/VERSION/one.jar"]},
                {"path":"mods/client.jar","hashes":{},"env":{"server":"unsupported"},
                 "downloads":["https://cdn.modrinth.com/data/CLIENT/versions/V2/client.jar"]},
                {"path":"mods/server.jar","hashes":{},"env":{"client":"unsupported"},
                 "downloads":["https://cdn.modrinth.com/data/SERVER/versions/V3/server.jar"]}
            ]
        })
        .to_string();
        write_fixture_archive(
            &pack,
            &[
                ("modrinth.index.json", index.as_bytes()),
                ("overrides/config/shared.txt", b"shared"),
                ("server-overrides/config/shared.txt", b"server"),
                ("client-overrides/config/shared.txt", b"client"),
            ],
        );
        for target in [Target::Client, Target::Server { keep_client: false }] {
            let mut manifest = modrinth::read_mrpack(&pack).unwrap();
            if target == Target::Client {
                manifest.context.override_dirs =
                    vec!["overrides".into(), "client-overrides".into()];
            }
            let overrides = inspect_overrides(&pack, &manifest.context.override_dirs).unwrap();
            assert_eq!(overrides.len(), 1); // target-specific override may replace shared
            let mut sides = HashMap::new();
            sides.insert("CLIENT".into(), SideType::Both); // cannot undo explicit unsupported
            sides.insert("PROJ".into(), SideType::Client); // never undo explicit required on server
            let plan = select_plan(manifest, target, sides, overrides).unwrap();
            assert_eq!(plan.entries.len(), 2);
            let one = plan
                .entries
                .iter()
                .find(|e| e.project_id == "PROJ")
                .unwrap();
            assert_eq!(one.version_id, "VERSION");
            assert_eq!(relative_path(one).unwrap(), Path::new("mods/deep/one.jar"));
            assert_eq!(plan.context.loader_version, "0.16.14");
            assert!(!plan.entries.iter().any(|e| match target {
                Target::Client => e.project_id == "SERVER",
                Target::Server { .. } => e.project_id == "CLIENT",
            }));
        }
    }

    #[test]
    fn lock_uses_downloaded_bytes_and_records_exact_nested_path() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.mrpack");
        let index = serde_json::json!({
            "name":"Test", "versionId":"4", "dependencies":{"minecraft":"1.20.1","fabric-loader":"0.16.14"},
            "files":[{"path":"mods/deep/one.jar","hashes":{"sha1":crate::util::sha1_hex(b"original")},
                     "downloads":["https://cdn.modrinth.com/data/PROJ/versions/VERSION/one.jar",
                                  "https://fixture.invalid/backup.jar"]}]
        }).to_string();
        write_fixture_archive(&pack, &[("modrinth.index.json", index.as_bytes())]);
        let plan = select_plan(
            modrinth::read_mrpack(&pack).unwrap(),
            Target::Server { keep_client: false },
            HashMap::new(),
            BTreeSet::new(),
        )
        .unwrap();
        let root = dir.path().join("installed");
        std::fs::create_dir_all(root.join("mods/deep")).unwrap();
        let artifact = root.join("mods/deep/one.jar");
        std::fs::write(&artifact, b"original").unwrap();
        plan.verify_downloads(&root).unwrap();
        let receipts = HashMap::from([(
            PathBuf::from("mods/deep/one.jar"),
            "https://fixture.invalid/backup.jar".into(),
        )]);
        let (inst, lock) = plan.instance_and_lock(&root, &receipts).unwrap();
        assert_eq!(inst.instance.loader_version.as_deref(), Some("0.16.14"));
        assert_eq!(lock.minecraft.sha1, "");
        assert_eq!(lock.mods[0].project_id, "PROJ");
        assert_eq!(lock.mods[0].version_id, "VERSION");
        assert_eq!(lock.mods[0].path, "mods/deep");
        assert_eq!(lock.mods[0].url, "https://fixture.invalid/backup.jar");
        assert_eq!(
            lock.mods[0].fallback_urls,
            ["https://cdn.modrinth.com/data/PROJ/versions/VERSION/one.jar"]
        );
        let (_, cached_lock) = plan.instance_and_lock(&root, &HashMap::new()).unwrap();
        assert_eq!(
            cached_lock.mods[0].url,
            "https://cdn.modrinth.com/data/PROJ/versions/VERSION/one.jar"
        );
        assert_eq!(
            cached_lock.mods[0].fallback_urls,
            ["https://fixture.invalid/backup.jar"]
        );
        std::fs::write(artifact, b"overridden").unwrap();
        assert!(plan.verify_downloads(&root).is_err());
        let (_, lock) = plan.instance_and_lock(&root, &receipts).unwrap();
        assert!(lock.mods[0].url.is_empty());
        assert!(lock.mods[0].fallback_urls.is_empty());
        assert_eq!(lock.mods[0].sha1, crate::util::sha1_hex(b"overridden"));
    }
    #[test]
    fn verifies_both_reported_hashes_and_rejects_managed_override() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("test.mrpack");
        let payload = b"original";
        let index = serde_json::json!({
            "dependencies":{"minecraft":"1.20.1"},
            "files":[{"path":"mods/file.jar","hashes":{"sha1":crate::util::sha1_hex(payload),"sha512":"wrong"},
                "downloads":["https://fixture.invalid/file.jar"]}]
        }).to_string();
        write_fixture_archive(&pack, &[("modrinth.index.json", index.as_bytes())]);
        let manifest = modrinth::read_mrpack(&pack).unwrap();
        assert_eq!(manifest.context.loader_type, LoaderType::Vanilla);
        let plan = select_plan(manifest, Target::Client, HashMap::new(), BTreeSet::new()).unwrap();
        let root = dir.path().join("out");
        std::fs::create_dir_all(root.join("mods")).unwrap();
        std::fs::write(root.join("mods/file.jar"), payload).unwrap();
        assert!(plan.verify_downloads(&root).is_err());
        std::fs::write(root.join("mcv.toml"), b"old").unwrap();
        assert!(plan.validate_output(&root).is_err());
        assert_eq!(std::fs::read(root.join("mcv.toml")).unwrap(), b"old");
        write_fixture_archive(
            &pack,
            &[
                ("modrinth.index.json", index.as_bytes()),
                ("overrides/mcv.lock", b"hostile"),
            ],
        );
        assert!(inspect_overrides(&pack, &["overrides".into()]).is_err());
    }
    #[test]
    fn pinned_environment_beats_current_project_metadata_and_infers_only_missing_side() {
        let dir = tempfile::tempdir().unwrap();
        let pack = dir.path().join("env.mrpack");
        let index = serde_json::json!({
            "dependencies":{"minecraft":"1.21.1"},
            "files":[
                {"path":"mods/explicit.jar","hashes":{},"env":{"client":"optional","server":"required"},
                    "downloads":["https://cdn.modrinth.com/data/EXPLICIT/versions/V1/explicit.jar"]},
                {"path":"mods/infer.jar","hashes":{},"env":{"client":"required"},
                    "downloads":["https://cdn.modrinth.com/data/INFER/versions/V2/infer.jar"]},
                {"path":"mods/no_server.jar","hashes":{},"env":{"server":"unsupported"},
                    "downloads":["https://cdn.modrinth.com/data/NO/versions/V3/no_server.jar"]}
            ]
        }).to_string();
        write_fixture_archive(&pack, &[("modrinth.index.json", index.as_bytes())]);
        let sides = HashMap::from([
            ("EXPLICIT".into(), SideType::Client),
            ("INFER".into(), SideType::Client),
            ("NO".into(), SideType::Both),
        ]);
        let plan = select_plan(
            modrinth::read_mrpack(&pack).unwrap(),
            Target::Server { keep_client: false },
            sides.clone(),
            BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(plan.entries.len(), 1);
        let entry = &plan.entries[0];
        assert_eq!(entry.project_id, "EXPLICIT");
        assert_eq!(entry.info.side, SideType::Both);
        assert_eq!(entry.client_env.as_deref(), Some("optional"));
        assert_eq!(entry.server_env.as_deref(), Some("required"));
        assert!(entry.info.is_required);
        let client = select_plan(
            modrinth::read_mrpack(&pack).unwrap(),
            Target::Client,
            sides,
            BTreeSet::new(),
        )
        .unwrap();
        assert_eq!(client.entries.len(), 3);
        let explicit = client
            .entries
            .iter()
            .find(|e| e.project_id == "EXPLICIT")
            .unwrap();
        assert!(!explicit.info.is_required);
        let infer = client
            .entries
            .iter()
            .find(|e| e.project_id == "INFER")
            .unwrap();
        assert_eq!(infer.server_env.as_deref(), Some("unsupported"));
    }
}

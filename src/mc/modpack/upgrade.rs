use super::{PackPlan, Target, build_plan, detect_kind, matches_declared_hashes, relative_path};
use crate::core::config::Config;
use crate::core::instance::{Instance, ModpackSection};
use crate::core::lock::{Lock, LockedMod};
use crate::net::download::Downloader;
use crate::server_pack::models::PackEntry;
use crate::server_pack::ops::{downloader, generator};
use crate::server_pack::sources::CurseForgeSource;
use crate::server_pack::utils::{
    OutputLock, UPGRADE_TRANSACTION_PREFIX, check_output_root, checked_destination,
    safe_destination, validate_relative_path,
};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub(super) const STATE_FILE: &str = ".mcv-pack-state.toml";
const INSTANCE: &str = "mcv.toml";
const LOCK: &str = "mcv.lock";
const RECOVERY_FILE: &str = "recovery.toml";

#[derive(Serialize, Deserialize)]
pub(super) struct PackState {
    schema: u32,
    source: String,
    name: String,
    version: String,
    files: BTreeMap<String, String>,
}

fn sha1(path: &Path) -> Result<String> {
    crate::util::sha1_file(path)
}
fn valid_sha1(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}
fn portable(path: &Path) -> Result<String> {
    let s = path
        .to_str()
        .context("Non-UTF8 pack path")?
        .replace('\\', "/");
    validate_relative_path(&s)?;
    Ok(s)
}

fn pack_paths(plan: &PackPlan) -> Result<BTreeSet<PathBuf>> {
    let mut paths = plan.overrides.clone();
    for entry in &plan.entries {
        paths.insert(relative_path(entry)?.to_path_buf());
    }
    Ok(paths)
}

impl PackState {
    pub(super) fn capture(
        plan: &PackPlan,
        dir: &Path,
        excluded: &BTreeSet<PathBuf>,
    ) -> Result<Self> {
        let mut files = BTreeMap::new();
        for path in pack_paths(plan)? {
            if !excluded.contains(&path) {
                files.insert(portable(&path)?, sha1(&checked_destination(dir, &path)?)?);
            }
        }
        Ok(Self {
            schema: 1,
            source: plan.source.into(),
            name: plan.name.clone(),
            version: plan.version.clone(),
            files,
        })
    }
    fn into_owned(
        self,
        identity: &ModpackSection,
        dir: &Path,
    ) -> Result<BTreeMap<PathBuf, String>> {
        if self.schema != 1
            || self.source != identity.source
            || self.name != identity.name
            || self.version != identity.version
        {
            bail!("Pack ownership record does not match the installed pack");
        }
        let mut result = BTreeMap::new();
        let mut keys = BTreeSet::new();
        for (path, hash) in self.files {
            let relative = validate_relative_path(&path)?;
            if !valid_sha1(&hash) || !keys.insert(path.to_lowercase()) {
                bail!("Invalid pack ownership record");
            }
            checked_destination(dir, &relative)?;
            result.insert(relative, hash);
        }
        Ok(result)
    }
}

fn read_control(dir: &Path, filename: &str) -> Result<Option<Vec<u8>>> {
    let path = checked_destination(dir, Path::new(filename))?;
    match fs::read(path) {
        Ok(bytes) => Ok(Some(bytes)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

fn declared_identity(archive: &Path) -> Result<ModpackSection> {
    let source = detect_kind(archive)?;
    let mut zip = zip::ZipArchive::new(fs::File::open(archive)?)?;
    let manifest_name = if source == "modrinth" {
        "modrinth.index.json"
    } else {
        "manifest.json"
    };
    let count = (0..zip.len())
        .map(|i| {
            zip.by_index(i)
                .map(|entry| usize::from(entry.name() == manifest_name))
        })
        .collect::<std::result::Result<Vec<_>, _>>()?
        .into_iter()
        .sum::<usize>();
    if count != 1 {
        bail!("Archive must contain exactly one pack manifest");
    }
    let mut json = String::new();
    zip.by_name(if source == "modrinth" {
        "modrinth.index.json"
    } else {
        "manifest.json"
    })?
    .read_to_string(&mut json)?;
    let value: serde_json::Value = serde_json::from_str(&json)?;
    let name = value["name"]
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("Archive must declare a pack name")?;
    let version = value[if source == "modrinth" {
        "versionId"
    } else {
        "version"
    }]
    .as_str()
    .filter(|s| !s.trim().is_empty())
    .context("Archive must declare the pack version")?;
    Ok(ModpackSection {
        source: source.into(),
        name: name.into(),
        version: version.into(),
    })
}

fn user_managed(inst: &Instance, entry: &LockedMod) -> bool {
    entry.declared
        || inst
            .dependencies
            .keys()
            .any(|key| entry.keys().contains(key) || entry.names(key))
}

fn old_owned(
    inst: &Instance,
    lock: &Lock,
    dir: &Path,
    receipt: Option<&[u8]>,
) -> Result<BTreeMap<PathBuf, String>> {
    let id = inst
        .modpack
        .as_ref()
        .context("Instance is not an imported pack")?;
    let mut owned = if let Some(bytes) = receipt {
        toml::from_str::<PackState>(std::str::from_utf8(bytes)?)?.into_owned(id, dir)?
    } else {
        let mut known = BTreeMap::new();
        for m in &lock.mods {
            // Older imports mark indexed entries with per-side metadata. Raw overrides
            // and arbitrary locally added files have no reliable ownership baseline.
            if (m.client_env.is_some() || m.server_env.is_some())
                && !user_managed(inst, m)
                && valid_sha1(&m.sha1)
            {
                known.insert(m.relative_path()?, m.sha1.clone());
            }
        }
        known
    };
    for m in &lock.mods {
        let relative = m.relative_path()?;
        if user_managed(inst, m)
            || owned
                .get(&relative)
                .is_some_and(|hash| !hash.eq_ignore_ascii_case(&m.sha1))
        {
            owned.remove(&relative);
        }
    }
    Ok(owned)
}

fn old_lock_paths(lock: &Lock) -> Result<BTreeMap<PathBuf, &LockedMod>> {
    lock.mods
        .iter()
        .map(|m| Ok((m.relative_path()?, m)))
        .collect()
}

fn is_savedata(path: &Path) -> bool {
    path.components()
        .next()
        .is_some_and(|c| c.as_os_str().eq_ignore_ascii_case("saves"))
}
fn removable_artifact(path: &Path) -> bool {
    path.components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .is_some_and(|s| matches!(s, "mods" | "resourcepacks" | "shaderpacks"))
}
fn existing_world(dir: &Path, relative: &Path) -> bool {
    let mut components = relative.components();
    match (components.next(), components.next()) {
        (Some(saves), Some(world)) => dir.join(saves).join(world).exists(),
        _ => false,
    }
}
fn snapshot(dir: &Path, relative: &Path) -> Result<Option<String>> {
    let dest = checked_destination(dir, relative)?;
    if dest.exists() {
        Ok(Some(sha1(&dest)?))
    } else {
        Ok(None)
    }
}

enum Expected<'a> {
    Indexed(&'a PackEntry),
    Override(String),
}
impl Expected<'_> {
    fn matches(&self, dest: &Path, hash: &str) -> Result<bool> {
        match self {
            Self::Indexed(entry) => matches_declared_hashes(entry, dest, hash),
            Self::Override(expected) => Ok(expected.eq_ignore_ascii_case(hash)),
        }
    }
}
fn desired<'a>(plan: &'a PackPlan, overlays: &Path) -> Result<BTreeMap<PathBuf, Expected<'a>>> {
    let mut desired = BTreeMap::new();
    for entry in &plan.entries {
        let hash = &entry.info.hash;
        let len = match entry.info.hash_algo.as_str() {
            "sha1" => 40,
            "sha512" => 128,
            _ => 0,
        };
        if len == 0 || hash.len() != len || !hash.bytes().all(|b| b.is_ascii_hexdigit()) {
            bail!(
                "Upgrade requires a declared checksum for {}",
                relative_path(entry)?.display()
            );
        }
        if entry.sha1.as_ref().is_some_and(|hash| !valid_sha1(hash)) {
            bail!(
                "Invalid declared SHA-1 for {}",
                relative_path(entry)?.display()
            );
        }
        desired.insert(
            relative_path(entry)?.to_path_buf(),
            Expected::Indexed(entry),
        );
    }
    for relative in &plan.overrides {
        desired.insert(
            relative.clone(),
            Expected::Override(sha1(&checked_destination(overlays, relative)?)?),
        );
    }
    validate_pack_paths(desired.keys())?;
    Ok(desired)
}

fn validate_pack_paths<'a>(paths: impl IntoIterator<Item = &'a PathBuf>) -> Result<()> {
    let mut keys = BTreeSet::new();
    for path in paths {
        if !keys.insert(portable(path)?.to_lowercase()) {
            bail!("Case-aliased pack paths");
        }
    }
    for key in &keys {
        for (i, byte) in key.bytes().enumerate() {
            if byte == b'/' && keys.contains(&key[..i]) {
                bail!("Conflicting pack file and parent paths");
            }
        }
    }
    Ok(())
}

fn paths_overlap(a: &str, b: &str) -> bool {
    a == b
        || a.strip_prefix(b)
            .is_some_and(|suffix| suffix.starts_with('/'))
        || b.strip_prefix(a)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

struct Changes {
    mutate: BTreeMap<PathBuf, Option<String>>,
    checked: BTreeMap<PathBuf, Option<String>>,
    write: BTreeSet<PathBuf>,
    excluded: BTreeSet<PathBuf>,
    retained_lock: BTreeSet<PathBuf>,
}

fn plan_changes(
    dir: &Path,
    desired: &BTreeMap<PathBuf, Expected<'_>>,
    owned: &BTreeMap<PathBuf, String>,
    lock: &Lock,
) -> Result<Changes> {
    let locked = old_lock_paths(lock)?;
    let mut map = BTreeMap::new();
    for key in owned.keys().chain(locked.keys()) {
        map.insert(portable(key)?.to_lowercase(), key);
    }
    for path in desired.keys() {
        if let Some(old) = map.get(&portable(path)?.to_lowercase())
            && *old != path
        {
            bail!(
                "Upgrade changes the spelling of an existing managed path: {}",
                path.display()
            );
        }
    }
    for old in &lock.superseded {
        let old_key = old.to_lowercase();
        if desired
            .keys()
            .any(|p| portable(p).is_ok_and(|s| paths_overlap(&s.to_lowercase(), &old_key)))
        {
            bail!("An earlier pending file removal conflicts with this archive: {old}");
        }
    }
    let mut changes = Changes {
        mutate: BTreeMap::new(),
        checked: BTreeMap::new(),
        write: BTreeSet::new(),
        excluded: BTreeSet::new(),
        retained_lock: BTreeSet::new(),
    };
    for (path, expected) in desired {
        let current = snapshot(dir, path)?;
        changes.checked.insert(path.clone(), current.clone());
        let previous = owned.get(path);
        let old_entry = locked.get(path);
        match &current {
            Some(hash) if expected.matches(&dir.join(path), hash)? => {
                if previous.is_none()
                    || previous.is_some_and(|old| !old.eq_ignore_ascii_case(hash))
                    || is_savedata(path)
                {
                    changes.excluded.insert(path.clone());
                    if let Some(m) = old_entry {
                        if !m.sha1.is_empty() && !m.sha1.eq_ignore_ascii_case(hash) {
                            bail!(
                                "Existing locked user file conflicts with the new pack: {}",
                                path.display()
                            );
                        }
                        changes.retained_lock.insert(path.clone());
                    }
                }
            }
            Some(hash)
                if previous.is_some_and(|old| old.eq_ignore_ascii_case(hash))
                    && !is_savedata(path) =>
            {
                changes.mutate.insert(path.clone(), current);
                changes.write.insert(path.clone());
            }
            Some(_) => bail!(
                "Upgrade conflict: existing modified or unowned file {}",
                path.display()
            ),
            None => {
                if (previous.is_none() && old_entry.is_some())
                    || (is_savedata(path) && existing_world(dir, path))
                {
                    bail!("Upgrade conflict: protected user path {}", path.display());
                }
                changes.mutate.insert(path.clone(), None);
                changes.write.insert(path.clone());
            }
        }
    }
    for (relative, hash) in owned {
        if desired.contains_key(relative) || !removable_artifact(relative) {
            continue;
        }
        let current = snapshot(dir, relative)?;
        changes.checked.insert(relative.clone(), current.clone());
        if let Some(actual) = &current {
            if !actual.eq_ignore_ascii_case(hash) {
                bail!(
                    "Upgrade conflict: pack file was modified and cannot be removed: {}",
                    relative.display()
                );
            }
            changes.mutate.insert(relative.clone(), current);
        }
    }
    Ok(changes)
}

fn verify_snapshot(dir: &Path, checked: &BTreeMap<PathBuf, Option<String>>) -> Result<()> {
    for (path, expected) in checked {
        if snapshot(dir, path)? != *expected {
            bail!(
                "Instance file changed during pack operation: {}",
                path.display()
            );
        }
    }
    Ok(())
}

fn write_metadata(path: &Path, value: &impl Serialize) -> Result<()> {
    fs::write(path, toml::to_string_pretty(value)?)?;
    Ok(())
}

struct Operation {
    relative: PathBuf,
    expected: Option<String>,
    staged: Option<(PathBuf, String)>,
    metadata: bool,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct RecoveryManifest {
    schema: u32,
    operations: Vec<RecoveryOperation>,
}

#[derive(Debug, Serialize, Deserialize, PartialEq, Eq)]
struct RecoveryOperation {
    relative_path: String,
    backup: Option<String>,
    old_existed: bool,
    old_sha1: Option<String>,
    new_sha1: Option<String>,
}

/// Persist the planned backup mapping before any original file is moved.
/// This describes intended operations, not a log of completed writes.
fn prepare_recovery_manifest(
    dir: &Path,
    transaction: &Path,
    operations: &[Operation],
) -> Result<()> {
    let operations = operations
        .iter()
        .enumerate()
        .map(|(index, op)| {
            let relative_path = if op.metadata {
                let path = op.relative.to_str().context("Non-UTF8 control path")?;
                if !matches!(path, INSTANCE | LOCK | STATE_FILE) {
                    bail!("Invalid upgrade control path");
                }
                path.to_owned()
            } else {
                portable(&op.relative)?
            };
            Ok(RecoveryOperation {
                relative_path,
                backup: op.expected.as_ref().map(|_| format!("backups/{index}")),
                old_existed: op.expected.is_some(),
                old_sha1: op.expected.clone(),
                new_sha1: op.staged.as_ref().map(|(_, hash)| hash.clone()),
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let manifest = RecoveryManifest {
        schema: 1,
        operations,
    };
    let path = transaction.join(RECOVERY_FILE);
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)?;
    file.write_all(toml::to_string_pretty(&manifest)?.as_bytes())?;
    file.flush()?;
    file.sync_all()?;
    // The mapping and its directory entries must be persisted before mutation.
    // This does not make the whole multi-file upgrade power-loss atomic.
    fs::File::open(transaction)?.sync_all()?;
    fs::File::open(dir)?.sync_all()?;
    Ok(())
}

fn require_no_pending_upgrade(dir: &Path) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        if entry
            .file_name()
            .to_string_lossy()
            .to_ascii_lowercase()
            .starts_with(UPGRADE_TRANSACTION_PREFIX)
        {
            bail!(
                "An active or unfinished pack upgrade exists at {}. Do not remove its files. Check for a running upgrade; otherwise preserve the directory and inspect {RECOVERY_FILE} (if present) before manual recovery.",
                entry.path().display()
            );
        }
    }
    Ok(())
}

struct Journal {
    dest: PathBuf,
    backup: Option<PathBuf>,
    installed_hash: Option<String>,
}

#[derive(Debug)]
struct RollbackIncomplete(String);
impl std::fmt::Display for RollbackIncomplete {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for RollbackIncomplete {}

fn verified_stage(path: &Path, hash: &str) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.file_type().is_symlink() || !sha1(path)?.eq_ignore_ascii_case(hash) {
        bail!("Staged file changed before commit");
    }
    Ok(())
}

fn commit(
    dir: &Path,
    transaction: &Path,
    operations: &[Operation],
    fail_after: Option<usize>,
) -> Result<()> {
    let backups = transaction.join("backups");
    fs::create_dir(&backups)?;
    prepare_recovery_manifest(dir, transaction, operations)?;
    let mut journal = Vec::<Journal>::new();
    let mut dirs = Vec::new();
    let result = (|| -> Result<()> {
        for (index, op) in operations.iter().enumerate() {
            if fail_after == Some(index) {
                bail!("Injected transaction failure");
            }
            if !op.metadata {
                portable(&op.relative)?;
            }
            if let Some((staged, hash)) = &op.staged {
                verified_stage(staged, hash)?;
            }
            let dest = checked_destination(dir, &op.relative)?;
            let present = if dest.exists() {
                Some(sha1(&dest)?)
            } else {
                None
            };
            if present != op.expected {
                bail!("File changed during commit: {}", op.relative.display());
            }
            if op.staged.is_some() && !op.metadata {
                let mut relative = PathBuf::new();
                if let Some(parent) = op.relative.parent() {
                    for component in parent.components() {
                        relative.push(component);
                        let path = dir.join(&relative);
                        if !path.exists() {
                            dirs.push(path);
                        }
                    }
                }
                safe_destination(dir, &op.relative)?;
            }
            let backup = present.map(|_| backups.join(index.to_string()));
            if let Some(path) = &backup {
                fs::rename(&dest, path)?;
            }
            journal.push(Journal {
                dest: dest.clone(),
                backup,
                installed_hash: None,
            });
            if let Some((staged, hash)) = &op.staged {
                // Staging shares the instance filesystem. Publishing a hard link
                // fails rather than overwriting a file that appeared after preflight.
                fs::hard_link(staged, &dest)?;
                journal.last_mut().unwrap().installed_hash = Some(hash.clone());
            }
        }
        Ok(())
    })();
    if let Err(error) = result {
        let mut recovery = Vec::new();
        for entry in journal.into_iter().rev() {
            let relative = entry.dest.strip_prefix(dir)?;
            if let Err(e) = checked_destination(dir, relative) {
                recovery.push(e.to_string());
                continue;
            }
            if let Some(hash) = entry.installed_hash {
                if let Err(e) = verified_stage(&entry.dest, &hash) {
                    recovery.push(format!("{}: {e}", entry.dest.display()));
                    continue;
                }
                if let Err(e) = fs::remove_file(&entry.dest) {
                    recovery.push(e.to_string());
                    continue;
                }
            }
            if let Some(backup) = entry.backup {
                if fs::symlink_metadata(&entry.dest).is_ok() {
                    recovery.push(format!(
                        "File appeared during rollback: {}",
                        entry.dest.display()
                    ));
                    continue;
                }
                if let Err(e) = fs::rename(backup, &entry.dest) {
                    recovery.push(e.to_string());
                }
            }
        }
        for path in dirs.into_iter().rev() {
            let _ = fs::remove_dir(path);
        }
        if !recovery.is_empty() {
            return Err(RollbackIncomplete(format!(
                "Upgrade failed ({error:#}); rollback incomplete: {}",
                recovery.join("; ")
            ))
            .into());
        }
        return Err(error.context("Upgrade rolled back"));
    }
    Ok(())
}

fn commit_transaction(dir: &Path, transaction: tempfile::TempDir, ops: &[Operation]) -> Result<()> {
    if let Err(error) = commit(dir, transaction.path(), ops, None) {
        if error.downcast_ref::<RollbackIncomplete>().is_some() {
            let recovery = transaction.keep();
            bail!(
                "{error:#}; preserve recovery files at {} and inspect {RECOVERY_FILE} before manual recovery",
                recovery.display()
            );
        }
        return Err(error);
    }
    Ok(())
}

fn verify_install_snapshot(dir: &Path, checked: &BTreeMap<PathBuf, Option<String>>) -> Result<()> {
    verify_snapshot(dir, checked)?;
    for (relative, original) in checked {
        if original.is_none() && is_savedata(relative) && existing_world(dir, relative) {
            bail!(
                "Pack install conflict: existing user save {}",
                relative.display()
            );
        }
    }
    Ok(())
}

/// Import into a regular existing client directory without taking ownership of
/// matching user files. All deliverables are resolved in private scratch space.
pub(super) async fn install_plan(
    dl: &Downloader,
    dir: &Path,
    archive: &Path,
    archive_hash: &str,
    plan: &PackPlan,
    proxy: Option<&str>,
) -> Result<()> {
    check_output_root(dir)?;
    if checked_destination(dir, Path::new(".mcvx-launch.toml"))?.exists() {
        bail!("Refusing to import a client pack into a dedicated server directory");
    }
    require_no_pending_upgrade(dir)?;
    plan.validate_output(dir)?;
    let paths = pack_paths(plan)?;
    validate_pack_paths(&paths)?;
    let mut checked = BTreeMap::new();
    let mut excluded = BTreeSet::new();
    for relative in &paths {
        let current = snapshot(dir, relative)?;
        if current.is_some() {
            excluded.insert(relative.clone());
        } else if is_savedata(relative) && existing_world(dir, relative) {
            bail!(
                "Pack install conflict: existing user save {}",
                relative.display()
            );
        }
        checked.insert(relative.clone(), current);
    }

    let scratch = tempfile::tempdir()?;
    let overlays = scratch.path().join("overlays");
    let stage = scratch.path().join("pack");
    fs::create_dir(&overlays)?;
    fs::create_dir(&stage)?;
    generator::extract_overrides(archive, &overlays, &plan.context.override_dirs).await?;
    if crate::util::sha256_file(archive)? != archive_hash {
        bail!("Pack archive changed during preflight");
    }
    // Check known conflicting paths before spending time downloading anything.
    for relative in &plan.overrides {
        if let Some(Some(existing)) = checked.get(relative)
            && !sha1(&checked_destination(&overlays, relative)?)?.eq_ignore_ascii_case(existing)
        {
            bail!(
                "Pack install conflict: existing unowned file {}",
                relative.display()
            );
        }
    }
    for entry in &plan.entries {
        let relative = relative_path(entry)?;
        let Some(Some(existing)) = checked.get(relative) else {
            continue;
        };
        let source = checked_destination(dir, relative)?;
        let hash_known =
            !entry.info.hash.is_empty() || entry.sha1.as_ref().is_some_and(|hash| !hash.is_empty());
        if hash_known && matches_declared_hashes(entry, &source, existing)? {
            fs::copy(source, safe_destination(&stage, relative)?)?;
        } else if hash_known && !plan.overrides.contains(relative) {
            bail!(
                "Pack install conflict: existing unowned file {}",
                relative.display()
            );
        }
    }

    crate::util::info(format!("modpack: {} {}", plan.name, plan.version));
    crate::util::info(format!("downloading {} files...", plan.mods.len()));
    let receipts = downloader::download_all(
        plan.mods.clone(),
        stage.clone(),
        dl.concurrency.max(1),
        false,
        proxy,
    )
    .await?;
    plan.verify_downloads(&stage)?;
    for relative in &plan.overrides {
        fs::copy(
            checked_destination(&overlays, relative)?,
            safe_destination(&stage, relative)?,
        )?;
    }
    if crate::util::sha256_file(archive)? != archive_hash {
        bail!("Pack archive changed during download");
    }
    let mut hashes = BTreeMap::new();
    for relative in &paths {
        let hash = sha1(&checked_destination(&stage, relative)?)?;
        if let Some(existing) = &checked[relative]
            && existing != &hash
        {
            bail!(
                "Pack install conflict: existing unowned file {}",
                relative.display()
            );
        }
        hashes.insert(relative.clone(), hash);
    }

    // Conflict detection and transfers above write nothing into the instance.
    // Once locked, recheck every original path before publishing any new data.
    let _lock = OutputLock::acquire(dir)?;
    require_no_pending_upgrade(dir)?;
    plan.validate_output(dir)?;
    verify_install_snapshot(dir, &checked)?;
    let (instance, mut lock) = plan.instance_and_lock(&stage, &receipts)?;
    lock.validate(&stage)?;
    lock.mods.retain(|entry| {
        entry
            .relative_path()
            .is_ok_and(|relative| !excluded.contains(&relative))
    });
    let state = PackState::capture(plan, &stage, &excluded)?;

    let transaction = tempfile::Builder::new()
        .prefix(UPGRADE_TRANSACTION_PREFIX)
        .tempdir_in(dir)?;
    let artifacts = transaction.path().join("pack");
    fs::create_dir(&artifacts)?;
    let mut ops = Vec::new();
    for (relative, hash) in hashes {
        if excluded.contains(&relative) {
            continue;
        }
        let staged = safe_destination(&artifacts, &relative)?;
        fs::copy(checked_destination(&stage, &relative)?, &staged)?;
        ops.push(Operation {
            relative,
            expected: None,
            staged: Some((staged, hash)),
            metadata: false,
        });
    }
    let instance_staged = transaction.path().join("instance.new");
    let lock_staged = transaction.path().join("lock.new");
    let state_staged = transaction.path().join("state.new");
    write_metadata(&instance_staged, &instance)?;
    write_metadata(&lock_staged, &lock)?;
    write_metadata(&state_staged, &state)?;
    for (relative, staged) in [
        (INSTANCE, instance_staged),
        (LOCK, lock_staged),
        (STATE_FILE, state_staged),
    ] {
        ops.push(Operation {
            relative: relative.into(),
            expected: None,
            staged: Some((staged.clone(), sha1(&staged)?)),
            metadata: true,
        });
    }
    plan.validate_output(dir)?;
    verify_install_snapshot(dir, &checked)?;
    commit_transaction(dir, transaction, &ops)
}

pub async fn upgrade_zip(dl: &Downloader, dir: &Path, archive: &Path, dry_run: bool) -> Result<()> {
    check_output_root(dir)?;
    if checked_destination(dir, Path::new(".mcvx-launch.toml"))?.exists() {
        bail!("Local archive upgrade currently supports client instances only");
    }
    require_no_pending_upgrade(dir)?;
    let _lock = if dry_run {
        None
    } else {
        Some(OutputLock::acquire(dir).with_context(|| {
            "Cannot start pack upgrade: check for an active operation or an unfinished upgrade before removing a stale .mcvx.lock"
        })?)
    };
    require_no_pending_upgrade(dir)?;
    let instance_bytes = read_control(dir, INSTANCE)?.context("Missing mcv.toml")?;
    let lock_bytes = read_control(dir, LOCK)?.context("Missing mcv.lock")?;
    let receipt_bytes = read_control(dir, STATE_FILE)?;
    let old_inst = Instance::load(dir)?;
    let old_lock = Lock::load(dir)?;
    if old_lock.version != 1 {
        bail!(
            "Unsupported pack lock schema {}; refusing to downgrade",
            old_lock.version
        );
    }
    let old_identity = old_inst
        .modpack
        .as_ref()
        .context("Instance has no pack identity")?;
    if old_lock.minecraft.id != old_inst.instance.minecraft {
        bail!("Instance and lock Minecraft versions disagree");
    }
    let archive_hash = crate::util::sha256_file(archive)?;
    let id = declared_identity(archive)?;
    if old_identity.name.trim().is_empty()
        || old_identity.source != id.source
        || old_identity.name != id.name
    {
        bail!("Archive source or declared name does not match the installed pack");
    }
    let cfg = Config::load()?;
    let proxy = (!cfg.proxy_url.is_empty()).then_some(cfg.proxy_url.as_str());
    let plan = build_plan(
        dl,
        archive,
        Target::Client,
        false,
        proxy,
        CurseForgeSource::from_config(&cfg),
    )
    .await?;
    if plan.source != id.source || plan.name != id.name || plan.version != id.version {
        bail!("Archive identity changed while reading");
    }
    let overlays = tempfile::tempdir()?;
    generator::extract_overrides(archive, overlays.path(), &plan.context.override_dirs).await?;
    if crate::util::sha256_file(archive)? != archive_hash {
        bail!("Pack archive changed during preflight");
    }
    let desired = desired(&plan, overlays.path())?;
    let owned = old_owned(&old_inst, &old_lock, dir, receipt_bytes.as_deref())?;
    let changes = plan_changes(dir, &desired, &owned, &old_lock)?;
    let input = fs::canonicalize(archive)?;
    for relative in changes.mutate.keys() {
        let dest = checked_destination(dir, relative)?;
        if fs::canonicalize(dest).is_ok_and(|actual| actual == input) {
            bail!("Upgrade cannot replace the input archive");
        }
    }
    crate::util::info(format!(
        "{} {} -> {}: {} file writes, {} old pack artifacts removed",
        id.name,
        old_identity.version,
        id.version,
        changes.write.len(),
        changes.mutate.len() - changes.write.len()
    ));
    if dry_run {
        for path in changes.mutate.keys() {
            let action = if changes.write.contains(path) {
                "write"
            } else {
                "remove"
            };
            crate::util::info(format!("  {action}: {}", path.display()));
        }
        return Ok(());
    }

    let transaction = tempfile::Builder::new()
        .prefix(UPGRADE_TRANSACTION_PREFIX)
        .tempdir_in(dir)?;
    let stage = transaction.path().join("pack");
    fs::create_dir(&stage)?;
    // A valid unchanged indexed artifact can populate staging without another transfer.
    for entry in &plan.entries {
        let relative = relative_path(entry)?;
        let source = checked_destination(dir, relative)?;
        if source.exists() && matches_declared_hashes(entry, &source, &sha1(&source)?)? {
            fs::copy(&source, safe_destination(&stage, relative)?)?;
        }
    }
    let receipts = downloader::download_all(
        plan.mods.clone(),
        stage.clone(),
        dl.concurrency.max(1),
        false,
        proxy,
    )
    .await?;
    plan.verify_downloads(&stage)?;
    for relative in &plan.overrides {
        fs::copy(
            checked_destination(overlays.path(), relative)?,
            safe_destination(&stage, relative)?,
        )?;
    }
    for (path, expected) in &desired {
        let artifact = checked_destination(&stage, path)?;
        if !expected.matches(&artifact, &sha1(&artifact)?)? {
            bail!("Staged upgrade checksum mismatch: {}", path.display());
        }
    }
    if crate::util::sha256_file(archive)? != archive_hash {
        bail!("Pack archive changed during download");
    }
    let (new_inst, mut new_lock) = plan.instance_and_lock(&stage, &receipts)?;
    new_lock.validate(&stage)?;
    let mut next_inst: toml::Value = toml::from_str(std::str::from_utf8(&instance_bytes)?)?;
    let spec = next_inst
        .as_table_mut()
        .context("Instance spec is not a TOML table")?;
    let section = spec
        .get_mut("instance")
        .and_then(toml::Value::as_table_mut)
        .context("Instance spec has no instance table")?;
    section.insert("minecraft".into(), new_inst.instance.minecraft.into());
    section.insert("loader".into(), new_inst.instance.loader.into());
    if let Some(version) = new_inst.instance.loader_version {
        section.insert("loader_version".into(), version.into());
    } else {
        section.remove("loader_version");
    }
    let pack = spec
        .get_mut("modpack")
        .and_then(toml::Value::as_table_mut)
        .context("Instance spec has no modpack table")?;
    pack.insert("source".into(), id.source.clone().into());
    pack.insert("name".into(), id.name.clone().into());
    pack.insert("version".into(), id.version.clone().into());
    if new_lock.minecraft.id == old_lock.minecraft.id {
        new_lock.minecraft.sha1 = old_lock.minecraft.sha1.clone();
    }
    new_lock.superseded = old_lock.superseded.clone();
    new_lock.solve = None;
    new_lock.mods.retain(|m| {
        m.relative_path()
            .is_ok_and(|path| !changes.excluded.contains(&path))
    });
    for entry in &old_lock.mods {
        let path = entry.relative_path()?;
        if changes.retained_lock.contains(&path)
            || (!desired.contains_key(&path) && !owned.contains_key(&path))
        {
            new_lock.mods.push(entry.clone());
        }
    }
    new_lock.validate(dir)?;
    let state = PackState::capture(&plan, &stage, &changes.excluded)?;
    let mut ops = Vec::new();
    for (relative, current) in &changes.mutate {
        let staged = if changes.write.contains(relative) {
            let path = stage.join(relative);
            Some((path.clone(), sha1(&path)?))
        } else {
            None
        };
        ops.push(Operation {
            relative: relative.clone(),
            expected: current.clone(),
            staged,
            metadata: false,
        });
    }
    let metadata = [
        (INSTANCE, Some(instance_bytes.as_slice())),
        (LOCK, Some(lock_bytes.as_slice())),
        (STATE_FILE, receipt_bytes.as_deref()),
    ];
    let next_instance = transaction.path().join("instance.new");
    let next_lock = transaction.path().join("lock.new");
    let next_state = transaction.path().join("state.new");
    write_metadata(&next_instance, &next_inst)?;
    write_metadata(&next_lock, &new_lock)?;
    write_metadata(&next_state, &state)?;
    for ((filename, expected), staged) in
        metadata
            .into_iter()
            .zip([next_instance, next_lock, next_state])
    {
        if read_control(dir, filename)?.as_deref() != expected {
            bail!("Instance metadata changed during upgrade: {filename}");
        }
        ops.push(Operation {
            relative: PathBuf::from(filename),
            expected: expected.map(crate::util::sha1_hex),
            staged: Some((staged.clone(), sha1(&staged)?)),
            metadata: true,
        });
    }
    verify_snapshot(dir, &changes.checked)?;
    commit_transaction(dir, transaction, &ops)?;
    crate::util::info("modpack upgrade complete.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_pack::utils::write_fixture_archive;

    fn seed(dir: &Path, receipt: bool) {
        for relative in ["mods", "config", "saves/world"] {
            fs::create_dir_all(dir.join(relative)).unwrap();
        }
        for (relative, data) in [
            ("mods/old.jar", b"old pack mod".as_slice()),
            ("mods/user.jar", b"user mod".as_slice()),
            ("config/default.cfg", b"original config".as_slice()),
            ("config/private.cfg", b"personal settings".as_slice()),
            ("saves/world/level.dat", b"user world".as_slice()),
        ] {
            fs::write(dir.join(relative), data).unwrap();
        }
        let mut inst = Instance::new("Custom instance".into(), "1.21.1".into(), "fabric".into());
        inst.instance.loader_version = Some("0.16.14".into());
        inst.launch.memory = "6G".into();
        inst.dependencies.insert("user".into(), "*".into());
        inst.modpack = Some(ModpackSection {
            source: "modrinth".into(),
            name: "Pack A".into(),
            version: "1".into(),
        });
        let mut lock = Lock::new("1.21.1", "");
        for (name, data, declared) in [
            ("old.jar", b"old pack mod".as_slice(), false),
            ("user.jar", b"user mod".as_slice(), true),
        ] {
            lock.mods.push(LockedMod {
                slug: if declared {
                    "user".into()
                } else {
                    "old".into()
                },
                project_id: String::new(),
                version_id: String::new(),
                version_number: String::new(),
                name: name.into(),
                filename: name.into(),
                sha1: crate::util::sha1_hex(data),
                url: String::new(),
                fallback_urls: Vec::new(),
                size: data.len() as i64,
                path: "mods".into(),
                declared,
                dependencies: Vec::new(),
                side: "both".into(),
                client_env: (!declared).then(|| "required".into()),
                server_env: (!declared).then(|| "required".into()),
            });
        }
        write_metadata(&dir.join(INSTANCE), &inst).unwrap();
        write_metadata(&dir.join(LOCK), &lock).unwrap();
        if receipt {
            let state = PackState {
                schema: 1,
                source: "modrinth".into(),
                name: "Pack A".into(),
                version: "1".into(),
                files: BTreeMap::from([
                    (
                        "mods/old.jar".into(),
                        crate::util::sha1_hex(b"old pack mod"),
                    ),
                    (
                        "config/default.cfg".into(),
                        crate::util::sha1_hex(b"original config"),
                    ),
                ]),
            };
            write_metadata(&dir.join(STATE_FILE), &state).unwrap();
        }
    }
    fn make_archive(path: &Path, name: &str, files: serde_json::Value, overlays: &[(&str, &[u8])]) {
        let index = serde_json::json!({"name":name,"versionId":"2","dependencies":{"minecraft":"1.21.1","fabric-loader":"0.16.14"},"files":files}).to_string();
        let mut entries = vec![("modrinth.index.json", index.as_bytes())];
        entries.extend_from_slice(overlays);
        write_fixture_archive(path, &entries);
    }
    fn files(dir: &Path) -> BTreeMap<String, String> {
        fn walk(root: &Path, here: &Path, out: &mut BTreeMap<String, String>) {
            for entry in fs::read_dir(here).unwrap() {
                let entry = entry.unwrap();
                let path = entry.path();
                if entry.file_type().unwrap().is_dir() {
                    walk(root, &path, out);
                } else if entry.file_type().unwrap().is_symlink() {
                    out.insert(
                        path.strip_prefix(root).unwrap().to_string_lossy().into(),
                        format!("symbolic:{}", fs::read_link(&path).unwrap().display()),
                    );
                } else {
                    out.insert(
                        path.strip_prefix(root).unwrap().to_string_lossy().into(),
                        sha1(&path).unwrap(),
                    );
                }
            }
        }
        let mut out = BTreeMap::new();
        walk(dir, dir, &mut out);
        out
    }

    #[tokio::test]
    async fn upgrade_replaces_only_owned_unmodified_paths_and_check_leaves_no_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, true);
        fs::write(dir.join("mods/local.jar"), b"unmanaged").unwrap();
        let mut spec = fs::read_to_string(dir.join(INSTANCE)).unwrap();
        spec.push_str("\n[custom]\nuser_value = \"preserve\"\n");
        fs::write(dir.join(INSTANCE), spec).unwrap();
        let archive = tmp.path().join("pack.mrpack");
        make_archive(
            &archive,
            "Pack A",
            serde_json::json!([]),
            &[
                ("overrides/mods/new.jar", b"new mod"),
                ("overrides/mods/user.jar", b"user mod"),
                ("overrides/mods/local.jar", b"unmanaged"),
                ("overrides/config/default.cfg", b"new defaults"),
            ],
        );
        let dl = Downloader::new(&Config::default());
        let before = files(&dir);
        upgrade_zip(&dl, &dir, &archive, true).await.unwrap();
        assert_eq!(files(&dir), before);
        upgrade_zip(&dl, &dir, &archive, false).await.unwrap();
        assert!(!dir.join("mods/old.jar").exists());
        assert_eq!(fs::read(dir.join("mods/new.jar")).unwrap(), b"new mod");
        assert_eq!(
            fs::read(dir.join("config/default.cfg")).unwrap(),
            b"new defaults"
        );
        assert_eq!(
            fs::read(dir.join("config/private.cfg")).unwrap(),
            b"personal settings"
        );
        assert_eq!(fs::read(dir.join("mods/user.jar")).unwrap(), b"user mod");
        assert_eq!(
            fs::read(dir.join("saves/world/level.dat")).unwrap(),
            b"user world"
        );
        let inst = Instance::load(&dir).unwrap();
        assert_eq!(inst.instance.name, "Custom instance");
        assert_eq!(inst.launch.memory, "6G");
        assert_eq!(inst.modpack.unwrap().version, "2");
        assert!(inst.dependencies.contains_key("user"));
        let raw: toml::Value =
            toml::from_str(&fs::read_to_string(dir.join(INSTANCE)).unwrap()).unwrap();
        assert_eq!(raw["custom"]["user_value"].as_str(), Some("preserve"));
        assert_eq!(fs::read(dir.join("mods/local.jar")).unwrap(), b"unmanaged");
        let lock = Lock::load(&dir).unwrap();
        assert_eq!(lock.mods.len(), 2);
        assert!(
            lock.mods
                .iter()
                .any(|entry| entry.filename == "user.jar" && entry.declared)
        );
        let receipt: PackState =
            toml::from_str(&fs::read_to_string(dir.join(STATE_FILE)).unwrap()).unwrap();
        assert!(receipt.files.contains_key("mods/new.jar"));
        assert!(!receipt.files.contains_key("mods/user.jar"));
        assert!(!receipt.files.contains_key("mods/local.jar"));
        assert!(!lock.mods.iter().any(|entry| entry.filename == "local.jar"));
    }

    #[tokio::test]
    async fn modified_or_unowned_config_and_mismatched_pack_identity_abort_before_writes() {
        let tmp = tempfile::tempdir().unwrap();
        for receipt in [true, false] {
            let dir = tmp.path().join(if receipt { "receipt" } else { "legacy" });
            seed(&dir, receipt);
            if receipt {
                fs::write(dir.join("config/default.cfg"), b"user edited").unwrap();
            }
            let before = files(&dir);
            let archive = tmp.path().join("pack.mrpack");
            make_archive(
                &archive,
                "Pack A",
                serde_json::json!([]),
                &[("overrides/config/default.cfg", b"new defaults")],
            );
            let dl = Downloader::new(&Config::default());
            assert!(
                upgrade_zip(&dl, &dir, &archive, true)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("conflict")
            );
            assert!(upgrade_zip(&dl, &dir, &archive, false).await.is_err());
            assert_eq!(files(&dir), before);
            make_archive(&archive, "Different Pack", serde_json::json!([]), &[]);
            assert!(
                upgrade_zip(&dl, &dir, &archive, false)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("does not match")
            );
            assert_eq!(files(&dir), before);
        }
    }

    #[tokio::test]
    async fn failed_hash_verified_transfer_leaves_old_lock_state_and_files() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, true);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/new.jar", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let (mut stream, _) =
                tokio::time::timeout(std::time::Duration::from_secs(5), listener.accept())
                    .await
                    .unwrap()
                    .unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 3\r\nConnection: close\r\n\r\nbad")
                .await
                .unwrap();
        });
        let archive = tmp.path().join("pack.mrpack");
        make_archive(
            &archive,
            "Pack A",
            serde_json::json!([{"path":"mods/new.jar","hashes":{"sha1":crate::util::sha1_hex(b"good")},"downloads":[url],"env":{"client":"required","server":"required"}}]),
            &[],
        );
        let before = files(&dir);
        let dl = Downloader::new(&Config::default());
        assert!(upgrade_zip(&dl, &dir, &archive, false).await.is_err());
        server.await.unwrap();
        assert_eq!(files(&dir), before);
    }

    #[tokio::test]
    async fn unsafe_paths_and_symbolic_destinations_never_escape_instance() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, true);
        let archive = tmp.path().join("pack.mrpack");
        make_archive(
            &archive,
            "Pack A",
            serde_json::json!([]),
            &[("overrides/../outside", b"escape")],
        );
        let before = files(&dir);
        let dl = Downloader::new(&Config::default());
        assert!(upgrade_zip(&dl, &dir, &archive, false).await.is_err());
        assert_eq!(files(&dir), before);
        make_archive(
            &archive,
            "Pack A",
            serde_json::json!([]),
            &[("overrides/.mcv-pack-state.toml", b"forged receipt")],
        );
        assert!(upgrade_zip(&dl, &dir, &archive, false).await.is_err());
        assert_eq!(files(&dir), before);
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside-file");
            fs::write(&outside, b"untouched").unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("mods/new.jar")).unwrap();
            make_archive(
                &archive,
                "Pack A",
                serde_json::json!([]),
                &[("overrides/mods/new.jar", b"malicious")],
            );
            let before = files(&dir);
            assert!(upgrade_zip(&dl, &dir, &archive, false).await.is_err());
            assert_eq!(files(&dir), before);
            assert_eq!(fs::read(outside).unwrap(), b"untouched");
        }
    }

    #[test]
    fn transaction_failure_after_file_writes_and_lock_replacement_restores_originals() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, true);
        let before = files(&dir);
        let transaction = tempfile::tempdir_in(&dir).unwrap();
        let replacement = transaction.path().join("new");
        let added = transaction.path().join("added");
        let new_lock = transaction.path().join("lock");
        fs::write(&replacement, b"changed").unwrap();
        fs::write(&added, b"fresh").unwrap();
        fs::write(&new_lock, b"new lock").unwrap();
        let ops = vec![
            Operation {
                relative: "mods/new/path.jar".into(),
                expected: None,
                staged: Some((added.clone(), sha1(&added).unwrap())),
                metadata: false,
            },
            Operation {
                relative: "mods/old.jar".into(),
                expected: Some(sha1(&dir.join("mods/old.jar")).unwrap()),
                staged: Some((replacement.clone(), sha1(&replacement).unwrap())),
                metadata: false,
            },
            Operation {
                relative: LOCK.into(),
                expected: Some(sha1(&dir.join(LOCK)).unwrap()),
                staged: Some((new_lock.clone(), sha1(&new_lock).unwrap())),
                metadata: true,
            },
            Operation {
                relative: STATE_FILE.into(),
                expected: Some(sha1(&dir.join(STATE_FILE)).unwrap()),
                staged: None,
                metadata: true,
            },
        ];
        assert!(
            commit(&dir, transaction.path(), &ops, Some(3))
                .unwrap_err()
                .to_string()
                .contains("rolled back")
        );
        let manifest: RecoveryManifest =
            toml::from_str(&fs::read_to_string(transaction.path().join(RECOVERY_FILE)).unwrap())
                .unwrap();
        let expected = RecoveryManifest {
            schema: 1,
            operations: vec![
                RecoveryOperation {
                    relative_path: "mods/new/path.jar".into(),
                    backup: None,
                    old_existed: false,
                    old_sha1: None,
                    new_sha1: Some(crate::util::sha1_hex(b"fresh")),
                },
                RecoveryOperation {
                    relative_path: "mods/old.jar".into(),
                    backup: Some("backups/1".into()),
                    old_existed: true,
                    old_sha1: Some(crate::util::sha1_hex(b"old pack mod")),
                    new_sha1: Some(crate::util::sha1_hex(b"changed")),
                },
                RecoveryOperation {
                    relative_path: LOCK.into(),
                    backup: Some("backups/2".into()),
                    old_existed: true,
                    old_sha1: Some(sha1(&dir.join(LOCK)).unwrap()),
                    new_sha1: Some(crate::util::sha1_hex(b"new lock")),
                },
                RecoveryOperation {
                    relative_path: STATE_FILE.into(),
                    backup: Some("backups/3".into()),
                    old_existed: true,
                    old_sha1: Some(sha1(&dir.join(STATE_FILE)).unwrap()),
                    new_sha1: None,
                },
            ],
        };
        assert_eq!(manifest, expected);
        drop(transaction);
        assert_eq!(files(&dir), before);
        assert!(!dir.join("mods/new").exists());
    }

    #[tokio::test]
    async fn unfinished_transaction_preserves_recovery_files_and_blocks_upgrade() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, true);
        let archive = tmp.path().join("pack.mrpack");
        make_archive(&archive, "Pack A", serde_json::json!([]), &[]);
        let abandoned = dir.join(format!("{UPGRADE_TRANSACTION_PREFIX}abandoned"));
        fs::create_dir_all(abandoned.join("backups")).unwrap();
        fs::write(abandoned.join("backups/0"), b"old data").unwrap();
        fs::write(abandoned.join(RECOVERY_FILE), b"schema = 1").unwrap();
        let before = files(&dir);
        let dl = Downloader::new(&Config::default());
        for dry_run in [true, false] {
            let error = upgrade_zip(&dl, &dir, &archive, dry_run)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("unfinished pack upgrade"), "{error}");
            assert!(error.contains(RECOVERY_FILE), "{error}");
            assert_eq!(files(&dir), before);
        }
    }

    async fn install_fixture(dir: &Path, archive: &Path) -> Result<()> {
        let dl = Downloader::new(&Config::default());
        let plan = build_plan(
            &dl,
            archive,
            Target::Client,
            false,
            None,
            CurseForgeSource::Official,
        )
        .await?;
        install_plan(
            &dl,
            dir,
            archive,
            &crate::util::sha256_file(archive)?,
            &plan,
            None,
        )
        .await
    }

    #[tokio::test]
    async fn initial_import_conflicts_preserve_all_unmanaged_files_before_writes() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, false);
        fs::remove_file(dir.join(INSTANCE)).unwrap();
        fs::remove_file(dir.join(LOCK)).unwrap();
        let archive = tmp.path().join("pack.mrpack");
        let before = files(&dir);
        for path in [
            "overrides/config/default.cfg",
            "overrides/mods/user.jar",
            "overrides/saves/world/level.dat",
            "overrides/saves/world/new.dat",
        ] {
            make_archive(
                &archive,
                "Pack A",
                serde_json::json!([]),
                &[
                    ("overrides/config/fresh.cfg", b"fresh"),
                    (path, b"different bytes"),
                ],
            );
            assert!(install_fixture(&dir, &archive).await.is_err());
            assert_eq!(files(&dir), before, "{path}");
        }
        make_archive(
            &archive,
            "Pack A",
            serde_json::json!([{
                "path":"mods/user.jar",
                "hashes":{"sha1":crate::util::sha1_hex(b"different bytes")},
                "downloads":["https://fixture.invalid/new.jar"]
            }]),
            &[("overrides/config/fresh.cfg", b"fresh")],
        );
        let error = install_fixture(&dir, &archive)
            .await
            .unwrap_err()
            .to_string();
        assert!(error.contains("existing unowned file"), "{error}");
        assert_eq!(files(&dir), before);
        #[cfg(unix)]
        {
            let outside = tmp.path().join("outside");
            fs::create_dir(&outside).unwrap();
            std::os::unix::fs::symlink(&outside, dir.join("link")).unwrap();
            let alias = tmp.path().join("alias");
            std::os::unix::fs::symlink(&dir, &alias).unwrap();
            make_archive(
                &archive,
                "Pack A",
                serde_json::json!([]),
                &[("overrides/link/new.cfg", b"unsafe")],
            );
            let before = files(&dir);
            assert!(install_fixture(&dir, &archive).await.is_err());
            assert!(install_fixture(&alias, &archive).await.is_err());
            assert_eq!(files(&dir), before);
            assert!(fs::read_dir(outside).unwrap().next().is_none());
        }
    }

    #[tokio::test]
    async fn initial_import_does_not_adopt_or_rewrite_identical_user_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, false);
        fs::remove_file(dir.join(INSTANCE)).unwrap();
        fs::remove_file(dir.join(LOCK)).unwrap();
        let archive = tmp.path().join("pack.mrpack");
        let before = files(&dir);
        let user = dir.join("mods/user.jar");
        let modified = fs::metadata(&user).unwrap().modified().unwrap();
        make_archive(
            &archive,
            "Pack A",
            serde_json::json!([{
                "path":"mods/user.jar",
                "hashes":{"sha1":crate::util::sha1_hex(b"user mod")},
                "downloads":["https://fixture.invalid/user.jar"]
            }]),
            &[
                ("overrides/config/default.cfg", b"original config"),
                ("overrides/mods/old.jar", b"old pack mod"),
                ("overrides/mods/new.jar", b"new pack artifact"),
                ("overrides/saves/world/level.dat", b"user world"),
            ],
        );
        install_fixture(&dir, &archive).await.unwrap();
        let after = files(&dir);
        for (path, hash) in before {
            assert_eq!(after.get(&path), Some(&hash));
        }
        assert_eq!(fs::metadata(user).unwrap().modified().unwrap(), modified);
        let lock = Lock::load(&dir).unwrap();
        assert_eq!(lock.mods.len(), 1);
        assert_eq!(lock.mods[0].filename, "new.jar");
        let receipt: PackState =
            toml::from_str(&fs::read_to_string(dir.join(STATE_FILE)).unwrap()).unwrap();
        assert_eq!(receipt.files.keys().collect::<Vec<_>>(), ["mods/new.jar"]);
        assert_eq!(
            fs::read(dir.join("mods/new.jar")).unwrap(),
            b"new pack artifact"
        );
        assert!(!dir.join(".mcvx.lock").exists());
    }

    #[tokio::test]
    async fn upgrade_refuses_unknown_lock_schema_and_superseded_path_overlaps() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("instance");
        seed(&dir, true);
        let archive = tmp.path().join("pack.mrpack");
        make_archive(&archive, "Pack A", serde_json::json!([]), &[]);
        let dl = Downloader::new(&Config::default());
        let mut lock = Lock::load(&dir).unwrap();
        lock.version = 2;
        write_metadata(&dir.join(LOCK), &lock).unwrap();
        let before = files(&dir);
        for dry_run in [true, false] {
            let error = upgrade_zip(&dl, &dir, &archive, dry_run)
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("Unsupported pack lock schema"), "{error}");
            assert_eq!(files(&dir), before);
        }
        lock.version = 1;
        for (superseded, incoming) in [
            ("config/absent", "overrides/config/absent/new.cfg"),
            ("config/absent/old.cfg", "overrides/config/absent"),
        ] {
            lock.superseded = vec![superseded.into()];
            write_metadata(&dir.join(LOCK), &lock).unwrap();
            make_archive(
                &archive,
                "Pack A",
                serde_json::json!([]),
                &[(incoming, b"new")],
            );
            let before = files(&dir);
            for dry_run in [true, false] {
                let error = upgrade_zip(&dl, &dir, &archive, dry_run)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(error.contains("pending file removal"), "{error}");
                assert_eq!(files(&dir), before);
            }
        }
    }
}

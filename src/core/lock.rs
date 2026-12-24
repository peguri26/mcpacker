use crate::server_pack::utils::{check_output_root, checked_destination, validate_relative_path};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Instance lockfile mcv.lock (machine-readable)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Lock {
    pub version: u32,
    pub minecraft: MinecraftLock,
    /// How this lock was solved — enough to tell whether it still matches the declaration
    /// offline (ADR 0002 §7). Absent in locks written before this section existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub solve: Option<SolveLock>,
    /// `"<path>/<filename>"` entries this lock superseded. `sync` deletes them: without the
    /// record they would look like untracked local files and be preserved forever (ADR 0001).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub superseded: Vec<String>,
    #[serde(default)]
    pub mods: Vec<LockedMod>,
}

/// The inputs a resolution was solved for: the target, the channel policy and the routes that
/// answered.
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct SolveLock {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub loader: String,
    /// `if-necessary` | `allow` | `disallow`, named after `uv --prerelease`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub prerelease: String,
    /// Which route answered each registry, as `<registry>:<route>` (`modrinth:official`,
    /// `curseforge:mirror`). One lock can hold entries from two registries, so this is a list; a
    /// lock written before routes were recorded has none, which is *unknown*, not *the same*.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<String>,
    /// `--exclude-newer` cutoff this lock was solved with, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_newer: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct MinecraftLock {
    pub id: String,
    /// SHA-1 checksum of client jar
    pub sha1: String,
}

/// A locked mod entry (including transitive dependencies)
#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct LockedMod {
    pub slug: String,
    pub project_id: String,
    pub version_id: String,
    /// Version number as published (`0.8.13+1.21.1`), so a requirement can be re-evaluated offline
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub version_number: String,
    pub name: String,
    pub filename: String,
    pub sha1: String,
    pub url: String,
    /// Other manifest-declared URLs for the same hash-pinned artifact.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fallback_urls: Vec<String>,
    pub size: i64,
    /// Destination directory: mods / resourcepacks / shaderpacks
    pub path: String,
    /// Whether directly declared in mcv.toml [dependencies]
    #[serde(default)]
    pub declared: bool,
    /// Slugs of direct required dependencies
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub dependencies: Vec<String>,
    /// Environment compatibility: "both" | "client" | "server"
    #[serde(default = "default_both")]
    pub side: String,
    /// Explicit per-side pack requirements, absent on legacy or resolver-created entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_env: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_env: Option<String>,
}

fn default_both() -> String {
    "both".to_string()
}

impl LockedMod {
    pub fn relative_path(&self) -> Result<PathBuf> {
        if self.filename.contains(['/', '\\']) {
            bail!("Locked filename must be a single safe path component");
        }
        let name = if self.path.is_empty() {
            self.filename.clone()
        } else {
            format!("{}/{}", self.path, self.filename)
        };
        validate_relative_path(&name)
    }

    pub fn destination(&self, dir: &Path) -> Result<PathBuf> {
        checked_destination(dir, &self.relative_path()?)
    }

    pub fn is_curseforge(&self) -> bool {
        crate::mc::source::parse_project(&self.project_id).0
            == crate::mc::source::SourceId::CurseForge
    }

    pub fn can_download(&self) -> bool {
        if self.is_curseforge() {
            let (_, qualified) = crate::mc::source::parse_project(&self.project_id);
            qualified
                .strip_prefix("cf:")
                .and_then(|id| id.parse::<u32>().ok())
                .is_some_and(|id| id > 0)
                && self.version_id.parse::<u32>().is_ok_and(|id| id > 0)
                && valid_sha1(&self.sha1)
        } else {
            !self.url.is_empty()
        }
    }

    /// The key this entry is primarily known by: the qualified slug.
    ///
    /// The bare slug stops being an answer once two registries can hold the same slug: a CurseForge
    /// `jei` and a Modrinth `jei` are different projects, and only the qualified key says which one
    /// this is. For the default registry the key *is* the slug, so nothing written earlier changes
    /// meaning.
    pub fn key(&self) -> String {
        let source = crate::mc::source::parse_project(&self.project_id).0;
        match self.slug.trim().is_empty() {
            true => self.project_id.clone(),
            false => crate::mc::source::qualify(source, &self.slug),
        }
    }

    /// Every spelling a declaration may legitimately use for this entry.
    ///
    /// A declaration may name a project by its slug (`sodium`) or its project id (`AANobbMI`), and
    /// for a non-default registry either carries the prefix. Comparing a declaration against the
    /// whole set is what lets `lock --check` work without knowing which spelling the user chose —
    /// while still refusing to let a CurseForge `jei` answer to the bare `jei`, which is Modrinth's.
    pub fn keys(&self) -> Vec<String> {
        let mut keys = Vec::new();
        if !self.slug.trim().is_empty() {
            keys.push(self.key());
        }
        if !self.project_id.trim().is_empty() {
            keys.push(crate::mc::source::canonical(&self.project_id));
        }
        keys
    }

    /// Does this entry describe `name`, given its slug or its project id?
    ///
    /// Matching on the slug alone is not enough: a modpack install records `slug = project_id`
    /// (`AANobbMI`), so the same mod would look like two projects. Entry-to-entry comparisons want
    /// this looser match; comparing a *declaration* wants [`LockedMod::key`].
    pub fn names(&self, name: &str) -> bool {
        (!self.slug.is_empty() && self.slug == name)
            || (!self.project_id.is_empty() && self.project_id == name)
    }

    pub fn is_same_project(&self, other: &LockedMod) -> bool {
        self.names(&other.slug) || (!other.project_id.is_empty() && self.names(&other.project_id))
    }
}

fn portable_key(relative: &Path) -> Result<String> {
    let parts = relative
        .components()
        .map(|c| c.as_os_str().to_str().context("Invalid file path"))
        .collect::<Result<Vec<_>>>()?;
    Ok(parts.join("/").to_lowercase())
}

fn valid_sha1(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn check_sha1(hash: &str) -> Result<()> {
    if !hash.is_empty() && !valid_sha1(hash) {
        bail!("Lock contains an invalid SHA-1 checksum");
    }
    Ok(())
}

fn is_curseforge_url(value: &str) -> bool {
    reqwest::Url::parse(value).is_ok_and(|url| {
        matches!(
            url.host_str(),
            Some(
                "api.curseforge.com"
                    | "edge.forgecdn.net"
                    | "mediafilez.forgecdn.net"
                    | "mod.mcimirror.top"
            )
        )
    })
}

pub fn lock_file(dir: &Path) -> std::path::PathBuf {
    dir.join("mcv.lock")
}

impl Lock {
    #[allow(dead_code)]
    pub fn new(id: &str, sha1: &str) -> Self {
        Lock {
            version: 1,
            minecraft: MinecraftLock {
                id: id.to_string(),
                sha1: sha1.to_string(),
            },
            solve: None,
            superseded: Vec::new(),
            mods: Vec::new(),
        }
    }

    /// Validate both the lock's portable path data and every existing component in the instance.
    /// Legacy root-level entries are represented by path="" and a single filename.
    pub fn validate(&self, dir: &Path) -> Result<()> {
        check_output_root(dir)?;
        check_sha1(&self.minecraft.sha1)?;
        if !self.minecraft.id.is_empty() {
            if self.minecraft.id.contains(['/', '\\']) {
                bail!("Invalid locked Minecraft version");
            }
            validate_relative_path(&self.minecraft.id)?;
        }
        let mut paths = Vec::new();
        for entry in &self.mods {
            check_sha1(&entry.sha1)?;
            if !entry.fallback_urls.is_empty() && !valid_sha1(&entry.sha1) {
                bail!("Fallback URLs require a locked SHA-1");
            }
            for env in [&entry.client_env, &entry.server_env].into_iter().flatten() {
                if !matches!(env.as_str(), "required" | "optional" | "unsupported") {
                    bail!("Invalid locked pack environment requirement");
                }
            }
            let relative = entry.relative_path()?;
            entry.destination(dir)?;
            paths.push(portable_key(&relative)?);
        }
        for entry in &self.superseded {
            let relative = validate_relative_path(entry)?;
            checked_destination(dir, &relative)?;
            paths.push(portable_key(&relative)?);
        }
        let mut unique = std::collections::HashSet::new();
        for path in &paths {
            if !unique.insert(path.as_str()) {
                bail!("Lock contains conflicting destination paths");
            }
        }
        for path in &paths {
            for (index, byte) in path.bytes().enumerate() {
                if byte == b'/' && unique.contains(&path[..index]) {
                    bail!("Lock contains conflicting file and parent paths");
                }
            }
        }
        Ok(())
    }

    /// CurseForge credentials and short-lived signed URLs are not lock data. A numeric
    /// project/file ID and SHA-1 are enough to authorize a fresh transfer at repair time.
    fn remove_curseforge_urls(&mut self) {
        for entry in &mut self.mods {
            if entry.is_curseforge() || is_curseforge_url(&entry.url) {
                if !entry.is_curseforge() {
                    // Old untyped CurseForge imports cannot be re-authorized from a URL.
                    // Retain the source identity so an exporter never treats them as local.
                    entry.project_id = "cf:unknown".to_owned();
                    entry.version_id.clear();
                }
                entry.url.clear();
                entry.fallback_urls.clear();
            } else {
                entry.fallback_urls.retain(|url| !is_curseforge_url(url));
            }
        }
    }

    pub fn load(dir: &Path) -> Result<Self> {
        let path = checked_destination(dir, Path::new("mcv.lock"))?;
        if !path.exists() {
            bail!("{} not found (run 'mcv lock' first)", path.display());
        }
        let text = fs::read_to_string(&path).context("failed to read mcv.lock")?;
        let mut lock: Lock = toml::from_str(&text).context("failed to parse mcv.lock")?;
        lock.validate(dir)?;
        lock.remove_curseforge_urls();
        Ok(lock)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        self.validate(dir)?;
        let path = checked_destination(dir, Path::new("mcv.lock"))?;
        let mut safe = self.clone();
        safe.remove_curseforge_urls();
        let text = toml::to_string_pretty(&safe)?;
        use std::io::Write;
        let mut file = tempfile::NamedTempFile::new_in(dir)?;
        file.write_all(text.as_bytes())?;
        file.as_file().sync_all()?;
        checked_destination(dir, Path::new("mcv.lock"))?;
        file.persist(path)
            .map_err(|e| e.error)
            .context("failed to write mcv.lock")?;
        Ok(())
    }

    /// Update Minecraft version ID and client jar SHA-1 without discarding existing mods
    pub fn update_minecraft(&mut self, id: &str, sha1: &str) {
        self.minecraft.id = id.to_string();
        self.minecraft.sha1 = sha1.to_string();
    }

    /// Load the lock, or start an empty one when the file does not exist yet.
    ///
    /// A lock that exists but cannot be read or parsed is an error: treating it as "no lock
    /// yet" let the next `add`/`update`/`lock` overwrite it, losing entries that exist only
    /// in the lockfile (local files, `--no-save` adds, modpack installs).
    pub fn load_or_new(dir: &Path) -> Result<Self> {
        if !checked_destination(dir, Path::new("mcv.lock"))?.exists() {
            return Ok(Lock {
                version: 1,
                minecraft: MinecraftLock {
                    id: String::new(),
                    sha1: String::new(),
                },
                solve: None,
                superseded: Vec::new(),
                mods: Vec::new(),
            });
        }
        Self::load(dir)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(slug: &str, project_id: &str) -> LockedMod {
        LockedMod {
            slug: slug.to_string(),
            project_id: project_id.to_string(),
            version_id: String::new(),
            version_number: String::new(),
            name: String::new(),
            filename: String::new(),
            sha1: String::new(),
            url: String::new(),
            fallback_urls: Vec::new(),
            size: 0,
            path: "mods".to_string(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".to_string(),
            client_env: None,
            server_env: None,
        }
    }

    fn disk_entry(path: &str, filename: &str) -> LockedMod {
        let mut item = entry("mod", "mod");
        item.path = path.to_owned();
        item.filename = filename.to_owned();
        item.sha1 = crate::util::sha1_hex(b"artifact");
        item
    }

    #[test]
    fn rejects_absolute_parent_reserved_conflicting_and_invalid_hash_paths() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        for (path, filename) in [
            ("..", "outside.jar"),
            ("/tmp", "outside.jar"),
            ("mods", "../outside.jar"),
            ("C:/outside", "mod.jar"),
            ("mods", "nested/file.jar"),
            ("", "mcv.lock"),
            ("", ".mcvx-launch.toml"),
            ("mods/../config", "mod.jar"),
        ] {
            let mut lock = Lock::new("1.21.1", "");
            lock.mods.push(disk_entry(path, filename));
            fs::write(lock_file(root), toml::to_string(&lock).unwrap()).unwrap();
            assert!(Lock::load(root).is_err(), "{path}/{filename}");
        }
        for second in [
            disk_entry("MODS", "A.jar"),
            disk_entry("mods/a.jar", "other.jar"),
        ] {
            let mut lock = Lock::new("1.21.1", "");
            lock.mods = vec![disk_entry("mods", "a.jar"), second];
            assert!(lock.validate(root).is_err());
        }
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(disk_entry("mods", "a.jar"));
        lock.superseded = vec!["../outside.jar".to_owned()];
        assert!(lock.validate(root).is_err());
        lock.superseded = vec!["MODS/A.jar".to_owned()];
        assert!(lock.validate(root).is_err());
        lock.superseded.clear();
        lock.mods[0].sha1 = "not-a-hash".into();
        assert!(lock.validate(root).is_err());
    }

    #[test]
    fn accepts_root_and_nested_file_paths_and_removes_signed_curseforge_urls() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut lock = Lock::new("1.21.1", "");
        let mut cf = disk_entry("mods/nested", "a.jar");
        cf.project_id = "cf:123".into();
        cf.version_id = "456".into();
        cf.url = "https://edge.forgecdn.net/files/1/2/a.jar?token=nonsecret-fixture".into();
        lock.mods = vec![disk_entry("", "options.txt"), cf];
        lock.save(root).unwrap();
        let text = fs::read_to_string(lock_file(root)).unwrap();
        assert!(!text.contains("nonsecret-fixture"));
        let decoded = Lock::load(root).unwrap();
        assert_eq!(
            decoded.mods[0].destination(root).unwrap(),
            root.join("options.txt")
        );
        assert_eq!(
            decoded.mods[1].destination(root).unwrap(),
            root.join("mods/nested/a.jar")
        );
        assert!(decoded.mods[1].url.is_empty());
        assert!(decoded.mods[1].can_download());
    }

    #[test]
    fn legacy_untyped_curseforge_urls_become_non_exportable_identity() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let mut lock = Lock::new("1.21.1", "");
        let mut cf = disk_entry("mods", "cf.jar");
        cf.project_id.clear();
        cf.url = "https://mediafilez.forgecdn.net/files/1/2/cf.jar?token=nonsecret-fixture".into();
        lock.mods.push(cf);
        fs::write(lock_file(root), toml::to_string(&lock).unwrap()).unwrap();
        let decoded = Lock::load(root).unwrap();
        assert!(decoded.mods[0].is_curseforge());
        assert!(!decoded.mods[0].can_download());
        assert!(decoded.mods[0].url.is_empty());
        decoded.save(root).unwrap();
        assert!(
            !fs::read_to_string(lock_file(root))
                .unwrap()
                .contains("nonsecret-fixture")
        );
    }

    #[cfg(unix)]
    #[test]
    fn refuses_symlink_root_directory_file_and_control_lock() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().join("instance");
        let outside = temp.path().join("outside");
        fs::create_dir_all(&root).unwrap();
        fs::create_dir_all(&outside).unwrap();
        let sentinel = outside.join("sentinel.jar");
        fs::write(&sentinel, b"do not touch").unwrap();
        symlink(&outside, root.join("mods")).unwrap();
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(disk_entry("mods", "sentinel.jar"));
        fs::write(lock_file(&root), toml::to_string(&lock).unwrap()).unwrap();
        assert!(Lock::load(&root).is_err());
        fs::remove_file(root.join("mods")).unwrap();
        symlink(&sentinel, root.join("file.jar")).unwrap();
        lock.mods = vec![disk_entry("", "file.jar")];
        assert!(lock.validate(&root).is_err());
        lock.mods.clear();
        lock.superseded.push("file.jar".to_owned());
        assert!(lock.validate(&root).is_err());
        lock.superseded.clear();
        let alias = temp.path().join("alias");
        symlink(&root, &alias).unwrap();
        assert!(lock.save(&alias).is_err());
        fs::remove_file(lock_file(&root)).unwrap();
        symlink(&sentinel, lock_file(&root)).unwrap();
        assert!(Lock::save(&lock, &root).is_err());
        assert!(Lock::load(&root).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"do not touch");
    }

    #[test]
    fn optional_fallback_urls_are_backward_compatible() {
        let mut item = entry("mod", "mod");
        let old = toml::to_string(&item).unwrap();
        assert!(!old.contains("fallback_urls"));
        let decoded: LockedMod = toml::from_str(&old).unwrap();
        assert!(decoded.fallback_urls.is_empty());
        item.fallback_urls
            .push("https://example.invalid/fallback.jar".to_owned());
        let new = toml::to_string(&item).unwrap();
        let decoded: LockedMod = toml::from_str(&new).unwrap();
        assert_eq!(decoded.fallback_urls, item.fallback_urls);
    }

    #[test]
    fn the_same_project_under_two_names_is_recognised() {
        // A modpack install records `slug = project_id`; `mcv add sodium` records the slug. Both
        // name one project, and treating them as two is what put two jars in `mods/`.
        let pack_entry = entry("AANobbMI", "AANobbMI");
        let canonical = entry("sodium", "AANobbMI");

        assert!(pack_entry.is_same_project(&canonical));
        assert!(!entry("sodium", "AANobbMI").is_same_project(&entry("lithium", "gvQqBUqZ")));
    }

    #[test]
    fn an_entry_answers_to_every_spelling_a_declaration_may_use() {
        // Two registries can both publish a `jei`, and a declaration answers for exactly one of
        // them: the bare slug is the default registry's, so the other one has to be qualified.
        assert_eq!(entry("sodium", "AANobbMI").key(), "sodium");
        assert_eq!(entry("jei", "cf:238222").key(), "cf:jei");
        assert_ne!(
            entry("jei", "cf:238222").key(),
            entry("jei", "MRLYID").key(),
            "same slug, different registry, different project"
        );

        // Entry-to-entry comparison stays tolerant: a modpack's `slug = project_id` entry is the
        // same project as the one `add` recorded.
        let cf = entry("jei", "cf:238222");
        assert!(cf.names("jei"));
        assert!(cf.names("cf:238222"));
        assert!(!cf.names("cf:jei"), "only the key carries the registry");
    }

    #[test]
    fn a_declaration_may_use_a_slug_or_a_project_id() {
        // Both spellings are documented and accepted by the index, so a lock entry has to answer to
        // both — otherwise `lock --check` calls a lock stale immediately after writing it.
        let mut sodium = entry("sodium", "AANobbMI");
        assert_eq!(sodium.keys(), vec!["sodium", "AANobbMI"]);

        let mut cf = entry("jei", "cf:238222");
        assert_eq!(cf.keys(), vec!["cf:jei", "cf:238222"]);
        assert!(
            !cf.keys().contains(&"jei".to_string()),
            "the bare slug belongs to whichever registry is the default"
        );

        // An entry with nothing but an id still has a spelling.
        sodium.slug = String::new();
        assert_eq!(sodium.keys(), vec!["AANobbMI"]);
        cf.slug = String::new();
        assert_eq!(cf.keys(), vec!["cf:238222"]);
    }
}

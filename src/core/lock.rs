use std::fs;
use std::path::Path;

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
}

fn default_both() -> String {
    "both".to_string()
}

impl LockedMod {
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
        self.names(&other.slug)
            || (!other.project_id.is_empty() && self.names(&other.project_id))
    }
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

    pub fn load(dir: &Path) -> Result<Self> {
        let path = lock_file(dir);
        if !path.exists() {
            bail!("{} not found (run 'mcv lock' first)", path.display());
        }
        let text = fs::read_to_string(&path).context("failed to read mcv.lock")?;
        let lock: Lock = toml::from_str(&text).context("failed to parse mcv.lock")?;
        Ok(lock)
    }

    pub fn save(&self, dir: &Path) -> Result<()> {
        let text = toml::to_string_pretty(self)?;
        fs::write(lock_file(dir), text).context("failed to write mcv.lock")?;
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
        if !lock_file(dir).exists() {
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
            size: 0,
            path: "mods".to_string(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".to_string(),
        }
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

//! Registry index: the [`CandidateIndex`] the resolver actually reads.
//!
//! The resolver is pure and synchronous; this module is the only part that talks to a registry.
//! It turns Modrinth metadata into [`Candidate`]s, caches the per-project facts with a TTL, and
//! drives the fetch → solve → fetch loop until the answer stops changing.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::core::lock::Lock;
use crate::core::paths;
use crate::mc::jarfacts::{self, JarFacts};
use crate::mc::modrinth::{self, Project, Version};
use crate::mc::resolve::{
    Candidate, CandidateIndex, Channel, Declared, Diagnostic, DiagnosticKind, Edge, EdgeKind,
    Environment, Known, Provenance, Requirement, Resolution, Severity, Target, resolve,
};
use crate::mc::source::{self, SourceId};
use crate::net::download::Downloader;

/// How long a cached candidate list is trusted. Registry facts are mutable upstream (versions get
/// archived, dependency edges get edited), so unlike the artifact cache this one expires.
const TTL: Duration = Duration::from_secs(3600);

/// Bounded fetch-and-re-resolve rounds: a resolution discovers deeper dependencies as it goes, but
/// a pathological graph must not loop forever. The jar budget in [`Budget`] is the bound that
/// actually binds for reading candidates; this one covers metadata and lets both interleave.
pub const MAX_ROUNDS: usize = 16;

/// One project's candidate material, as cached on disk.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedProject {
    pub fetched_at: u64,
    pub slug: String,
    pub project_id: String,
    pub project_type: String,
    /// Project-level side, used only when a version carries no `environment` of its own — the
    /// project fields are deprecated upstream but remain the only fallback.
    pub client_side: String,
    pub server_side: String,
    pub versions: Vec<Version>,
}

impl CachedProject {
    pub fn from_parts(project: &Project, versions: Vec<Version>) -> Self {
        CachedProject {
            fetched_at: now(),
            slug: project.slug.clone(),
            project_id: project.id.clone(),
            project_type: project.project_type.clone(),
            client_side: project.client_side.clone(),
            server_side: project.server_side.clone(),
            versions,
        }
    }

    /// Every version that could be installed, newest first (the registry returns them that way).
    pub fn candidates(&self) -> Vec<Candidate> {
        self.versions
            .iter()
            .filter_map(|v| self.candidate(v))
            .collect()
    }

    fn candidate(&self, version: &Version) -> Option<Candidate> {
        let file = version
            .files
            .iter()
            .find(|f| f.primary)
            .or_else(|| version.files.first())?;
        // A version whose file names no SHA-1 cannot be locked, so it is not a candidate at all.
        let sha1 = file.hashes.get("sha1")?.clone();
        Some(Candidate {
            project: self.project_id.clone(),
            slug: self.slug.clone(),
            name: version.name.clone(),
            version_id: version.id.clone(),
            version_number: version.version_number.clone(),
            channel: channel_of(&version.version_type),
            game_versions: version.game_versions.clone(),
            loaders: version.loaders.clone(),
            environment: environment_of(&version.environment, &self.client_side, &self.server_side),
            published: version.date_published.clone(),
            sha1,
            filename: file.filename.clone(),
            url: file.url.clone(),
            size: file.size,
            path: modrinth::mod_dir(&self.project_type).to_string(),
            dependencies: edges(&version.dependencies),
        })
    }
}

fn channel_of(version_type: &str) -> Channel {
    match version_type {
        "beta" => Channel::Beta,
        "alpha" => Channel::Alpha,
        // Modrinth's set is closed; an unknown value means this parser is behind, and hiding the
        // version would be worse than treating it as released.
        _ => Channel::Release,
    }
}

fn environment_of(version: &str, client_side: &str, server_side: &str) -> Environment {
    match version {
        "client_only" | "client_only_server_optional" | "singleplayer_only" => {
            Environment::ClientOnly
        }
        "server_only" | "server_only_client_optional" | "dedicated_server_only" => {
            Environment::ServerOnly
        }
        "client_and_server" | "client_or_server" | "client_or_server_prefers_both" => {
            Environment::ClientAndServer
        }
        // Empty or `unknown`: fall back to the deprecated project-level fields.
        _ => match (client_side, server_side) {
            ("unsupported", _) => Environment::ServerOnly,
            (_, "unsupported") => Environment::ClientOnly,
            ("", "") | ("unknown", "unknown") => Environment::Unknown,
            _ => Environment::ClientAndServer,
        },
    }
}

fn edges(dependencies: &[modrinth::Dependency]) -> Vec<Edge> {
    dependencies
        .iter()
        .filter_map(|d| {
            let project = d.project_id.clone()?;
            let kind = match d.dependency_type.as_str() {
                "required" => EdgeKind::Required,
                "optional" => EdgeKind::Optional,
                "incompatible" => EdgeKind::Incompatible,
                "embedded" => EdgeKind::Embedded,
                _ => return None,
            };
            // Modrinth declares no version ranges, and a parent's `version_id` is a hint rather
            // than a constraint, so the requirement stays `Any` and the newest compatible version
            // wins (ADR 0002).
            Some(Edge {
                project,
                kind,
                requirement: Requirement::Any,
                provenance: Provenance::Registry,
            })
        })
        .collect()
}

/// A jar we have bytes for: what it declares, and which project it belongs to.
#[derive(Debug, Clone)]
pub struct InstalledArtifact {
    pub sha1: String,
    /// The Modrinth project id the entry was locked from (empty for a local file).
    pub project: String,
    pub slug: String,
    pub facts: JarFacts,
}

/// Read what an instance's installed jars declare, so a resolution can refine itself.
///
/// Missing files and unreadable jars contribute nothing: this only ever adds facts.
pub fn installed_facts(dir: &std::path::Path, lock: &Lock) -> Vec<InstalledArtifact> {
    lock.mods
        .iter()
        .filter(|m| m.path == "mods")
        .filter_map(|m| {
            let path = dir.join(&m.path).join(&m.filename);
            if !path.exists() {
                return None;
            }
            let facts = jarfacts::read_cached(&m.sha1, &path).ok()?;
            Some(InstalledArtifact {
                sha1: m.sha1.clone(),
                project: m.project_id.clone(),
                slug: m.slug.clone(),
                facts,
            })
        })
        .collect()
}

/// An in-memory snapshot of the projects looked at so far.
#[derive(Default, Clone)]
pub struct RegistryIndex {
    projects: HashMap<String, CachedProject>,
    /// Project id and slug both resolve to the canonical slug.
    aliases: HashMap<String, String>,
    /// Facts for artifacts we have bytes for, keyed by SHA-1.
    installed: HashMap<String, InstalledArtifact>,
}

impl RegistryIndex {
    pub fn insert(&mut self, entry: CachedProject) {
        // Two registries can hold a project with the same slug — CurseForge has a `jei` and so does
        // Modrinth — so only the bare slug of the default registry is an alias, and every alias of
        // a non-default registry is qualified. A key nobody qualified is not matched to something
        // it might not mean.
        let source = source::parse_project(&entry.project_id).0;
        let canonical = canonical_key(source, &entry.slug);
        for key in [
            entry.project_id.clone(),
            source::qualify(source, &entry.slug),
        ] {
            self.aliases.insert(key, canonical.clone());
        }
        self.projects.insert(canonical, entry);
    }

    pub fn insert_installed(&mut self, artifact: InstalledArtifact) {
        self.installed.insert(artifact.sha1.clone(), artifact);
    }

    /// Which project answers a module id, and whether comparing against that project's version is
    /// meaningful at all.
    ///
    /// The bytes we own are authoritative — a jar that provides an id knows its own project — and
    /// the registry is the fallback, by slug, for ids we have never met in a jar.
    fn provider_of(&self, id: &str) -> Option<Provider> {
        for found in self.installed.values() {
            if let Some(entry) = found.facts.provider(id) {
                return Some(Provider {
                    project: match found.project.is_empty() {
                        true => found.slug.clone(),
                        false => found.project.clone(),
                    },
                    // A project's version is the module's version only when the module *is* the
                    // jar's own top-level mod, not one it bundles (Fabric API's modules).
                    own_id: !entry.bundled && entry.id == id,
                });
            }
        }
        self.projects
            .values()
            .find(|entry| entry.slug == id)
            .map(|entry| Provider {
                project: entry.project_id.clone(),
                own_id: true,
            })
    }
}

/// A project that answers a module id.
struct Provider {
    project: String,
    /// True when the version to compare a requirement against is this project's own version.
    own_id: bool,
}

impl CandidateIndex for RegistryIndex {
    fn lookup(&self, project: &str) -> Known {
        // Normalise first: `mr:sodium`, `modrinth:sodium` and `sodium` are one key, and an input
        // that is not normalised here would miss the alias map entirely and look unindexed.
        let wanted = source::canonical(project);
        let key = self
            .aliases
            .get(&wanted)
            .map(String::as_str)
            .unwrap_or(&wanted);
        match self.projects.get(key) {
            Some(entry) => Known::Project {
                // The *map* key, not the display slug: the solver dedupes on this, and two
                // registries can both publish a `jei`. Bare `jei` would make the second one look
                // like a project it had already handled.
                canonical: key.to_string(),
                candidates: entry.candidates(),
            },
            None => Known::Unindexed,
        }
    }

    /// What a jar's own metadata declares, in the resolver's vocabulary.
    ///
    /// The facts come from the instance's installed jars when it has them, and otherwise from the
    /// content-addressed fact cache: a candidate whose bytes we have read before is still known,
    /// even after the lock moved on to another version. Without that, the resolver can ping-pong
    /// between two versions it has already judged — one of them known only by cache.
    fn jar_edges(&self, sha1: &str) -> Vec<Edge> {
        let owned = self.installed.get(sha1).map(|artifact| &artifact.facts);
        let facts = match owned {
            Some(facts) => Some(facts.clone()),
            None => jarfacts::cached(sha1),
        };
        let Some(facts) = facts else {
            return Vec::new();
        };
        let mut out = Vec::new();
        // Bundled modules are internal: their dependencies are siblings inside the same jar.
        for entry in facts.mods.iter().filter(|m| !m.bundled) {
            for dep in &entry.deps {
                if jarfacts::is_platform_id(&dep.id) {
                    continue;
                }
                let provider = self.provider_of(&dep.id);
                let project = match &provider {
                    Some(found) => found.project.clone(),
                    None => dep.id.clone(),
                };
                // A range can only be judged against the version of the module that declares it.
                // When the provider is a bundle or a mere `provides` shim, the two numbers are
                // unrelated and presence is all we can ask for; when the provider is unknown, the
                // id is normally the project itself, and the resolver reports `Unknown` rather
                // than a violation if it cannot match it.
                let requirement = match (&dep.range, &provider) {
                    (Some(range), Some(found)) if !found.own_id => Requirement::Any,
                    (Some(range), _) => Requirement::Module {
                        range: range.clone(),
                        dialect: dep.dialect,
                    },
                    (None, _) => Requirement::Any,
                };
                out.push(Edge {
                    project,
                    kind: match dep.kind {
                        jarfacts::DepKind::Required => EdgeKind::Required,
                        jarfacts::DepKind::Optional => EdgeKind::Optional,
                        jarfacts::DepKind::Breaks => EdgeKind::Incompatible,
                    },
                    requirement,
                    provenance: Provenance::Jar,
                });
            }
        }
        out
    }
}

/// The key a project is stored and looked up under: bare for the default registry, prefixed
/// otherwise.
fn canonical_key(source: SourceId, slug: &str) -> String {
    source::qualify(source, slug)
}

/// A cache file name for a project key.
///
/// A key can hold `:` (the registry prefix) and `@` (the target a CurseForge answer was narrowed
/// to), and neither is legal in a Windows file name — an unsanitised key would make every cache
/// write fail there. The short hash keeps two keys that differ only in such a character apart,
/// because serving one project's cached facts for another is exactly the kind of quiet wrong answer
/// this cache must not produce.
fn cache_file_stem(key: &str) -> String {
    let mut stem = String::with_capacity(key.len());
    let mut replaced = false;
    for c in key.chars() {
        match c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
            true => stem.push(c),
            false => {
                replaced = true;
                stem.push('_');
            }
        }
    }
    if stem.trim_matches(['.', '_', '-']).is_empty() {
        return "unknown".to_string();
    }
    match replaced {
        true => format!(
            "{stem}-{}",
            crate::util::prefix(&crate::util::sha1_hex(key.as_bytes()), 8)
        ),
        false => stem,
    }
}

/// On-disk cache of per-project facts.
pub struct MetadataCache {
    /// `None` uses the standard location; tests point this at a temp directory.
    dir: Option<PathBuf>,
    ttl: Duration,
}
impl Default for MetadataCache {
    fn default() -> Self {
        Self::new()
    }
}

impl MetadataCache {
    pub fn new() -> Self {
        MetadataCache {
            dir: None,
            ttl: TTL,
        }
    }

    /// Tests point this at a temp directory; the TTL stands in for "too old to trust".
    #[cfg(test)]
    pub fn with_dir(dir: &std::path::Path, ttl: Duration) -> Self {
        MetadataCache {
            dir: Some(dir.to_path_buf()),
            ttl,
        }
    }

    fn path(&self, source: SourceId, project: &str) -> PathBuf {
        let stem = cache_file_stem(project);
        match &self.dir {
            Some(dir) => dir.join(format!("{stem}.json")),
            None => paths::index_project_path(source.as_str(), &stem),
        }
    }

    /// A fresh cached entry, or `None` when it is missing, unreadable, or past its TTL.
    pub fn load(&self, source: SourceId, project: &str) -> Option<CachedProject> {
        let text = std::fs::read_to_string(self.path(source, project)).ok()?;
        let entry: CachedProject = serde_json::from_str(&text).ok()?;
        if now().saturating_sub(entry.fetched_at) < self.ttl.as_secs() {
            Some(entry)
        } else {
            None
        }
    }

    pub fn store(&self, source: SourceId, project: &str, entry: &CachedProject) -> Result<()> {
        let path = self.path(source, project);
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        std::fs::write(&path, serde_json::to_string(entry)?)
            .with_context(|| format!("failed to write {}", path.display()))?;
        Ok(())
    }
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Project facts from the cache, or from the registry that owns the key, when the cache is cold or
/// expired.
///
/// The key says which registry answers: a bare key is Modrinth, `cf:<id>` is CurseForge. Both are
/// cached separately, so two configurations reading the same registry through different routes
/// cannot silently share an answer. `target` is what a registry may narrow its answer to, and it is
/// part of a CurseForge cache key because that answer depends on it.
pub async fn project_meta(
    dl: &Downloader,
    cache: &MetadataCache,
    project: &str,
    target: Option<&Target>,
) -> Result<CachedProject> {
    let (source, key) = source::parse_project(project);
    // Modrinth's version list is unfiltered, so it is the same answer for every target. A
    // CurseForge list was narrowed to one, and caching that under the project alone would make a
    // later lock for another Minecraft version look like "no version supports this".
    let cache_key = match (source, target) {
        (SourceId::CurseForge, Some(target)) => format!(
            "{key}@{}-{}",
            scope_part(&target.minecraft),
            scope_part(&target.loader)
        ),
        _ => key.clone(),
    };
    if let Some(hit) = cache.load(source, &cache_key) {
        return Ok(hit);
    }
    let entry = match source {
        SourceId::Modrinth => {
            let proj = modrinth::get_project(dl, &key).await?;
            // Unfiltered on purpose: the resolver needs every version to answer "what does this
            // support" and "what is the newest supported version" in its diagnostics.
            let versions = modrinth::get_versions(dl, &proj.id, "", "", &proj.project_type).await?;
            CachedProject::from_parts(&proj, versions)
        }
        SourceId::CurseForge => crate::mc::curseforge::project_meta(dl, &key, target).await?,
    };
    if let Err(e) = cache.store(source, &cache_key, &entry) {
        crate::util::warn(format!(
            "could not cache index metadata for {}: {e:#}",
            entry.slug
        ));
    }
    Ok(entry)
}

/// A target part safe to put in a file name.
fn scope_part(value: &str) -> String {
    crate::util::safe_file_name(value).unwrap_or_else(|| "unknown".to_string())
}

/// Registered candidates whose jar we would have to read to judge them.
///
/// Reading a candidate means downloading its jar (a few hundred KB to a few MB) and parsing the
/// metadata inside. That is the only place a mod's conflicts are written down in a form the
/// registry does not expose, so it is worth the bytes — within a budget.
#[derive(Debug, Clone, Copy)]
pub struct Budget {
    /// Whether jars may be downloaded at all.
    pub fetch: bool,
    /// How many jars one solve may download.
    pub jars: usize,
    /// How many bytes one solve may download.
    pub bytes: u64,
}

/// Twelve jars is enough to walk past a handful of conflicts, and small enough that a resolution
/// never turns into a package manager's worth of traffic on a connection the user is paying for.
pub const MAX_FETCH_JARS: usize = 12;
pub const MAX_FETCH_BYTES: u64 = 64 << 20;

impl Default for Budget {
    fn default() -> Self {
        Budget {
            fetch: true,
            jars: MAX_FETCH_JARS,
            bytes: MAX_FETCH_BYTES,
        }
    }
}

impl Budget {
    /// Resolve from what is already known: no jar is downloaded to judge a version.
    pub fn cached_only() -> Self {
        Budget {
            fetch: false,
            jars: 0,
            bytes: 0,
        }
    }
}

/// What a solve has spent so far.
#[derive(Default)]
struct Spent {
    jars: usize,
    bytes: u64,
}

impl Spent {
    /// Whether one more jar of this size still fits in the budget.
    ///
    /// A jar whose size the registry did not report is treated as free: refusing to read a version
    /// because its metadata omitted a number would hide exactly the conflicts this exists to find.
    /// The charge afterwards uses the bytes actually transferred, so remote metadata being wrong or
    /// absent can overshoot the cap by one file, never by more.
    fn affords(&self, size: u64, budget: &Budget) -> bool {
        self.jars < budget.jars && (size == 0 || self.bytes.saturating_add(size) <= budget.bytes)
    }

    /// Charge one download that really happened. A read served from the cache costs neither a
    /// slot nor a byte, because the budget counts traffic, not work.
    fn add(&mut self, bytes: u64) {
        self.jars += 1;
        self.bytes = self.bytes.saturating_add(bytes);
    }
}

/// A candidate whose bytes nobody has read yet, with everything needed to fetch it.
#[derive(Debug, Clone)]
struct Unread {
    slug: String,
    project: String,
    version: String,
    version_id: String,
    sha1: String,
    url: String,
    size: u64,
}

impl Unread {
    fn label(&self) -> String {
        match self.version.is_empty() {
            true => self.slug.clone(),
            false => format!("{} {}", self.slug, self.version),
        }
    }
}

/// Solve for `target`, fetching whatever the index is missing and solving again until the answer
/// stops changing (or [`MAX_ROUNDS`] is reached).
///
/// Two things are fetched, both lazily and only when the resolution actually depends on them:
/// registry metadata for a project the index could not read, and — within [`Budget`] — the jar of a
/// version the resolution selected. The second is what lets one `lock` settle on a working set: a
/// version's conflicts are written inside its own metadata, so without reading it a resolution can
/// only be judged after `sync` has put the jars on disk.
pub async fn solve(
    dl: &Downloader,
    cache: &MetadataCache,
    target: &Target,
    declared: &[Declared],
    current: &Lock,
    installed: Vec<InstalledArtifact>,
    budget: Budget,
) -> Result<Resolution> {
    let mut index = RegistryIndex::default();
    for artifact in installed {
        index.insert_installed(artifact);
    }
    let mut resolution = resolve(target, declared, current, &index)?;
    // A project that failed to fetch is not retried every round: the answer will not change, and
    // the diagnostic already says the index cannot read it.
    let mut unfetchable: BTreeSet<String> = BTreeSet::new();
    let mut spent = Spent::default();
    // SHA-1s whose download failed, so the caveat can say why instead of guessing.
    let mut failed: BTreeSet<String> = BTreeSet::new();

    for _ in 0..MAX_ROUNDS {
        let missing: Vec<String> = unresolved_projects(&resolution, &index)
            .into_iter()
            .filter(|project| !unfetchable.contains(project))
            .collect();
        if !missing.is_empty() {
            let mut fetched = 0usize;
            for project in missing {
                match project_meta(dl, cache, &project, Some(target)).await {
                    Ok(entry) => {
                        index.insert(entry);
                        fetched += 1;
                    }
                    // A project we cannot read stays unindexed; the resolution already says so.
                    Err(e) => {
                        unfetchable.insert(project.clone());
                        crate::util::warn(format!(
                            "could not index '{project}': {e:#} (reported as unknown)"
                        ));
                    }
                }
            }
            if fetched > 0 {
                resolution = resolve(target, declared, current, &index)?;
                continue;
            }
        }

        let unjudged = unread_candidates(&resolution, &index);
        if unjudged.is_empty() {
            break;
        }
        if !budget.fetch {
            break;
        }
        let mut reads = 0usize;
        for entry in unjudged {
            if !spent.affords(entry.size, &budget) {
                continue;
            }
            match read_candidate(dl, &entry, &mut index).await {
                Ok(transferred) => {
                    // Bytes that were already in the cache cost nothing to reuse.
                    if let Some(bytes) = transferred {
                        spent.add(bytes);
                    }
                    reads += 1;
                }
                Err(e) => {
                    crate::util::warn(format!("could not read {}: {e:#}", entry.label()));
                    failed.insert(entry.sha1.clone());
                }
            }
        }
        // Nothing was read this round, so another pass would read the same set and fail again.
        if reads == 0 {
            break;
        }
        resolution = resolve(target, declared, current, &index)?;
    }

    // Derived from the answer itself rather than accumulated while solving: a version that stays
    // unread across rounds must be reported once, and a version a later attempt no longer selects
    // must not be reported at all.
    let unread = unread_candidates(&resolution, &index);
    if resolution.is_complete() && !unread.is_empty() {
        resolution
            .diagnostics
            .extend(unread_warnings(&unread, &failed, budget));
    }
    Ok(resolution)
}

/// Why a version was left unread.
const NO_FETCH: &str = "fetching is off (--no-fetch)";
const OVER_BUDGET: &str = "the fetch budget is used up";
const READ_FAILED: &str = "the download failed";

/// Selected versions whose bytes nobody has read, in the order the resolution lists them.
///
/// Only `mods` entries can be read this way, only ones with a hash to fetch by and a URL to fetch
/// from, and only ones nobody has read before: an installed jar and a cached fact are both
/// knowledge, and knowledge is never fetched twice.
fn unread_candidates(resolution: &Resolution, index: &RegistryIndex) -> Vec<Unread> {
    resolution
        .mods
        .iter()
        .filter(|m| m.path == "mods" && m.can_download() && !m.sha1.trim().is_empty())
        .filter(|m| !index.installed.contains_key(&m.sha1) && jarfacts::cached(&m.sha1).is_none())
        .map(|m| Unread {
            slug: m.slug.clone(),
            project: m.project_id.clone(),
            version: m.version_number.clone(),
            version_id: m.version_id.clone(),
            sha1: m.sha1.clone(),
            url: m.url.clone(),
            size: m.size.max(0) as u64,
        })
        .collect()
}

/// Download one candidate's jar to read what it declares, and remember it for the next resolve.
///
/// Returns the bytes the network transferred, `None` when the blob cache already had them. The
/// number is measured rather than assumed: it is what the budget is charged against.
async fn read_candidate(
    dl: &Downloader,
    entry: &Unread,
    index: &mut RegistryIndex,
) -> Result<Option<u64>> {
    let path = paths::jar_cache_path(&entry.sha1);
    let transferred = if crate::mc::source::parse_project(&entry.project).0 == SourceId::CurseForge
    {
        dl.download_curseforge_to(
            &entry.project,
            &entry.version_id,
            &entry.url,
            &path,
            &entry.sha1,
        )
        .await?
    } else {
        dl.download_to(&entry.url, &path, Some(&entry.sha1)).await?
    };
    let facts = jarfacts::read_cached(&entry.sha1, &path)?;
    index.insert_installed(InstalledArtifact {
        sha1: entry.sha1.clone(),
        project: entry.project.clone(),
        slug: entry.slug.clone(),
        facts,
    });
    Ok(match transferred {
        0 => None,
        bytes => Some(bytes),
    })
}

/// One caveat per reason, naming every version that went unread.
///
/// A resolution that did not read its own selections can still be the best answer available, but it
/// must not look like a verified one: what these versions declare about each other is unknown, and
/// unknown is not the same as fine. Every version is named for that reason — a truncated list would
/// leave the reader unable to tell which of their mods is the unverified one. Grouping by reason
/// keeps the worst case at three lines.
fn unread_warnings(
    unread: &[Unread],
    failed: &BTreeSet<String>,
    budget: Budget,
) -> Vec<Diagnostic> {
    let mut by_reason: BTreeMap<&'static str, Vec<String>> = BTreeMap::new();
    for entry in unread {
        let reason = match failed.contains(&entry.sha1) {
            true => READ_FAILED,
            false => match budget.fetch {
                true => OVER_BUDGET,
                false => NO_FETCH,
            },
        };
        by_reason.entry(reason).or_default().push(entry.label());
    }
    by_reason
        .into_iter()
        .map(|(reason, labels)| Diagnostic {
            severity: Severity::Warning,
            kind: DiagnosticKind::UnjudgedVersion,
            project: String::new(),
            required_by: Vec::new(),
            message: format!(
                "{} selected version(s) were not read ({reason}), so conflicts they declare are not visible: {}",
                labels.len(),
                labels.join(", ")
            ),
            fix: match budget.fetch {
                true => None,
                false => Some("re-run without --no-fetch to read them".to_string()),
            },
        })
        .collect()
}

/// Projects a resolution could not answer only because the index has never seen them.
///
/// `UnknownDependencyVersion` covers both "we cannot read this project" and "this file does not
/// name a version"; only the first is worth fetching, which is why the index gets a vote.
pub fn unresolved_projects(resolution: &Resolution, index: &dyn CandidateIndex) -> Vec<String> {
    let mut out: BTreeSet<String> = BTreeSet::new();
    for diag in &resolution.diagnostics {
        let fetchable = matches!(
            diag.kind,
            DiagnosticKind::ProjectNotIndexed | DiagnosticKind::UnknownDependencyVersion
        );
        if fetchable && matches!(index.lookup(&diag.project), Known::Unindexed) {
            out.insert(diag.project.clone());
        }
    }
    out.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mc::jarfacts::{DepKind, JarFacts, Loader, ModEntry};
    use crate::mc::modrinth::{Dependency, VersionFile};
    use crate::mc::resolve::{Dialect, Severity};
    use std::collections::BTreeMap;

    fn project() -> Project {
        Project {
            id: "AANobbMI".to_string(),
            slug: "sodium".to_string(),
            title: "Sodium".to_string(),
            project_type: "mod".to_string(),
            client_side: "required".to_string(),
            server_side: "unsupported".to_string(),
        }
    }

    fn version(id: &str, version_type: &str, environment: &str) -> Version {
        Version {
            id: id.to_string(),
            project_id: "AANobbMI".to_string(),
            name: format!("Sodium {id}"),
            version_number: id.to_string(),
            version_type: version_type.to_string(),
            game_versions: vec!["1.21.5".to_string()],
            loaders: vec!["fabric".to_string()],
            environment: environment.to_string(),
            files: vec![VersionFile {
                url: format!("https://cdn.example/{id}.jar"),
                filename: format!("sodium-{id}.jar"),
                size: 1234,
                primary: true,
                hashes: BTreeMap::from([("sha1".to_string(), format!("{id}-sha1"))]),
            }],
            dependencies: vec![
                Dependency {
                    project_id: Some("P7dR8mSH".to_string()),
                    version_id: Some("v-fapi".to_string()),
                    dependency_type: "required".to_string(),
                },
                Dependency {
                    project_id: None,
                    version_id: None,
                    dependency_type: "required".to_string(),
                },
                Dependency {
                    project_id: Some("badmod".to_string()),
                    version_id: None,
                    dependency_type: "incompatible".to_string(),
                },
            ],
            date_published: "2026-02-01T00:00:00Z".to_string(),
        }
    }

    #[test]
    fn candidate_carries_everything_the_solver_reads() {
        let entry =
            CachedProject::from_parts(&project(), vec![version("0.6", "beta", "client_only")]);

        let candidate = &entry.candidates()[0];

        assert_eq!(candidate.slug, "sodium");
        assert_eq!(candidate.project, "AANobbMI");
        assert_eq!(candidate.channel, Channel::Beta);
        assert_eq!(candidate.environment, Environment::ClientOnly);
        assert_eq!(candidate.sha1, "0.6-sha1");
        assert_eq!(candidate.path, "mods");
        // A pinned version id is a hint, not a constraint: Modrinth has no ranges to express.
        assert_eq!(
            candidate.dependencies.len(),
            2,
            "edges: {:?}",
            candidate.dependencies
        );
        assert_eq!(candidate.dependencies[0].kind, EdgeKind::Required);
        assert_eq!(candidate.dependencies[0].requirement, Requirement::Any);
        assert_eq!(candidate.dependencies[1].kind, EdgeKind::Incompatible);
    }

    #[test]
    fn environment_falls_back_to_the_project_side_when_the_version_is_silent() {
        // Sodium's real shape: required on the client, unsupported on the server.
        let entry = CachedProject::from_parts(&project(), vec![version("0.6", "release", "")]);
        assert_eq!(entry.candidates()[0].environment, Environment::ClientOnly);

        let mut server_only = project();
        server_only.client_side = "unsupported".to_string();
        server_only.server_side = "required".to_string();
        let entry = CachedProject::from_parts(&server_only, vec![version("0.7", "release", "")]);
        assert_eq!(entry.candidates()[0].environment, Environment::ServerOnly);
    }

    #[test]
    fn a_version_without_a_file_or_hash_is_not_a_candidate() {
        let mut broken = version("0.6", "release", "client_and_server");
        broken.files.clear();
        let mut unhashed = version("0.7", "release", "client_and_server");
        unhashed.files[0].hashes.clear();

        let entry = CachedProject::from_parts(&project(), vec![broken, unhashed]);

        assert!(
            entry.candidates().is_empty(),
            "an installable candidate needs a primary file with a sha1"
        );
    }

    #[test]
    fn index_resolves_both_id_and_slug() {
        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(
            &project(),
            vec![version("0.6", "release", "")],
        ));

        for key in ["sodium", "AANobbMI"] {
            match index.lookup(key) {
                Known::Project {
                    canonical,
                    candidates,
                } => {
                    assert_eq!(canonical, "sodium");
                    assert_eq!(candidates.len(), 1);
                }
                Known::Unindexed => panic!("{key} should resolve"),
            }
        }
        assert_eq!(index.lookup("unknown-mod"), Known::Unindexed);
    }

    #[test]
    fn the_fetch_budget_bounds_count_and_bytes() {
        let budget = Budget {
            fetch: true,
            jars: 2,
            bytes: 1000,
        };
        let mut spent = Spent::default();
        assert!(spent.affords(600, &budget));
        spent.add(600);
        assert!(
            !spent.affords(500, &budget),
            "600 + 500 is over the byte budget"
        );
        assert!(
            spent.affords(0, &budget),
            "a size the registry did not report must not hide a version"
        );
        spent.add(0);
        assert!(!spent.affords(0, &budget), "two jars is the cap");
    }

    #[test]
    fn a_selected_version_nobody_read_is_unjudged() {
        let known = format!("test-known-{}", crate::util::uuid_v4());
        let mut facts = JarFacts::default();
        facts.mods.push(mod_entry("iris", false, Vec::new()));
        crate::mc::jarfacts::cache_store(&known, &facts).unwrap();

        let mut index = RegistryIndex::default();
        let resolution = Resolution {
            mods: vec![
                locked("sodium", "s-sha1", "mods", "https://cdn.example/sodium.jar"),
                // Read once already: knowledge is not fetched twice.
                locked("iris", &known, "mods", "https://cdn.example/iris.jar"),
                // A local file has no hash to fetch by and no URL to fetch from.
                locked("local-tweak", "", "mods", ""),
                // Not a mod, so there is no metadata of this kind inside it.
                locked(
                    "some-pack",
                    "p-sha1",
                    "resourcepacks",
                    "https://cdn.example/p.zip",
                ),
            ],
            changes: Vec::new(),
            diagnostics: Vec::new(),
        };

        let unread = unread_candidates(&resolution, &index);

        assert_eq!(
            unread.iter().map(|u| u.label()).collect::<Vec<_>>(),
            vec!["sodium 0.6"],
            "only versions nobody has read are candidates for reading"
        );
        assert_eq!(unread[0].sha1, "s-sha1");

        // Once its bytes are in hand, the same resolution has nothing left to read.
        index.insert_installed(InstalledArtifact {
            sha1: "s-sha1".to_string(),
            project: "AANobbMI".to_string(),
            slug: "sodium".to_string(),
            facts: JarFacts::default(),
        });
        assert!(unread_candidates(&resolution, &index).is_empty());

        let _ = std::fs::remove_file(
            crate::core::paths::mcv_home()
                .join("jarfacts")
                .join(format!("{known}.json")),
        );
    }

    #[test]
    fn the_unread_caveat_names_every_version_it_could_not_check() {
        let unread: Vec<Unread> = [
            ("sodium 0.9", "s1"),
            ("iris 1.8.8", "i1"),
            ("lithium 0.14", "l1"),
            ("modmenu 11", "m1"),
        ]
        .iter()
        .map(|(label, sha1)| unread_entry(label, sha1))
        .collect();
        let mut failed = BTreeSet::new();
        failed.insert("m1".to_string());

        // Every version is named: a truncated list would leave the reader unable to tell which of
        // their mods is the unverified one.
        let warnings = unread_warnings(&unread, &failed, Budget::default());
        assert_eq!(warnings.len(), 2, "one line per reason: {warnings:?}");
        let budget = warnings
            .iter()
            .find(|d| d.message.contains("fetch budget"))
            .expect("the ones nobody tried");
        assert!(
            budget.message.contains("sodium 0.9")
                && budget.message.contains("iris 1.8.8")
                && budget.message.contains("lithium 0.14"),
            "{}",
            budget.message
        );
        assert!(!budget.message.contains("modmenu"), "{}", budget.message);
        assert!(budget.fix.is_none(), "the budget is ours to pick");
        let download = warnings
            .iter()
            .find(|d| d.message.contains("download failed"))
            .expect("the one that failed");
        assert!(
            download.message.contains("modmenu 11"),
            "{}",
            download.message
        );
        assert!(
            warnings.iter().all(|d| d.severity == Severity::Warning),
            "unknown is not fine"
        );

        let off = unread_warnings(&unread, &BTreeSet::new(), Budget::cached_only());
        assert_eq!(off.len(), 1, "one reason, one line");
        assert_eq!(off[0].message.matches("0.9").count(), 1);
        assert!(
            off[0]
                .fix
                .as_deref()
                .unwrap_or_default()
                .contains("--no-fetch"),
            "the way out is the flag the user set: {:?}",
            off[0].fix
        );
    }

    fn unread_entry(label: &str, sha1: &str) -> Unread {
        let mut parts = label.split(' ');
        Unread {
            slug: parts.next().unwrap_or_default().to_string(),
            project: String::new(),
            version: parts.next().unwrap_or_default().to_string(),
            version_id: String::new(),
            sha1: sha1.to_string(),
            url: format!("https://cdn.example/{sha1}.jar"),
            size: 1024,
        }
    }

    fn locked(slug: &str, sha1: &str, path: &str, url: &str) -> crate::core::lock::LockedMod {
        crate::core::lock::LockedMod {
            slug: slug.to_string(),
            project_id: format!("{slug}-project"),
            version_id: format!("{slug}-v1"),
            version_number: "0.6".to_string(),
            name: slug.to_string(),
            filename: format!("{slug}.jar"),
            sha1: sha1.to_string(),
            url: url.to_string(),
            fallback_urls: Vec::new(),
            client_env: None,
            server_env: None,
            size: 1024,
            path: path.to_string(),
            declared: true,
            dependencies: Vec::new(),
            side: "client".to_string(),
        }
    }

    #[test]
    fn unresolved_projects_reports_only_fetchable_unknowns() {
        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(
            &project(),
            vec![version("0.6", "release", "")],
        ));

        let resolution = Resolution {
            mods: Vec::new(),
            changes: Vec::new(),
            diagnostics: vec![
                diag(DiagnosticKind::ProjectNotIndexed, "github-only-mod"),
                // Indexed project: not worth fetching again.
                diag(DiagnosticKind::UnknownDependencyVersion, "sodium"),
                // Not a fetch problem at all.
                diag(DiagnosticKind::NoCompatibleVersion, "botania"),
            ],
        };

        assert_eq!(
            unresolved_projects(&resolution, &index),
            vec!["github-only-mod".to_string()]
        );
    }

    fn diag(kind: DiagnosticKind, project: &str) -> crate::mc::resolve::Diagnostic {
        crate::mc::resolve::Diagnostic {
            severity: Severity::Blocker,
            kind,
            project: project.to_string(),
            required_by: Vec::new(),
            message: String::new(),
            fix: None,
        }
    }

    #[test]
    fn cache_round_trips_and_expires() {
        let tmp = std::env::temp_dir().join(format!("mcv-index-{}", crate::util::uuid_v4()));
        let entry = CachedProject::from_parts(&project(), vec![version("0.6", "release", "")]);

        let fresh = MetadataCache::with_dir(&tmp, Duration::from_secs(3600));
        fresh.store(SourceId::Modrinth, "sodium", &entry).unwrap();
        assert!(fresh.load(SourceId::Modrinth, "sodium").is_some());

        // A zero TTL stands in for "the facts are too old to trust" without sleeping an hour.
        let stale = MetadataCache::with_dir(&tmp, Duration::ZERO);
        assert!(
            stale.load(SourceId::Modrinth, "sodium").is_none(),
            "expired facts must be refetched"
        );

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn a_prefixed_default_key_resolves_like_a_bare_one() {
        // `mr:sodium` and `sodium` are one project, and a declaration may use either spelling.
        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(
            &project(),
            vec![version("0.6", "release", "")],
        ));

        for key in ["sodium", "mr:sodium", "modrinth:sodium", "AANobbMI"] {
            match index.lookup(key) {
                Known::Project { canonical, .. } => assert_eq!(canonical, "sodium", "{key}"),
                Known::Unindexed => panic!("{key} must resolve"),
            }
        }
    }

    #[test]
    fn a_cache_file_name_is_legal_everywhere_and_never_shared() {
        assert_eq!(cache_file_stem("sodium"), "sodium");

        let cf = cache_file_stem("cf:238222@1.21.1-fabric");
        assert!(!cf.contains(':') && !cf.contains('@'), "{cf}");
        assert!(cf.starts_with("cf_238222_1.21.1-fabric"), "{cf}");

        // Two keys that differ only in a character a file name cannot hold must not share a file:
        // serving one project's cached facts for another is a quiet wrong answer.
        assert_ne!(cache_file_stem("cf:jei"), cache_file_stem("cf_jei"));
        assert_eq!(cache_file_stem(""), "unknown");
        assert_eq!(cache_file_stem(".."), "unknown");
    }

    #[test]
    fn two_registries_can_hold_the_same_slug_without_shadowing_each_other() {
        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(
            &project(),
            vec![version("0.6", "release", "")],
        ));
        // CurseForge has a `jei` and so does Modrinth; the keys have to keep them apart.
        let mut modrinth_jei = project();
        modrinth_jei.id = "mrjei-id".to_string();
        modrinth_jei.slug = "jei".to_string();
        index.insert(CachedProject::from_parts(
            &modrinth_jei,
            vec![version("19.0", "release", "")],
        ));
        let mut cf_jei = project();
        cf_jei.id = "cf:238222".to_string();
        cf_jei.slug = "jei".to_string();
        index.insert(CachedProject::from_parts(
            &cf_jei,
            vec![version("19.21", "release", "")],
        ));

        // A bare key is the default registry, and nothing else.
        match index.lookup("jei") {
            Known::Project {
                canonical,
                candidates,
            } => {
                assert_eq!(
                    candidates[0].project, "mrjei-id",
                    "the bare slug is Modrinth's"
                );
                assert_eq!(canonical, "jei");
            }
            Known::Unindexed => panic!("a bare slug must still resolve"),
        }
        // A CurseForge key answers to its id and its qualified slug, and to nothing unqualified.
        for key in ["cf:jei", "cf:238222"] {
            match index.lookup(key) {
                Known::Project {
                    canonical,
                    candidates,
                } => {
                    assert_eq!(
                        canonical, "cf:jei",
                        "the canonical key is what the solver dedupes on: {key}"
                    );
                    assert_eq!(
                        candidates[0].project, "cf:238222",
                        "{key} must reach the CurseForge project"
                    );
                }
                Known::Unindexed => panic!("{key} must resolve"),
            }
        }
    }

    #[test]
    fn jar_edges_translate_and_skip_what_is_not_a_mod() {
        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(
            &project(),
            vec![version("0.6", "release", "")],
        ));
        let mut facts = JarFacts::default();
        facts.mods.push(mod_entry(
            "sodium",
            false,
            vec![
                dep("fabric-api", DepKind::Required, Some(">=0.100")),
                dep("minecraft", DepKind::Required, None),
                dep("optifabric", DepKind::Breaks, None),
                dep("some-library", DepKind::Optional, None),
            ],
        ));
        // A bundled module's dependencies are internal to the jar that ships it.
        facts.mods.push(mod_entry(
            "fabric-renderer-api-v1",
            true,
            vec![dep("sodium", DepKind::Required, None)],
        ));
        index.insert_installed(InstalledArtifact {
            sha1: "abc".to_string(),
            project: "AANobbMI".to_string(),
            slug: "sodium".to_string(),
            facts,
        });

        let edges = index.jar_edges("abc");

        assert_eq!(edges.len(), 3, "{edges:?}");
        assert!(edges.iter().all(|e| e.provenance == Provenance::Jar));
        assert!(
            !edges.iter().any(|e| e.project == "minecraft"),
            "the game is installed by mcv, not a mod edge: {edges:?}"
        );
        assert!(
            !edges.iter().any(|e| e.project == "fabric-renderer-api-v1"),
            "a bundled module's deps are internal: {edges:?}"
        );
        let fabric_api = edges
            .iter()
            .find(|e| e.project == "fabric-api")
            .expect("the real dependency");
        assert_eq!(fabric_api.kind, EdgeKind::Required);
        assert_eq!(
            fabric_api.requirement,
            Requirement::Module {
                range: ">=0.100".to_string(),
                dialect: Dialect::Fabric,
            }
        );
        assert!(
            edges
                .iter()
                .any(|e| e.kind == EdgeKind::Incompatible && e.project == "optifabric"),
            "breaks becomes a negative edge: {edges:?}"
        );
    }

    #[test]
    fn jar_edges_see_a_candidate_whose_jar_is_only_cached() {
        // A version whose bytes we read once (and then replaced) must stay judged, or the resolver
        // oscillates between two versions it has already ruled out.
        let sha1 = format!("test-cache-{}", crate::util::uuid_v4());
        let mut facts = JarFacts::default();
        facts.mods.push(mod_entry(
            "sodium",
            false,
            vec![dep("iris", DepKind::Breaks, Some("<1.8.13"))],
        ));
        crate::mc::jarfacts::cache_store(&sha1, &facts).unwrap();

        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(
            &project(),
            vec![version("0.6", "release", "")],
        ));

        let edges = index.jar_edges(&sha1);

        assert_eq!(
            edges.len(),
            1,
            "facts for a cached artifact are still facts"
        );
        assert_eq!(edges[0].project, "iris");
        assert_eq!(edges[0].kind, EdgeKind::Incompatible);
        let _ = std::fs::remove_file(
            crate::core::paths::mcv_home()
                .join("jarfacts")
                .join(format!("{sha1}.json")),
        );
    }

    #[test]
    fn a_provided_id_resolves_to_the_project_that_provides_it() {
        let mut index = RegistryIndex::default();
        let mut provider = JarFacts::default();
        provider.mods.push(mod_entry("sodium", false, Vec::new()));
        provider.mods[0].provides = vec!["indium".to_string()];
        index.insert_installed(InstalledArtifact {
            sha1: "provider".to_string(),
            project: "AANobbMI".to_string(),
            slug: "sodium".to_string(),
            facts: provider,
        });
        let mut consumer = JarFacts::default();
        consumer.mods.push(mod_entry(
            "iris",
            false,
            vec![dep("indium", DepKind::Required, None)],
        ));
        index.insert_installed(InstalledArtifact {
            sha1: "consumer".to_string(),
            project: "YL57xq9U".to_string(),
            slug: "iris".to_string(),
            facts: consumer,
        });

        let edges = index.jar_edges("consumer");

        assert_eq!(
            edges[0].project, "AANobbMI",
            "the id maps to the project whose facts provide it, not to the id string"
        );
    }

    fn mod_entry(id: &str, bundled: bool, deps: Vec<crate::mc::jarfacts::Dep>) -> ModEntry {
        ModEntry {
            id: id.to_string(),
            version: Some("1.0".to_string()),
            provides: Vec::new(),
            deps,
            environment: Environment::ClientAndServer,
            loader: Loader::Fabric,
            bundled,
        }
    }

    fn dep(id: &str, kind: DepKind, range: Option<&str>) -> crate::mc::jarfacts::Dep {
        crate::mc::jarfacts::Dep {
            id: id.to_string(),
            kind,
            range: range.map(str::to_string),
            dialect: Dialect::Fabric,
            side: None,
        }
    }

    // The tri-state promise, kept honest at the index boundary: a project we cannot read must not
    // look like a project that has no versions.
    #[test]
    fn unindexed_is_distinguishable_from_empty() {
        let index = RegistryIndex::default();
        assert_eq!(
            index.lookup("sodium"),
            Known::Unindexed,
            "no data is not the same as no versions"
        );

        let mut empty = RegistryIndex::default();
        empty.insert(CachedProject::from_parts(&project(), Vec::new()));
        match empty.lookup("sodium") {
            Known::Project { candidates, .. } => assert!(candidates.is_empty()),
            Known::Unindexed => panic!("an indexed project with no installable version is known"),
        }
    }
}

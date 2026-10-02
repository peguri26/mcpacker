//! Registry index: the [`CandidateIndex`] the resolver actually reads.
//!
//! The resolver is pure and synchronous; this module is the only part that talks to a registry.
//! It turns Modrinth metadata into [`Candidate`]s, caches the per-project facts with a TTL, and
//! drives the fetch → solve → fetch loop until the answer stops changing.

use std::collections::{BTreeSet, HashMap};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::core::lock::Lock;
use crate::core::paths;
use crate::mc::modrinth::{self, Project, Version};
use crate::mc::resolve::{
    Candidate, CandidateIndex, Channel, Declared, DiagnosticKind, Edge, EdgeKind, Environment,
    Known, Provenance, Requirement, Resolution, Target, resolve,
};
use crate::net::download::Downloader;

/// How long a cached candidate list is trusted. Registry facts are mutable upstream (versions get
/// archived, dependency edges get edited), so unlike the artifact cache this one expires.
const TTL: Duration = Duration::from_secs(3600);

/// Bounded fetch-and-re-resolve rounds: a resolution discovers deeper dependencies as it goes, but
/// a pathological graph must not loop forever.
pub const MAX_ROUNDS: usize = 8;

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
            environment: environment_of(
                &version.environment,
                &self.client_side,
                &self.server_side,
            ),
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

/// An in-memory snapshot of the projects looked at so far.
#[derive(Default, Clone)]
pub struct RegistryIndex {
    projects: HashMap<String, CachedProject>,
    /// Project id and slug both resolve to the canonical slug.
    aliases: HashMap<String, String>,
}

impl RegistryIndex {
    pub fn insert(&mut self, entry: CachedProject) {
        self.aliases
            .insert(entry.slug.clone(), entry.slug.clone());
        self.aliases
            .insert(entry.project_id.clone(), entry.slug.clone());
        self.projects.insert(entry.slug.clone(), entry);
    }
}

impl CandidateIndex for RegistryIndex {
    fn lookup(&self, project: &str) -> Known {
        let key = self
            .aliases
            .get(project)
            .map(String::as_str)
            .unwrap_or(project);
        match self.projects.get(key) {
            Some(entry) => Known::Project {
                canonical: entry.slug.clone(),
                candidates: entry.candidates(),
            },
            None => Known::Unindexed,
        }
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

    fn path(&self, project: &str) -> PathBuf {
        match &self.dir {
            Some(dir) => dir.join(format!(
                "{}.json",
                crate::util::safe_file_name(project).unwrap_or_else(|| "unknown".to_string())
            )),
            None => paths::index_project_path("modrinth", project),
        }
    }

    /// A fresh cached entry, or `None` when it is missing, unreadable, or past its TTL.
    pub fn load(&self, project: &str) -> Option<CachedProject> {
        let text = std::fs::read_to_string(self.path(project)).ok()?;
        let entry: CachedProject = serde_json::from_str(&text).ok()?;
        if now().saturating_sub(entry.fetched_at) < self.ttl.as_secs() {
            Some(entry)
        } else {
            None
        }
    }

    pub fn store(&self, entry: &CachedProject) -> Result<()> {
        let path = self.path(&entry.slug);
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

/// Project facts from the cache, or from Modrinth when the cache is cold or expired.
pub async fn project_meta(
    dl: &Downloader,
    cache: &MetadataCache,
    project: &str,
) -> Result<CachedProject> {
    if let Some(hit) = cache.load(project) {
        return Ok(hit);
    }
    let proj = modrinth::get_project(dl, project).await?;
    // Unfiltered on purpose: the resolver needs every version to answer "what does this support"
    // and "what is the newest supported version" in its diagnostics.
    let versions = modrinth::get_versions(dl, &proj.id, "", "", &proj.project_type).await?;
    let entry = CachedProject::from_parts(&proj, versions);
    if let Err(e) = cache.store(&entry) {
        crate::util::warn(format!(
            "could not cache index metadata for {}: {e:#}",
            proj.slug
        ));
    }
    Ok(entry)
}

/// Solve for `target`, fetching whatever the index is missing and solving again until the answer
/// stops changing (or [`MAX_ROUNDS`] is reached).
pub async fn solve(
    dl: &Downloader,
    cache: &MetadataCache,
    target: &Target,
    declared: &[Declared],
    current: &Lock,
) -> Result<Resolution> {
    let mut index = RegistryIndex::default();
    let mut resolution = resolve(target, declared, current, &index)?;
    // A project that failed to fetch is not retried every round: the answer will not change, and
    // the diagnostic already says the index cannot read it.
    let mut unfetchable: BTreeSet<String> = BTreeSet::new();

    for _ in 0..MAX_ROUNDS {
        let missing: Vec<String> = unresolved_projects(&resolution, &index)
            .into_iter()
            .filter(|project| !unfetchable.contains(project))
            .collect();
        if missing.is_empty() {
            return Ok(resolution);
        }
        let mut fetched = 0usize;
        for project in missing {
            match project_meta(dl, cache, &project).await {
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
        if fetched == 0 {
            return Ok(resolution);
        }
        resolution = resolve(target, declared, current, &index)?;
    }
    Ok(resolution)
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
    use crate::mc::modrinth::{Dependency, VersionFile};
    use crate::mc::resolve::Severity;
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
        let entry = CachedProject::from_parts(&project(), vec![version("0.6", "beta", "client_only")]);

        let candidate = &entry.candidates()[0];

        assert_eq!(candidate.slug, "sodium");
        assert_eq!(candidate.project, "AANobbMI");
        assert_eq!(candidate.channel, Channel::Beta);
        assert_eq!(candidate.environment, Environment::ClientOnly);
        assert_eq!(candidate.sha1, "0.6-sha1");
        assert_eq!(candidate.path, "mods");
        // A pinned version id is a hint, not a constraint: Modrinth has no ranges to express.
        assert_eq!(candidate.dependencies.len(), 2, "edges: {:?}", candidate.dependencies);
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
        index.insert(CachedProject::from_parts(&project(), vec![version("0.6", "release", "")]));

        for key in ["sodium", "AANobbMI"] {
            match index.lookup(key) {
                Known::Project { canonical, candidates } => {
                    assert_eq!(canonical, "sodium");
                    assert_eq!(candidates.len(), 1);
                }
                Known::Unindexed => panic!("{key} should resolve"),
            }
        }
        assert_eq!(index.lookup("unknown-mod"), Known::Unindexed);
    }

    #[test]
    fn unresolved_projects_reports_only_fetchable_unknowns() {
        let mut index = RegistryIndex::default();
        index.insert(CachedProject::from_parts(&project(), vec![version("0.6", "release", "")]));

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
        fresh.store(&entry).unwrap();
        assert!(fresh.load("sodium").is_some());

        // A zero TTL stands in for "the facts are too old to trust" without sleeping an hour.
        let stale = MetadataCache::with_dir(&tmp, Duration::ZERO);
        assert!(
            stale.load("sodium").is_none(),
            "expired facts must be refetched"
        );

        let _ = std::fs::remove_dir_all(&tmp);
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

//! Target-driven mod resolution: the solver core.
//!
//! Pure by construction — no disk, no network. Candidate versions come from a [`CandidateIndex`]
//! (the registry cache, the jar-facts layer and the user's current lock are all implementations of
//! it), so the whole module is testable from in-memory fixtures.
//!
//! [`ModSync`]: crate::mc::modsync::ModSync

use anyhow::Result;

use std::collections::{HashMap, HashSet, VecDeque};

use crate::core::lock::{Lock, LockedMod};

/// What a resolution is solved for.
///
/// `side` is deliberately absent: a lock is a *universal* resolution, and the client/server
/// dimension lives in the lockfile as a marker (`LockedMod.side`) that `mcv sync` applies per
/// instance. This mirrors uv's universal resolution — one lock, selected per environment at
/// install time.
#[derive(Debug, Clone)]
pub struct Target {
    pub minecraft: String,
    pub loader: String,
    pub prerelease: Prerelease,
    /// `--exclude-newer <YYYY-MM-DD>`: candidates published after this date are treated as if they
    /// did not exist, so a resolution can be reproduced regardless of new releases (uv's flag).
    pub exclude_newer: Option<String>,
    /// `--upgrade` / `--upgrade-package`: ignore the version the lock already pinned.
    pub upgrade: Upgrade,
    /// `mcv add --no-deps`: skip the required-dependency closure. An escape hatch for metadata we
    /// know is wrong, and the only way to install a mod whose dependencies cannot be resolved.
    pub with_dependencies: bool,
}

/// What the caller asked to move, named after `uv lock --upgrade`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Upgrade {
    /// Keep what the lock pinned when it still fits (the default).
    #[default]
    None,
    /// Move every project to the newest version its requirement allows.
    All,
    /// Move these projects (slug or project id) and keep the rest pinned.
    Packages(Vec<String>),
}

impl Upgrade {
    fn covers(&self, slug: &str, project: &str) -> bool {
        match self {
            Upgrade::None => false,
            Upgrade::All => true,
            Upgrade::Packages(list) => list.iter().any(|p| p == slug || p == project),
        }
    }
}

/// Pre-release policy, named after `uv --prerelease`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Prerelease {
    /// Prefer a release, and fall back to the newest prerelease (with a warning) only when no
    /// release fits the target. This is uv's default.
    #[default]
    IfNecessary,
    /// Treat prereleases as ordinary candidates: the newest wins even when a release exists.
    Allow,
    /// Never select a prerelease; a target that only has prereleases is a blocker.
    Disallow,
}

/// Release channel of a candidate version.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Channel {
    Release,
    Beta,
    Alpha,
}

/// Where a mod may run. `Unknown` means the platform did not say.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Environment {
    ClientAndServer,
    ClientOnly,
    ServerOnly,
    Unknown,
}

/// How a dependency requirement is phrased.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Requirement {
    /// No constraint beyond "a version that fits the target".
    Any,
    /// A numeric prefix or exact literal version declared in `mcv.toml`.
    Range(String),
    /// A module's own predicate, read from the bytes: fabric-loader's grammar or Maven's.
    Module { range: String, dialect: Dialect },
}

/// The kind of edge a dependency is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EdgeKind {
    Required,
    Optional,
    Incompatible,
    Embedded,
}

/// Where a fact came from. Credibility depends on this: the registry is coarser than the bytes.
///
/// The resolver distinguishes registry, jar metadata and curated rule facts so diagnostics
/// identify the source of a constraint.
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Provenance {
    Registry,
    Jar,
    Curated,
}

/// One declared dependency edge of a candidate version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Edge {
    /// Project id or slug of the dependency.
    pub project: String,
    pub kind: EdgeKind,
    pub requirement: Requirement,
    pub provenance: Provenance,
}

/// A candidate version, as the index knows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Candidate {
    /// Project id.
    pub project: String,
    pub slug: String,
    /// Display name of the version, e.g. `Sodium 0.8.13 for Fabric 1.21.1`.
    pub name: String,
    pub version_id: String,
    /// Empty when the fact came from bytes that do not name a version (a local jar).
    pub version_number: String,
    pub channel: Channel,
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    pub environment: Environment,
    pub published: String,
    pub sha1: String,
    pub filename: String,
    pub url: String,
    pub size: i64,
    /// Destination directory: mods / resourcepacks / shaderpacks
    pub path: String,
    pub dependencies: Vec<Edge>,
}

/// What the index answers for a project.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Known {
    /// The project is covered; the list may still be empty (no version fits the target).
    /// `canonical` is the slug the index resolved the request to — the name to use in messages.
    Project {
        canonical: String,
        candidates: Vec<Candidate>,
    },
    /// The project is not covered at all (never indexed, offline, or a source we cannot read).
    /// This must never be treated as "the project does not exist".
    Unindexed,
}

/// Candidate source. The registry index, the jar-facts layer and the lock all implement this.
pub trait CandidateIndex {
    fn lookup(&self, project: &str) -> Known;

    /// Edges declared by the *bytes* of an artifact we already have, keyed by SHA-1.
    ///
    /// Only downloaded jars can answer this (a candidate is not on disk when it is picked), which
    /// is why these refine a resolution instead of driving it: they replace the registry's coarse
    /// `Any` requirements with the ranges a mod actually declares, and add edges a registry may
    /// never have been told about.
    fn jar_edges(&self, sha1: &str) -> Vec<Edge> {
        let _ = sha1;
        Vec::new()
    }
}

/// A dependency directly declared by the user in `mcv.toml [dependencies]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    /// Project id or slug.
    pub project: String,
    pub requirement: Requirement,
}

use crate::mc::verreq::satisfies;
pub use crate::mc::verreq::{Dialect, Truth};

/// Severity ladder: a `Blocker` makes a resolution incomplete, a `Warning` is reported without
/// stopping it, and a `Note` is context (produced by the curated rule set).
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Severity {
    Blocker,
    Warning,
    Note,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnosticKind {
    /// No version of the project supports the target.
    NoCompatibleVersion,
    /// Only prerelease versions do: a blocker when they are not allowed, a warning when one was
    /// selected.
    OnlyPrereleaseAvailable,
    /// A required dependency has no version that fits the target.
    MissingRequiredDependency,
    /// Versions fit the target, but none satisfies the declared requirement.
    VersionRequirementViolated,
    /// A required edge we cannot evaluate (no version metadata, or an unindexed project).
    UnknownDependencyVersion,
    /// A client-only mod declared in a server instance.
    ClientOnlyOnServer,
    /// A server-side mod requires a client-only dependency.
    ClientOnlyDependency,
    /// An `Incompatible` edge matched a selected mod.
    Incompatible,
    /// A declared project the index knows nothing about.
    ProjectNotIndexed,
    /// A version was skipped to avoid a conflict the metadata can prove (a Note, not a problem).
    AvoidedConflict,
    /// A selected version whose own metadata nobody read, so its conflicts are unknown.
    UnjudgedVersion,
}

/// A finding about the resolution. Severity, attribution, explanation and fix.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    pub severity: Severity,
    pub kind: DiagnosticKind,
    /// The project this is about.
    pub project: String,
    /// The dependency chain that pulled it in, root first (`["sodium", "fabric-api"]`).
    /// Empty for declared mods.
    pub required_by: Vec<String>,
    pub message: String,
    pub fix: Option<String>,
}

/// How a project's selection changed relative to the current lock.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Change {
    Added(String),
    Kept(String),
    Upgraded {
        project: String,
        from: String,
        to: String,
    },
    Downgraded {
        project: String,
        from: String,
        to: String,
    },
    /// Left out of the resolution (no compatible version, filtered side, or not indexed).
    Dropped(String),
}

/// The outcome of a resolution: what to install, what to tell the user, what changed.
#[derive(Debug, Clone)]
pub struct Resolution {
    pub mods: Vec<LockedMod>,
    pub diagnostics: Vec<Diagnostic>,
    pub changes: Vec<Change>,
}

impl Resolution {
    /// A resolution with no `Blocker` — not a promise that the game will boot.
    pub fn is_complete(&self) -> bool {
        !self
            .diagnostics
            .iter()
            .any(|d| d.severity == Severity::Blocker)
    }
}

/// How many candidates a resolution may try before giving up on backtracking.
///
/// Bounded on purpose: most resolutions never need to backtrack at all (uv's resolver internals
/// say as much), and an unbounded walk over noisy mod metadata is how a lock command becomes slow
/// and surprising.
pub const MAX_ATTEMPTS: usize = 5;

/// Versions earlier attempts already ruled out, and why.
#[derive(Default, Clone)]
struct Bans {
    ruled_out: HashSet<(String, String)>,
    /// (project, version, the conflict that ruled it out), for the final report.
    avoided: Vec<(String, String, String)>,
}

impl Bans {
    fn is_banned(&self, slug: &str, version_id: &str) -> bool {
        self.ruled_out
            .contains(&(slug.to_string(), version_id.to_string()))
    }

    fn ban(&mut self, slug: &str, version_id: &str, label: &str, reason: &str) {
        self.ruled_out
            .insert((slug.to_string(), version_id.to_string()));
        self.avoided
            .push((slug.to_string(), label.to_string(), reason.to_string()));
    }
}

/// What to move on the next attempt.
struct Backtrack {
    slug: String,
    version_id: String,
    /// The version as a human reads it, for the note the caller sees.
    label: String,
    reason: String,
}

/// Which mod to move backwards, and why.
///
/// The culprit is the mod that *declared* the requirement, not the one that failed to satisfy it:
/// the failing side is already as new as it can be, so the parent is the only thing left with a
/// choice. `None` means every candidate that could plausibly fix it has been tried.
fn backtrack(resolution: &Resolution, bans: &Bans) -> Option<Backtrack> {
    for diag in &resolution.diagnostics {
        if diag.severity != Severity::Blocker {
            continue;
        }
        let culprit = match diag.kind {
            DiagnosticKind::MissingRequiredDependency
            | DiagnosticKind::VersionRequirementViolated
            | DiagnosticKind::Incompatible => match diag.required_by.last() {
                Some(parent) => parent.clone(),
                None => diag.project.clone(),
            },
            // Nothing to move: the project has no version for this target at all.
            _ => continue,
        };
        let Some(entry) = resolution.mods.iter().find(|m| m.slug == culprit) else {
            continue;
        };
        if bans.is_banned(&entry.slug, &entry.version_id) {
            continue;
        }
        return Some(Backtrack {
            slug: entry.slug.clone(),
            version_id: entry.version_id.clone(),
            label: match entry.version_number.is_empty() {
                true => entry.version_id.clone(),
                false => entry.version_number.clone(),
            },
            reason: diag.message.clone(),
        });
    }
    None
}

/// Resolve `declared` for `target`, carrying over what `current` already satisfies.
///
/// Minimum-change is the default: a locked version that still fits the target and its declared
/// requirement is kept. Blockers are reported, never silently applied — but up to
/// [`MAX_ATTEMPTS`] attempts are made to find a set that avoids them.
pub fn resolve(
    target: &Target,
    declared: &[Declared],
    current: &Lock,
    index: &dyn CandidateIndex,
) -> Result<Resolution> {
    let mut bans = Bans::default();
    let mut resolution = attempt(target, declared, current, index, &bans)?;

    for _ in 1..MAX_ATTEMPTS {
        if resolution.is_complete() {
            break;
        }
        let Some(step) = backtrack(&resolution, &bans) else {
            break;
        };
        bans.ban(&step.slug, &step.version_id, &step.label, &step.reason);
        resolution = attempt(target, declared, current, index, &bans)?;
    }

    if resolution.is_complete() {
        // Say which versions were skipped and why, so an unexpected older pin is explained.
        for (slug, version, reason) in &bans.avoided {
            resolution.diagnostics.push(Diagnostic {
                severity: Severity::Note,
                kind: DiagnosticKind::AvoidedConflict,
                project: slug.clone(),
                required_by: Vec::new(),
                message: format!("did not use {slug} {version}: {reason}"),
                fix: None,
            });
        }
    }
    Ok(resolution)
}

fn attempt(
    target: &Target,
    declared: &[Declared],
    current: &Lock,
    index: &dyn CandidateIndex,
    bans: &Bans,
) -> Result<Resolution> {
    let mut solver = Solver::new(target, current, index, bans);
    // Multiple declarations can name a project by slug or registry id. Apply
    // their intersection before selection, not just whichever alias came first.
    for dep in declared {
        let canonical = solver.canonical(&dep.project);
        solver
            .root_requirements
            .entry(canonical)
            .or_default()
            .push(dep.requirement.clone());
    }

    for dep in declared {
        match solver.take(&dep.project, Some(&dep.requirement), &[], true) {
            Taken::Selected(slug) => {
                solver.declared.insert(slug);
            }
            Taken::Already => {}
            Taken::Failed => {
                let canonical = solver.canonical(&dep.project);
                solver.dropped.push(canonical);
            }
        }
    }

    // Required closure: everything a selected version pulls in, breadth first in discovery order.
    // `--no-deps` stops here on purpose.
    let mut queue: VecDeque<usize> = match target.with_dependencies {
        true => (0..solver.selected.len()).collect(),
        false => VecDeque::new(),
    };
    while let Some(i) = queue.pop_front() {
        let parent = solver.selected[i].clone();
        let chain = solver.path_of(&parent.slug);
        let edges: Vec<Edge> = solver
            .edges_of(&parent)
            .into_iter()
            .filter(|e| e.kind == EdgeKind::Required)
            .collect();
        for edge in edges {
            if let Taken::Selected(_) =
                solver.take(&edge.project, Some(&edge.requirement), &chain, false)
            {
                queue.push_back(solver.selected.len() - 1);
            }
        }
    }

    solver.evaluate_edges();

    let mut changes: Vec<Change> = solver
        .selected
        .iter()
        .map(|c| solver.change_for(c))
        .collect();
    changes.extend(solver.dropped.iter().cloned().map(Change::Dropped));
    let mods = solver
        .selected
        .iter()
        .map(|c| solver.lock_entry(c))
        .collect();

    Ok(Resolution {
        mods,
        diagnostics: solver.diagnostics.clone(),
        changes,
    })
}

/// Evaluate one edge against the selected set.
///
/// `Incompatible` edges invert: `Violated` means a conflicting mod is selected. An absent
/// `Optional`/`Embedded` edge is `Satisfied`; an absent `Required` edge is `Violated` when the
/// project is indexed and `Unknown` when it is not.
pub fn evaluate(edge: &Edge, selected: &[Candidate], index: &dyn CandidateIndex) -> Truth {
    let matching: Vec<&Candidate> = selected
        .iter()
        .filter(|c| c.project == edge.project || c.slug == edge.project)
        .collect();

    match edge.kind {
        // A `breaks`/`incompatible` edge is a negative constraint, so it is satisfied by *not*
        // matching: sodium breaks iris <1.8.13, not every iris.
        EdgeKind::Incompatible => {
            if matching.is_empty() {
                Truth::Satisfied
            } else {
                match holds(edge, &matching) {
                    Truth::Satisfied => Truth::Violated,
                    Truth::Violated => Truth::Satisfied,
                    Truth::Unknown => Truth::Unknown,
                }
            }
        }
        EdgeKind::Optional | EdgeKind::Embedded => {
            if matching.is_empty() {
                Truth::Satisfied
            } else {
                holds(edge, &matching)
            }
        }
        EdgeKind::Required => {
            if matching.is_empty() {
                match index.lookup(&edge.project) {
                    Known::Project { .. } => Truth::Violated,
                    Known::Unindexed => Truth::Unknown,
                }
            } else {
                holds(edge, &matching)
            }
        }
    }
}

/// Does any selected candidate satisfy the requirement while keyed to the same project?
///
/// `Unknown` beats `Violated`: a candidate that cannot name its version (a local jar, an
/// un-fingerprinted file) leaves the question open instead of answering "no".
fn holds(edge: &Edge, matching: &[&Candidate]) -> Truth {
    let mut unknown = false;
    for candidate in matching {
        match verdict(candidate, Some(&edge.requirement)) {
            Truth::Satisfied => return Truth::Satisfied,
            Truth::Unknown => unknown = true,
            Truth::Violated => {}
        }
    }
    if unknown {
        Truth::Unknown
    } else {
        Truth::Violated
    }
}

/// Environment of a candidate as the lockfile's `side` column.
fn side_of(environment: Environment) -> &'static str {
    match environment {
        Environment::ClientOnly => "client",
        Environment::ServerOnly => "server",
        Environment::ClientAndServer | Environment::Unknown => "both",
    }
}

/// Does the candidate's own metadata cover the target's version and loader?
fn fits_target(candidate: &Candidate, target: &Target) -> bool {
    let version_ok = candidate
        .game_versions
        .iter()
        .any(|g| g == &target.minecraft);
    // Only mods are loader-specific: a resource pack's `loaders` names things like `iris`.
    let loader_ok = candidate.path != "mods"
        || target.loader == "none"
        || candidate.loaders.iter().any(|l| l == &target.loader);
    version_ok && loader_ok && !excluded_by_date(candidate, target)
}

/// Cutoff filter for `--exclude-newer`.
///
/// Day granularity (`YYYY-MM-DD`) is enough for mods, and an excluded candidate is hidden from
/// messages too — uv is explicit that newer distributions are treated as if they did not exist.
fn excluded_by_date(candidate: &Candidate, target: &Target) -> bool {
    let Some(cutoff) = &target.exclude_newer else {
        return false;
    };
    match candidate.published.get(..10) {
        Some(published) => published > cutoff.as_str(),
        // A candidate without a usable date cannot be proven to be before the cutoff.
        None => !candidate.published.is_empty(),
    }
}

/// Is the requirement satisfied by a version number we actually know?
fn requirement_ok(candidate: &Candidate, requirement: Option<&Requirement>) -> bool {
    verdict(candidate, requirement) == Truth::Satisfied
}

/// Three-valued: a candidate that cannot name its version leaves the question open.
fn verdict(candidate: &Candidate, requirement: Option<&Requirement>) -> Truth {
    let known = !candidate.version_number.trim().is_empty();
    match requirement {
        None | Some(Requirement::Any) => Truth::Satisfied,
        Some(Requirement::Range(range)) => match known {
            true => satisfies(Dialect::Prefix, range, &candidate.version_number),
            false => Truth::Unknown,
        },
        Some(Requirement::Module { range, dialect }) => match known {
            true => satisfies(*dialect, range, &candidate.version_number),
            false => Truth::Unknown,
        },
    }
}

fn requirement_text(requirement: &Requirement) -> String {
    match requirement {
        Requirement::Any => "*".to_string(),
        Requirement::Range(range) | Requirement::Module { range, .. } => range.clone(),
    }
}

/// What the project *does* support, so a blocker says more than "no".
///
/// The most useful hint depends on which half of the filter failed: a version that exists on other
/// loaders points at the loader, otherwise the supported versions do.
fn availability_hint(candidates: &[Candidate], target: &Target) -> String {
    let same_version = candidates
        .iter()
        .any(|c| c.game_versions.iter().any(|g| g == &target.minecraft));
    if same_version {
        let loaders = join_unique(candidates.iter().flat_map(|c| c.loaders.iter().cloned()), 4);
        return match loaders.is_empty() {
            true => String::new(),
            false => format!(" (minecraft {} exists on: {loaders})", target.minecraft),
        };
    }
    // Candidates arrive newest-first, so this lists the most recent support first.
    let versions = join_unique(
        candidates
            .iter()
            .flat_map(|c| c.game_versions.iter().cloned()),
        6,
    );
    match versions.is_empty() {
        true => String::new(),
        false => format!(" (available: {versions})"),
    }
}

/// Deduplicated, order-preserving, capped join — keeps a diagnostic short and readable.
fn join_unique(items: impl Iterator<Item = String>, cap: usize) -> String {
    let mut seen = HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
            if out.len() == cap {
                break;
            }
        }
    }
    out.join(", ")
}

/// Selection order: a release beats a newer beta, then newest published wins, then the version id
/// breaks ties so the same index always resolves to the same version.
fn rank(candidate: &Candidate) -> (Channel, std::cmp::Reverse<&str>, std::cmp::Reverse<&str>) {
    (
        candidate.channel,
        std::cmp::Reverse(candidate.published.as_str()),
        std::cmp::Reverse(candidate.version_id.as_str()),
    )
}

/// Ranking for `--prerelease allow`: newest wins regardless of channel.
fn rank_newest(candidate: &Candidate) -> (std::cmp::Reverse<&str>, std::cmp::Reverse<&str>) {
    (
        std::cmp::Reverse(candidate.published.as_str()),
        std::cmp::Reverse(candidate.version_id.as_str()),
    )
}

enum Taken {
    /// Resolved and selected; carries the canonical slug.
    Selected(String),
    /// Handled by an earlier declaration or edge.
    Already,
    /// Not resolved; a diagnostic has been recorded.
    Failed,
}

struct Solver<'a> {
    target: &'a Target,
    index: &'a dyn CandidateIndex,
    current: &'a Lock,
    /// Versions an earlier attempt already ruled out.
    bans: &'a Bans,
    selected: Vec<Candidate>,
    /// Canonical slugs (and project ids) that are selected or already diagnosed.
    handled: HashSet<String>,
    /// Path from a declared root to a project, excluding the project itself.
    chains: HashMap<String, Vec<String>>,
    declared: HashSet<String>,
    root_requirements: HashMap<String, Vec<Requirement>>,
    dropped: Vec<String>,
    diagnostics: Vec<Diagnostic>,
}

impl<'a> Solver<'a> {
    fn new(
        target: &'a Target,
        current: &'a Lock,
        index: &'a dyn CandidateIndex,
        bans: &'a Bans,
    ) -> Self {
        Solver {
            target,
            index,
            current,
            bans,
            selected: Vec::new(),
            handled: HashSet::new(),
            chains: HashMap::new(),
            declared: HashSet::new(),
            root_requirements: HashMap::new(),
            dropped: Vec::new(),
            diagnostics: Vec::new(),
        }
    }

    fn canonical(&self, request: &str) -> String {
        match self.index.lookup(request) {
            Known::Project { canonical, .. } => canonical,
            Known::Unindexed => request.to_string(),
        }
    }

    fn is_handled(&self, request: &str) -> bool {
        let canonical = self.canonical(request);
        self.handled.contains(&canonical) || self.handled.contains(request)
    }

    /// The path that pulled a project in: the parent's chain plus the project itself.
    fn path_of(&self, slug: &str) -> Vec<String> {
        let mut path = self.chains.get(slug).cloned().unwrap_or_default();
        path.push(slug.to_string());
        path
    }

    fn diagnose(
        &mut self,
        kind: DiagnosticKind,
        severity: Severity,
        project: String,
        required_by: &[String],
        message: String,
        fix: Option<String>,
    ) {
        self.diagnostics.push(Diagnostic {
            severity,
            kind,
            project,
            required_by: required_by.to_vec(),
            message,
            fix,
        });
    }

    fn take(
        &mut self,
        request: &str,
        requirement: Option<&Requirement>,
        chain: &[String],
        root: bool,
    ) -> Taken {
        if self.is_handled(request) {
            return Taken::Already;
        }
        let canonical = self.canonical(request);
        self.handled.insert(canonical.clone());
        self.handled.insert(request.to_string());

        let candidates = match self.index.lookup(request) {
            Known::Project { candidates, .. } => candidates,
            Known::Unindexed => {
                let (kind, severity) = if root {
                    (DiagnosticKind::ProjectNotIndexed, Severity::Blocker)
                } else {
                    (DiagnosticKind::UnknownDependencyVersion, Severity::Warning)
                };
                // A key from another registry is not an unknown project: saying which registry
                // could not be read is the difference between "we have never heard of this" and
                // "you have not configured the route that knows it".
                let (message, fix) = match crate::mc::source::parse_project(request).0 {
                    crate::mc::source::SourceId::Modrinth => (
                        format!(
                            "{canonical} is not in the index (offline, or a project this build cannot read)"
                        ),
                        "refresh the index, or provide the file by hand".to_string(),
                    ),
                    // A registry that is not the default one always has a route; being unindexed
                    // means the lookup did not answer, so say that rather than blaming a
                    // configuration the user may well have set up correctly.
                    source => (
                        format!(
                            "{canonical} could not be read from {} (the lookup failed, or no such project exists)",
                            source.as_str()
                        ),
                        "check the key, or run 'mcv doctor' to see which registry routes this install can use"
                            .to_string(),
                    ),
                };
                self.diagnose(kind, severity, canonical.clone(), chain, message, Some(fix));
                return Taken::Failed;
            }
        };

        let fits: Vec<&Candidate> = candidates
            .iter()
            .filter(|c| fits_target(c, self.target))
            .collect();
        if fits.is_empty() {
            let (kind, what) = if root {
                (DiagnosticKind::NoCompatibleVersion, "has no version for")
            } else {
                (
                    DiagnosticKind::MissingRequiredDependency,
                    "is required but has no version for",
                )
            };
            let message = format!(
                "{canonical} {what} minecraft {} with loader {}{}",
                self.target.minecraft,
                self.target.loader,
                availability_hint(&candidates, self.target)
            );
            self.diagnose(
                kind,
                Severity::Blocker,
                canonical.clone(),
                chain,
                message,
                Some("choose another Minecraft version or loader, or drop the mod".to_string()),
            );
            return Taken::Failed;
        }

        // A root declaration constrains *every* candidate before release
        // preference, upgrade ranking or old-lock reuse. Previously only the
        // kept-lock branch checked the requirement, letting --upgrade choose
        // the newest incompatible release and write a stale lock.
        let fits = if let Some(requirements) =
            self.root_requirements.get(&canonical).filter(|_| root)
        {
            let matching = fits
                .into_iter()
                .filter(|candidate| {
                    requirements
                        .iter()
                        .all(|r| requirement_ok(candidate, Some(r)))
                })
                .collect::<Vec<_>>();
            if matching.is_empty() {
                let required = requirements
                    .iter()
                    .map(requirement_text)
                    .collect::<Vec<_>>()
                    .join(" AND ");
                self.diagnose(
                    DiagnosticKind::VersionRequirementViolated,
                    Severity::Blocker,
                    canonical.clone(),
                    chain,
                    format!("{canonical} has no version satisfying declared requirement {required} for Minecraft {} with loader {}",
                        self.target.minecraft,self.target.loader),
                    Some("pin an existing compatible version, or relax the declaration".into()),
                );
                return Taken::Failed;
            }
            matching
        } else {
            fits
        };

        let releases: Vec<&Candidate> = fits
            .iter()
            .copied()
            .filter(|c| c.channel == Channel::Release)
            .collect();

        // Pre-release policy, named after `uv --prerelease`.
        let selectable: Vec<&Candidate> = match self.target.prerelease {
            Prerelease::Disallow => {
                if releases.is_empty() {
                    let message = format!(
                        "{canonical} only has prerelease versions for minecraft {}",
                        self.target.minecraft
                    );
                    self.diagnose(
                        DiagnosticKind::OnlyPrereleaseAvailable,
                        Severity::Blocker,
                        canonical.clone(),
                        chain,
                        message,
                        Some("allow prereleases, or pin a released version".to_string()),
                    );
                    return Taken::Failed;
                }
                releases
            }
            Prerelease::Allow => fits,
            // A release is preferred; prereleases are the fallback, and the warning below says so.
            Prerelease::IfNecessary if releases.is_empty() => fits,
            Prerelease::IfNecessary => releases,
        };

        // Backtracking is what rules versions out, and a project whose every version is ruled out
        // is still selected: the blockers from this attempt are what the caller has to see.
        let unbanned: Vec<&Candidate> = selectable
            .iter()
            .copied()
            .filter(|c| !self.bans.is_banned(&c.slug, &c.version_id))
            .collect();
        let selectable = match unbanned.is_empty() {
            true => selectable,
            false => unbanned,
        };

        let chosen = self
            .choose(&selectable, requirement, self.target.prerelease)
            .clone();
        if self.target.prerelease == Prerelease::IfNecessary && chosen.channel != Channel::Release {
            let channel = match chosen.channel {
                Channel::Beta => "beta",
                _ => "alpha",
            };
            let message = format!(
                "{canonical} resolved to a {channel} version: no release supports minecraft {}",
                self.target.minecraft
            );
            self.diagnose(
                DiagnosticKind::OnlyPrereleaseAvailable,
                Severity::Warning,
                canonical.clone(),
                chain,
                message,
                None,
            );
        }

        self.chains.insert(canonical, chain.to_vec());
        self.selected.push(chosen);
        Taken::Selected(
            self.selected
                .last()
                .map(|c| c.slug.clone())
                .unwrap_or_default(),
        )
    }

    /// Minimum-change first: keep the locked version when it is still selectable and still
    /// satisfies the requirement, otherwise take the best of the rest.
    fn choose<'b>(
        &self,
        selectable: &[&'b Candidate],
        requirement: Option<&Requirement>,
        prerelease: Prerelease,
    ) -> &'b Candidate {
        let (slug, project) = match selectable.first() {
            Some(c) => (c.slug.as_str(), c.project.as_str()),
            None => ("", ""),
        };
        // `--upgrade` is the only thing that ignores the pinned version, and it has to happen here
        // rather than by filtering the lock: `Change` is reported against the real lock.
        let kept = match self.target.upgrade.covers(slug, project) {
            true => None,
            false => self
                .current
                .mods
                .iter()
                .find(|m| m.slug == slug || m.project_id == project)
                .map(|m| m.version_id.clone()),
        };
        if let Some(version_id) = kept
            && let Some(candidate) = selectable
                .iter()
                .copied()
                .find(|c| c.version_id == version_id)
            && requirement_ok(candidate, requirement)
        {
            return candidate;
        }
        match prerelease {
            // `--prerelease allow` means "newest wins", not "release first".
            Prerelease::Allow => selectable
                .iter()
                .copied()
                .min_by(|a, b| rank_newest(a).cmp(&rank_newest(b)))
                .expect("selectable is never empty here"),
            _ => selectable
                .iter()
                .copied()
                .min_by(|a, b| rank(a).cmp(&rank(b)))
                .expect("selectable is never empty here"),
        }
    }

    /// Edges declared by the registry plus whatever the jar's own metadata declares.
    ///
    /// The bytes win where both speak about the same dependency and kind: a registry edge is a
    /// hint with no version range, while the jar names the range it actually needs. Edges only the
    /// registry knows are kept, because it may name a project the jar spells differently. An edge
    /// that points back at the candidate itself is not an edge.
    fn edges_of(&self, candidate: &Candidate) -> Vec<Edge> {
        let jar = self.index.jar_edges(&candidate.sha1);
        if jar.is_empty() {
            return candidate.dependencies.clone();
        }
        let mut merged: Vec<Edge> = jar
            .into_iter()
            .filter(|edge| edge.project != candidate.project && edge.project != candidate.slug)
            .collect();
        for edge in &candidate.dependencies {
            let declared = merged
                .iter()
                .any(|j| j.project == edge.project && j.kind == edge.kind);
            if !declared {
                merged.push(edge.clone());
            }
        }
        merged
    }

    /// Edges that can only be judged once the whole selection is known.
    fn evaluate_edges(&mut self) {
        let mut extra: Vec<Diagnostic> = Vec::new();
        for candidate in &self.selected {
            let chain = self.path_of(&candidate.slug);
            for edge in self.edges_of(candidate) {
                let target = self
                    .selected
                    .iter()
                    .find(|s| s.project == edge.project || s.slug == edge.project);
                match edge.kind {
                    // A required dependency that is not selected at all was already reported by
                    // the closure; only a selected-but-unsatisfying one is judged here.
                    EdgeKind::Required => {
                        let Some(target) = target else { continue };
                        let required = requirement_text(&edge.requirement);
                        match evaluate(&edge, &self.selected, self.index) {
                            Truth::Satisfied => {}
                            Truth::Violated => extra.push(Diagnostic {
                                severity: Severity::Blocker,
                                kind: DiagnosticKind::VersionRequirementViolated,
                                project: target.slug.clone(),
                                required_by: chain.clone(),
                                message: format!(
                                    "{} {} does not satisfy the requirement {required} declared by {}",
                                    target.slug, target.version_number, candidate.slug
                                ),
                                fix: Some(
                                    "pin another version, or relax the declared requirement".to_string(),
                                ),
                            }),
                            Truth::Unknown => extra.push(Diagnostic {
                                severity: Severity::Warning,
                                kind: DiagnosticKind::UnknownDependencyVersion,
                                project: target.slug.clone(),
                                required_by: chain.clone(),
                                message: format!(
                                    "cannot verify that {} satisfies {required} required by {} (the file does not name a version)",
                                    target.slug, candidate.slug
                                ),
                                fix: Some("pin an explicit version".to_string()),
                            }),
                        }
                    }
                    EdgeKind::Incompatible => {
                        if evaluate(&edge, &self.selected, self.index) == Truth::Violated {
                            let other = target
                                .map(|t| t.slug.clone())
                                .unwrap_or_else(|| edge.project.clone());
                            let other_version =
                                target.map(|t| t.version_number.clone()).unwrap_or_default();
                            let wanted = match &edge.requirement {
                                Requirement::Any => String::new(),
                                requirement => format!(" {}", requirement_text(requirement)),
                            };
                            extra.push(Diagnostic {
                                severity: Severity::Blocker,
                                kind: DiagnosticKind::Incompatible,
                                project: candidate.slug.clone(),
                                required_by: chain.clone(),
                                message: format!(
                                    "{} declares incompatibility with {other}{wanted}, and {other} {other_version} is selected",
                                    candidate.slug
                                ),
                                fix: Some("remove one of them".to_string()),
                            });
                        }
                    }
                    EdgeKind::Optional | EdgeKind::Embedded => {}
                }
            }
        }
        self.diagnostics.extend(extra);
    }

    fn change_for(&self, candidate: &Candidate) -> Change {
        let Some(existing) = self
            .current
            .mods
            .iter()
            .find(|m| m.slug == candidate.slug || m.project_id == candidate.project)
        else {
            return Change::Added(candidate.slug.clone());
        };
        if existing.version_id == candidate.version_id {
            return Change::Kept(candidate.slug.clone());
        }
        let from = existing.version_id.clone();
        let to = candidate.version_id.clone();
        let project = candidate.slug.clone();
        let was = match self.index.lookup(&candidate.project) {
            Known::Project { candidates, .. } => candidates
                .into_iter()
                .find(|c| c.version_id == from)
                .map(|c| c.published),
            Known::Unindexed => None,
        };
        match was {
            Some(was) if candidate.published < was => Change::Downgraded { project, from, to },
            _ => Change::Upgraded { project, from, to },
        }
    }

    fn lock_entry(&self, candidate: &Candidate) -> LockedMod {
        let mut seen = HashSet::new();
        let dependencies = self
            .edges_of(candidate)
            .iter()
            .filter(|e| e.kind == EdgeKind::Required)
            .map(|e| self.canonical(&e.project))
            .filter(|slug| seen.insert(slug.clone()))
            .collect();
        LockedMod {
            slug: candidate.slug.clone(),
            project_id: candidate.project.clone(),
            version_id: candidate.version_id.clone(),
            version_number: candidate.version_number.clone(),
            name: candidate.name.clone(),
            filename: candidate.filename.clone(),
            sha1: candidate.sha1.clone(),
            url: candidate.url.clone(),
            fallback_urls: Vec::new(),
            size: candidate.size,
            path: candidate.path.clone(),
            declared: self.declared.contains(&candidate.slug),
            dependencies,
            side: side_of(candidate.environment).to_string(),
            client_env: None,
            server_env: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lock::MinecraftLock;
    use std::collections::BTreeMap;

    const MC: &str = "1.21.5";
    const OTHER_MC: &str = "1.21.4";

    fn target() -> Target {
        Target {
            minecraft: MC.to_string(),
            loader: "fabric".to_string(),
            prerelease: Prerelease::IfNecessary,
            exclude_newer: None,
            upgrade: Upgrade::None,
            with_dependencies: true,
        }
    }

    fn project_id(slug: &str) -> String {
        format!("{slug}-proj")
    }

    fn candidate(
        slug: &str,
        version: &str,
        channel: Channel,
        mc: &str,
        environment: Environment,
        published: &str,
    ) -> Candidate {
        Candidate {
            project: project_id(slug),
            slug: slug.to_string(),
            name: format!("{slug} {version}"),
            version_id: format!("{slug}-{version}"),
            version_number: version.to_string(),
            channel,
            game_versions: vec![mc.to_string()],
            loaders: vec!["fabric".to_string()],
            environment,
            published: published.to_string(),
            sha1: format!("{slug}-{version}-sha1"),
            filename: format!("{slug}-{version}.jar"),
            url: format!("https://example.com/{slug}-{version}.jar"),
            size: 1024,
            path: "mods".to_string(),
            dependencies: Vec::new(),
        }
    }

    fn release(slug: &str, version: &str, published: &str) -> Candidate {
        candidate(
            slug,
            version,
            Channel::Release,
            MC,
            Environment::ClientAndServer,
            published,
        )
    }

    fn edge(project: &str, kind: EdgeKind, requirement: Requirement) -> Edge {
        Edge {
            project: project.to_string(),
            kind,
            requirement,
            provenance: Provenance::Registry,
        }
    }

    fn required(project: &str) -> Edge {
        edge(project, EdgeKind::Required, Requirement::Any)
    }

    /// An edge the bytes declare: a module's own predicate, in its own dialect.
    fn module_edge(project: &str, kind: EdgeKind, range: &str, dialect: Dialect) -> Edge {
        Edge {
            project: project.to_string(),
            kind,
            requirement: Requirement::Module {
                range: range.to_string(),
                dialect,
            },
            provenance: Provenance::Jar,
        }
    }

    fn declared(slug: &str) -> Declared {
        Declared {
            project: slug.to_string(),
            requirement: Requirement::Any,
        }
    }

    /// In-memory index. An absent key is `Unindexed`; a present key with an empty list is a known
    /// project whose versions all fail the target.
    #[derive(Default, Clone)]
    struct Index {
        map: BTreeMap<String, Vec<Candidate>>,
        alias: BTreeMap<String, String>,
        /// Jar facts by SHA-1, as the real index supplies them.
        jar: BTreeMap<String, Vec<Edge>>,
    }

    impl Index {
        fn with(mut self, slug: &str, versions: Vec<Candidate>) -> Self {
            // The fixture knows how the tests name project ids, so a known project stays
            // resolvable even with zero candidates ("indexed, nothing fits").
            self.alias.insert(project_id(slug), slug.to_string());
            for c in &versions {
                self.alias.insert(c.project.clone(), slug.to_string());
            }
            self.map.insert(slug.to_string(), versions);
            self
        }

        fn with_jar_edges(mut self, sha1: &str, edges: Vec<Edge>) -> Self {
            self.jar.insert(sha1.to_string(), edges);
            self
        }
    }

    impl CandidateIndex for Index {
        fn lookup(&self, project: &str) -> Known {
            let key = self
                .alias
                .get(project)
                .map(String::as_str)
                .unwrap_or(project);
            match self.map.get(key) {
                Some(v) => Known::Project {
                    canonical: key.to_string(),
                    candidates: v.clone(),
                },
                None => Known::Unindexed,
            }
        }

        fn jar_edges(&self, sha1: &str) -> Vec<Edge> {
            self.jar.get(sha1).cloned().unwrap_or_default()
        }
    }

    fn locked(slug: &str, version_id: &str) -> LockedMod {
        LockedMod {
            slug: slug.to_string(),
            project_id: project_id(slug),
            version_id: version_id.to_string(),
            version_number: String::new(),
            name: slug.to_string(),
            filename: format!("{slug}.jar"),
            sha1: format!("{version_id}-sha1"),
            url: format!("https://example.com/{slug}.jar"),
            fallback_urls: Vec::new(),
            size: 1024,
            path: "mods".to_string(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".to_string(),
            client_env: None,
            server_env: None,
        }
    }

    fn lock_with(entries: &[(&str, &str)]) -> Lock {
        let mut lock = Lock {
            version: 1,
            minecraft: MinecraftLock {
                id: MC.to_string(),
                sha1: "mc-sha1".to_string(),
            },
            solve: None,
            superseded: Vec::new(),
            mods: Vec::new(),
        };
        for (slug, version_id) in entries {
            lock.mods.push(locked(slug, version_id));
        }
        lock
    }

    fn kinds(res: &Resolution) -> Vec<DiagnosticKind> {
        res.diagnostics.iter().map(|d| d.kind).collect()
    }

    fn find(res: &Resolution, kind: DiagnosticKind) -> &Diagnostic {
        res.diagnostics
            .iter()
            .find(|d| d.kind == kind)
            .unwrap_or_else(|| panic!("no {kind:?} in {:?}", res.diagnostics))
    }

    fn selected<'a>(res: &'a Resolution, slug: &str) -> Option<&'a LockedMod> {
        res.mods.iter().find(|m| m.slug == slug)
    }

    // ---- candidate selection -------------------------------------------------------------

    #[test]
    fn picks_newest_release_for_the_target() {
        let index = Index::default().with(
            "sodium",
            vec![
                candidate(
                    "sodium",
                    "0.9",
                    Channel::Release,
                    OTHER_MC,
                    Environment::ClientAndServer,
                    "2026-03-01",
                ),
                release("sodium", "0.5", "2026-01-01"),
                release("sodium", "0.6", "2026-02-01"),
            ],
        );

        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.6"),
            "newest release that supports the target wins, not the newest overall"
        );
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    }

    #[test]
    fn prefers_release_over_a_newer_beta() {
        let index = Index::default().with(
            "sodium",
            vec![
                candidate(
                    "sodium",
                    "0.7",
                    Channel::Beta,
                    MC,
                    Environment::ClientAndServer,
                    "2026-03-01",
                ),
                release("sodium", "0.6", "2026-02-01"),
            ],
        );

        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.6")
        );
        assert!(
            !kinds(&res).contains(&DiagnosticKind::OnlyPrereleaseAvailable),
            "a release was available, so prerelease is not the answer"
        );
    }

    #[test]
    fn blocker_when_no_version_supports_the_target() {
        let index = Index::default().with(
            "lithium",
            vec![candidate(
                "lithium",
                "0.1",
                Channel::Release,
                OTHER_MC,
                Environment::ClientAndServer,
                "2026-01-01",
            )],
        );

        let res = resolve(&target(), &[declared("lithium")], &lock_with(&[]), &index).unwrap();

        assert!(selected(&res, "lithium").is_none());
        assert!(!res.is_complete());
        let diag = find(&res, DiagnosticKind::NoCompatibleVersion);
        assert_eq!(diag.severity, Severity::Blocker);
        assert_eq!(diag.project, "lithium");
    }

    #[test]
    fn prerelease_only_is_a_blocker_when_disallowed() {
        let index = Index::default().with(
            "sodium",
            vec![candidate(
                "sodium",
                "0.7-alpha",
                Channel::Alpha,
                MC,
                Environment::ClientAndServer,
                "2026-03-01",
            )],
        );
        let strict = Target {
            prerelease: Prerelease::Disallow,
            ..target()
        };

        let res = resolve(&strict, &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert!(selected(&res, "sodium").is_none());
        let diag = find(&res, DiagnosticKind::OnlyPrereleaseAvailable);
        assert_eq!(diag.severity, Severity::Blocker);
        assert!(diag.fix.is_some(), "a blocker must say what to do");
    }

    #[test]
    fn prerelease_only_falls_back_with_a_warning_by_default() {
        let index = Index::default().with(
            "sodium",
            vec![candidate(
                "sodium",
                "0.7-alpha",
                Channel::Alpha,
                MC,
                Environment::ClientAndServer,
                "2026-03-01",
            )],
        );

        // `uv --prerelease if-necessary` is the default: fall back, but say so.
        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.7-alpha")
        );
        let diag = find(&res, DiagnosticKind::OnlyPrereleaseAvailable);
        assert_eq!(diag.severity, Severity::Warning);
        assert!(res.is_complete(), "a warning must not block the plan");
    }

    #[test]
    fn a_blocker_says_what_the_project_does_support() {
        // Wrong loader: 1.21.5 exists, just not on fabric.
        let apotheosis = {
            let mut candidate = candidate(
                "apotheosis",
                "1.0",
                Channel::Release,
                MC,
                Environment::ClientAndServer,
                "2026-01-01",
            );
            candidate.loaders = vec!["neoforge".to_string(), "forge".to_string()];
            candidate
        };
        let index = Index::default().with("apotheosis", vec![apotheosis]);

        let res = resolve(
            &target(),
            &[declared("apotheosis")],
            &lock_with(&[]),
            &index,
        )
        .unwrap();

        let diag = find(&res, DiagnosticKind::NoCompatibleVersion);
        assert!(
            diag.message.contains("exists on: neoforge, forge"),
            "{}",
            diag.message
        );
    }

    #[test]
    fn a_blocker_lists_the_versions_that_do_exist() {
        let index = Index::default().with(
            "botania",
            vec![
                candidate(
                    "botania",
                    "1.0",
                    Channel::Release,
                    "1.20.1",
                    Environment::ClientAndServer,
                    "2026-01-01",
                ),
                candidate(
                    "botania",
                    "0.9",
                    Channel::Release,
                    "1.19.2",
                    Environment::ClientAndServer,
                    "2025-01-01",
                ),
            ],
        );

        let res = resolve(&target(), &[declared("botania")], &lock_with(&[]), &index).unwrap();

        let diag = find(&res, DiagnosticKind::NoCompatibleVersion);
        assert!(
            diag.message.contains("available: 1.20.1, 1.19.2"),
            "{}",
            diag.message
        );
    }

    // ---- the bytes refine the registry ------------------------------------------------------

    #[test]
    fn a_jar_dependency_the_registry_never_mentioned_is_pulled_in() {
        // Most Modrinth mods declare nothing at all; their jar does.
        let index = Index::default()
            .with("iris", vec![release("iris", "1.8.8", "2026-01-01")])
            .with(
                "fabric-api",
                vec![release("fabric-api", "0.116", "2026-01-01")],
            )
            .with_jar_edges("iris-1.8.8-sha1", vec![required(&project_id("fabric-api"))]);

        let res = resolve(&target(), &[declared("iris")], &lock_with(&[]), &index).unwrap();

        assert!(
            selected(&res, "fabric-api").is_some(),
            "the jar's edge is followed like any other required dependency"
        );
        assert!(
            selected(&res, "iris")
                .unwrap()
                .dependencies
                .contains(&"fabric-api".to_string()),
            "and recorded in the lock"
        );
    }

    #[test]
    fn a_jar_range_replaces_the_registrys_coarse_requirement() {
        // The registry says "iris requires sodium"; sodium's jar says "iris >=0.6.0 required".
        let mut parent = release("iris", "1.8.8", "2026-01-01");
        parent.dependencies.push(required(&project_id("sodium")));
        let index = Index::default()
            .with("iris", vec![parent])
            .with("sodium", vec![release("sodium", "0.5.0", "2026-01-01")])
            .with_jar_edges(
                "iris-1.8.8-sha1",
                vec![module_edge(
                    &project_id("sodium"),
                    EdgeKind::Required,
                    ">=0.6.0",
                    Dialect::Fabric,
                )],
            );

        let res = resolve(&target(), &[declared("iris")], &lock_with(&[]), &index).unwrap();

        let diag = find(&res, DiagnosticKind::VersionRequirementViolated);
        assert!(diag.message.contains(">=0.6.0"), "{}", diag.message);
    }

    #[test]
    fn an_incompatible_edge_only_fires_inside_its_range() {
        // sodium breaks iris <1.8.13: 1.8.8 is inside that range, 1.9.0 is not.
        let breaks = module_edge(
            &project_id("iris"),
            EdgeKind::Incompatible,
            "<1.8.13",
            Dialect::Fabric,
        );
        let inside = vec![release("iris", "1.8.8", "2026-01-01")];
        let outside = vec![release("iris", "1.9.0", "2026-06-01")];

        assert_eq!(
            evaluate(&breaks, &inside, &Index::default()),
            Truth::Violated,
            "a matching version is the conflict"
        );
        assert_eq!(
            evaluate(&breaks, &outside, &Index::default()),
            Truth::Satisfied,
            "a version outside the range is fine, unlike a range-less registry edge"
        );
    }

    // ---- bounded backtracking --------------------------------------------------------------

    #[test]
    fn backtracking_picks_an_older_version_to_avoid_a_conflict() {
        // sodium 0.9 breaks iris; 0.7 does not. The registry cannot see either fact, the jars can.
        let breaks = module_edge(
            &project_id("iris"),
            EdgeKind::Incompatible,
            "<1.8.13",
            Dialect::Fabric,
        );
        let index = Index::default()
            .with(
                "sodium",
                vec![
                    release("sodium", "0.9", "2026-03-01"),
                    release("sodium", "0.7", "2026-01-01"),
                ],
            )
            .with("iris", vec![release("iris", "1.8.8", "2026-01-01")])
            .with_jar_edges("sodium-0.9-sha1", vec![breaks]);

        let res = resolve(
            &target(),
            &[declared("sodium"), declared("iris")],
            &lock_with(&[]),
            &index,
        )
        .unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.7"),
            "the newest version was skipped because its own metadata rules it out"
        );
        assert!(res.is_complete());
        let note = find(&res, DiagnosticKind::AvoidedConflict);
        assert_eq!(note.severity, Severity::Note);
        assert!(note.message.contains("sodium 0.9"), "{}", note.message);
    }

    #[test]
    fn backtracking_moves_the_parent_when_a_dependency_cannot_be_met() {
        // mod-a 2.0 needs a library that has no version for this target; mod-a 1.0 needs nothing.
        let mut new = release("mod-a", "2.0", "2026-02-01");
        new.dependencies.push(required(&project_id("lib-x")));
        let index = Index::default()
            .with("mod-a", vec![new, release("mod-a", "1.0", "2026-01-01")])
            .with("lib-x", Vec::new());

        let res = resolve(&target(), &[declared("mod-a")], &lock_with(&[]), &index).unwrap();

        assert_eq!(
            selected(&res, "mod-a").map(|m| m.version_id.as_str()),
            Some("mod-a-1.0")
        );
        assert!(res.is_complete());
        assert!(
            !kinds(&res).contains(&DiagnosticKind::MissingRequiredDependency),
            "the superseded version's problem is gone with it: {:?}",
            res.diagnostics
        );
    }

    #[test]
    fn a_version_the_lock_pinned_is_moved_when_it_cannot_be_met() {
        // Minimum change keeps 2.0 until backtracking proves it cannot work.
        let mut new = release("mod-a", "2.0", "2026-02-01");
        new.dependencies.push(required(&project_id("lib-x")));
        let index = Index::default()
            .with("mod-a", vec![new, release("mod-a", "1.0", "2026-01-01")])
            .with("lib-x", Vec::new());

        let res = resolve(
            &target(),
            &[declared("mod-a")],
            &lock_with(&[("mod-a", "mod-a-2.0")]),
            &index,
        )
        .unwrap();

        assert_eq!(
            selected(&res, "mod-a").map(|m| m.version_id.as_str()),
            Some("mod-a-1.0")
        );
        assert!(
            matches!(res.changes.as_slice(), [Change::Downgraded { .. }]),
            "moving back to an older version is a downgrade: {:?}",
            res.changes
        );
    }

    #[test]
    fn backtracking_stops_at_the_bound_instead_of_searching_forever() {
        // Every sodium version breaks iris, so no attempt can succeed.
        let breaks = || {
            vec![module_edge(
                &project_id("iris"),
                EdgeKind::Incompatible,
                "<1.8.13",
                Dialect::Fabric,
            )]
        };
        let index = Index::default()
            .with(
                "sodium",
                vec![
                    release("sodium", "0.9", "2026-03-01"),
                    release("sodium", "0.8", "2026-02-01"),
                    release("sodium", "0.7", "2026-01-01"),
                ],
            )
            .with("iris", vec![release("iris", "1.8.8", "2026-01-01")])
            .with_jar_edges("sodium-0.9-sha1", breaks())
            .with_jar_edges("sodium-0.8-sha1", breaks())
            .with_jar_edges("sodium-0.7-sha1", breaks());

        let res = resolve(
            &target(),
            &[declared("sodium"), declared("iris")],
            &lock_with(&[]),
            &index,
        )
        .unwrap();

        assert!(!res.is_complete(), "no version avoids the conflict");
        assert!(find(&res, DiagnosticKind::Incompatible).severity == Severity::Blocker);
        assert!(
            !kinds(&res).contains(&DiagnosticKind::AvoidedConflict),
            "nothing was avoided, so nothing is claimed"
        );
    }

    #[test]
    fn an_edge_pointing_back_at_the_candidate_is_not_a_dependency() {
        // A mod "requiring" itself (by id or by provide) must not become a self-dependency.
        let index = Index::default()
            .with("sodium", vec![release("sodium", "0.6", "2026-01-01")])
            .with_jar_edges(
                "sodium-0.6-sha1",
                vec![required(&project_id("sodium")), required("sodium")],
            );

        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert!(res.is_complete());
        assert!(
            selected(&res, "sodium").unwrap().dependencies.is_empty(),
            "self-edges are dropped: {:?}",
            res.diagnostics
        );
    }

    #[test]
    fn a_clean_resolution_is_not_reported_as_having_avoided_anything() {
        let index = Index::default().with("sodium", vec![release("sodium", "0.6", "2026-01-01")]);

        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert!(res.is_complete());
        assert!(res.diagnostics.is_empty(), "{:?}", res.diagnostics);
    }

    #[test]
    fn a_module_requirement_is_evaluated_in_its_own_dialect() {
        let strict = module_edge(
            "sodium-proj",
            EdgeKind::Required,
            ">=0.6.0",
            Dialect::Fabric,
        );
        let old = vec![release("sodium", "0.5.0", "2026-01-01")];
        let new = vec![release("sodium", "0.7.0", "2026-02-01")];

        assert_eq!(evaluate(&strict, &old, &Index::default()), Truth::Violated);
        assert_eq!(evaluate(&strict, &new, &Index::default()), Truth::Satisfied);
    }

    // ---- dependency closure opt-out -------------------------------------------------------

    #[test]
    fn without_dependencies_only_the_declared_projects_are_selected() {
        let mut parent = release("sodium", "0.6", "2026-02-01");
        parent
            .dependencies
            .push(required(&project_id("fabric-api")));
        let index = Index::default().with("sodium", vec![parent]).with(
            "fabric-api",
            vec![release("fabric-api", "0.116", "2026-01-01")],
        );
        let no_deps = Target {
            with_dependencies: false,
            ..target()
        };

        let res = resolve(&no_deps, &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert!(selected(&res, "sodium").is_some());
        assert!(
            selected(&res, "fabric-api").is_none(),
            "--no-deps must not pull the closure in"
        );
    }

    // ---- upgrade policy --------------------------------------------------------------------

    #[test]
    fn upgrade_all_moves_a_pinned_project_to_the_newest() {
        let index = Index::default().with(
            "sodium",
            vec![
                release("sodium", "0.5", "2026-01-01"),
                release("sodium", "0.6", "2026-02-01"),
            ],
        );
        let upgrade_all = Target {
            upgrade: Upgrade::All,
            ..target()
        };

        let res = resolve(
            &upgrade_all,
            &[declared("sodium")],
            &lock_with(&[("sodium", "sodium-0.5")]),
            &index,
        )
        .unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.6")
        );
        // The change is still reported against the real lock.
        assert!(matches!(res.changes.as_slice(), [Change::Upgraded { .. }]));
    }

    #[test]
    fn upgrade_package_moves_only_the_named_project() {
        let index = Index::default()
            .with(
                "sodium",
                vec![
                    release("sodium", "0.5", "2026-01-01"),
                    release("sodium", "0.6", "2026-02-01"),
                ],
            )
            .with(
                "lithium",
                vec![
                    release("lithium", "0.1", "2026-01-01"),
                    release("lithium", "0.2", "2026-02-01"),
                ],
            );
        let upgrade_one = Target {
            upgrade: Upgrade::Packages(vec!["sodium".to_string()]),
            ..target()
        };

        let res = resolve(
            &upgrade_one,
            &[declared("sodium"), declared("lithium")],
            &lock_with(&[("sodium", "sodium-0.5"), ("lithium", "lithium-0.1")]),
            &index,
        )
        .unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.6")
        );
        assert_eq!(
            selected(&res, "lithium").map(|m| m.version_id.as_str()),
            Some("lithium-0.1"),
            "a project that was not named stays pinned"
        );
    }

    // ---- reproducibility (--exclude-newer) -----------------------------------------------

    #[test]
    fn exclude_newer_hides_versions_published_after_the_cutoff() {
        let index = Index::default().with(
            "sodium",
            vec![
                release("sodium", "0.5", "2026-01-15T00:00:00Z"),
                release("sodium", "0.6", "2026-03-01T00:00:00Z"),
            ],
        );
        let as_of = Target {
            exclude_newer: Some("2026-02-01".to_string()),
            ..target()
        };

        let res = resolve(&as_of, &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.5"),
            "the March release must look like it does not exist"
        );
        assert!(res.is_complete());
    }

    #[test]
    fn exclude_newer_can_make_a_mod_unresolvable_without_mentioning_the_cutoff() {
        let index = Index::default().with(
            "sodium",
            vec![release("sodium", "0.6", "2026-03-01T00:00:00Z")],
        );
        let as_of = Target {
            exclude_newer: Some("2026-02-01".to_string()),
            ..target()
        };

        let res = resolve(&as_of, &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        let diag = find(&res, DiagnosticKind::NoCompatibleVersion);
        assert_eq!(diag.severity, Severity::Blocker);
        assert!(
            !diag.message.contains("exclude-newer") && !diag.message.contains("2026-02-01"),
            "uv hides the cutoff from messages: {}",
            diag.message
        );
    }

    #[test]
    fn allow_takes_the_newest_even_when_it_is_a_prerelease() {
        let index = Index::default().with(
            "sodium",
            vec![
                candidate(
                    "sodium",
                    "0.7-beta",
                    Channel::Beta,
                    MC,
                    Environment::ClientAndServer,
                    "2026-03-01",
                ),
                release("sodium", "0.6", "2026-02-01"),
            ],
        );
        let lenient = Target {
            prerelease: Prerelease::Allow,
            ..target()
        };

        let res = resolve(&lenient, &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.7-beta"),
            "`allow` means newest wins, not release first"
        );
        assert!(
            !kinds(&res).contains(&DiagnosticKind::OnlyPrereleaseAvailable),
            "the user asked for prereleases: {:?}",
            res.diagnostics
        );
    }

    // ---- minimum-change policy -----------------------------------------------------------

    #[test]
    fn keeps_the_locked_version_when_it_still_fits() {
        let index = Index::default().with(
            "sodium",
            vec![
                release("sodium", "0.5", "2026-01-01"),
                release("sodium", "0.6", "2026-02-01"),
            ],
        );

        let res = resolve(
            &target(),
            &[declared("sodium")],
            &lock_with(&[("sodium", "sodium-0.5")]),
            &index,
        )
        .unwrap();

        assert_eq!(
            selected(&res, "sodium").map(|m| m.version_id.as_str()),
            Some("sodium-0.5"),
            "a version that still fits is not upgraded unless asked"
        );
        assert!(res.changes.contains(&Change::Kept("sodium".to_string())));
        assert!(
            !res.changes
                .iter()
                .any(|c| matches!(c, Change::Upgraded { .. })),
            "nothing was forced to move: {:?}",
            res.changes
        );
    }

    #[test]
    fn moves_only_what_the_target_forces() {
        let index = Index::default()
            .with(
                "alpha-mod",
                vec![
                    release("alpha-mod", "1.0", "2026-01-01"),
                    release("alpha-mod", "2.0", "2026-02-01"),
                ],
            )
            .with(
                "beta-mod",
                vec![
                    candidate(
                        "beta-mod",
                        "1.0",
                        Channel::Release,
                        OTHER_MC,
                        Environment::ClientAndServer,
                        "2026-01-01",
                    ),
                    release("beta-mod", "2.0", "2026-02-01"),
                ],
            );

        let res = resolve(
            &target(),
            &[declared("alpha-mod"), declared("beta-mod")],
            &lock_with(&[("alpha-mod", "alpha-mod-1.0"), ("beta-mod", "beta-mod-1.0")]),
            &index,
        )
        .unwrap();

        assert_eq!(
            selected(&res, "alpha-mod").map(|m| m.version_id.as_str()),
            Some("alpha-mod-1.0"),
            "unrelated mods must not be dragged along"
        );
        assert_eq!(
            selected(&res, "beta-mod").map(|m| m.version_id.as_str()),
            Some("beta-mod-2.0"),
            "the mod that cannot follow the target is the one that moves"
        );
        assert_eq!(
            res.changes
                .iter()
                .filter(|c| matches!(c, Change::Upgraded { .. }))
                .count(),
            1,
            "exactly one upgrade: {:?}",
            res.changes
        );
        assert!(res.is_complete());
    }

    // ---- dependency closure and attribution ----------------------------------------------

    #[test]
    fn required_dependency_is_pulled_in_as_transitive() {
        let mut parent = release("sodium", "0.6", "2026-02-01");
        parent
            .dependencies
            .push(required(&project_id("fabric-api")));
        let index = Index::default().with("sodium", vec![parent]).with(
            "fabric-api",
            vec![release("fabric-api", "0.116", "2026-01-01")],
        );

        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        let dep = selected(&res, "fabric-api").expect("required dependency must be installed");
        assert!(
            !dep.declared,
            "a transitive dependency is not user-declared"
        );
        assert!(selected(&res, "sodium").unwrap().declared);
        assert!(res.is_complete());
    }

    #[test]
    fn missing_required_dependency_is_a_blocker_naming_the_parent() {
        let mut parent = release("sodium", "0.6", "2026-02-01");
        parent
            .dependencies
            .push(required(&project_id("fabric-api")));
        let index = Index::default()
            .with("sodium", vec![parent])
            .with("fabric-api", vec![]); // indexed, but nothing fits the target

        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        assert!(!res.is_complete());
        let diag = find(&res, DiagnosticKind::MissingRequiredDependency);
        assert_eq!(diag.severity, Severity::Blocker);
        assert_eq!(diag.project, "fabric-api");
        assert_eq!(
            diag.required_by,
            vec!["sodium".to_string()],
            "a failure must say who pulled it in"
        );
    }

    #[test]
    fn blocker_carries_the_whole_chain_from_the_declared_root() {
        let mut root = release("pack-mod", "1.0", "2026-01-01");
        root.dependencies.push(required(&project_id("library")));
        let mut library = release("library", "2.0", "2026-01-01");
        library.dependencies.push(required(&project_id("core-lib")));
        let index = Index::default()
            .with("pack-mod", vec![root])
            .with("library", vec![library])
            .with(
                "core-lib",
                vec![candidate(
                    "core-lib",
                    "1.0",
                    Channel::Release,
                    OTHER_MC,
                    Environment::ClientAndServer,
                    "2026-01-01",
                )],
            );

        let res = resolve(&target(), &[declared("pack-mod")], &lock_with(&[]), &index).unwrap();

        let diag = find(&res, DiagnosticKind::MissingRequiredDependency);
        assert_eq!(diag.project, "core-lib");
        assert_eq!(
            diag.required_by,
            vec!["pack-mod".to_string(), "library".to_string()],
            "the why-chain is root first"
        );
    }

    #[test]
    fn declared_project_the_index_cannot_cover_is_a_blocker_not_a_silent_drop() {
        let index = Index::default().with("sodium", vec![release("sodium", "0.6", "2026-01-01")]);

        let res = resolve(
            &target(),
            &[declared("sodium"), declared("github-only-mod")],
            &lock_with(&[]),
            &index,
        )
        .unwrap();

        assert!(selected(&res, "github-only-mod").is_none());
        let diag = find(&res, DiagnosticKind::ProjectNotIndexed);
        assert_eq!(diag.severity, Severity::Blocker);
        assert_eq!(diag.project, "github-only-mod");
        assert!(
            res.changes
                .contains(&Change::Dropped("github-only-mod".to_string()))
        );
    }

    // ---- three-valued evaluation ---------------------------------------------------------

    #[test]
    fn absent_optional_dependency_is_satisfied() {
        let index = Index::default();
        let optional = edge("jei", EdgeKind::Optional, Requirement::Any);

        assert_eq!(evaluate(&optional, &[], &index), Truth::Satisfied);
    }

    #[test]
    fn indexed_but_absent_required_dependency_is_violated() {
        let index = Index::default().with("fabric-api", vec![]);
        let required_edge = required("fabric-api");

        assert_eq!(
            evaluate(&required_edge, &[], &index),
            Truth::Violated,
            "we know the project and it has nothing that fits"
        );
    }

    #[test]
    fn unindexed_required_dependency_is_unknown_never_satisfied() {
        let index = Index::default();
        let required_edge = required("github-only-mod");

        assert_eq!(
            evaluate(&required_edge, &[], &index),
            Truth::Unknown,
            "absence of evidence is not evidence of absence"
        );
    }

    #[test]
    fn requirement_violation_is_violated_and_attributed() {
        let index = Index::default().with(
            "fabric-api",
            vec![release("fabric-api", "0.9", "2026-01-01")],
        );
        let mut parent = release("sodium", "0.6", "2026-02-01");
        parent.dependencies.push(edge(
            &project_id("fabric-api"),
            EdgeKind::Required,
            Requirement::Range("0.5".to_string()),
        ));

        let selected = vec![release("fabric-api", "0.9", "2026-01-01")];
        let strict = edge(
            "fabric-api",
            EdgeKind::Required,
            Requirement::Range("0.5".to_string()),
        );
        assert_eq!(evaluate(&strict, &selected, &index), Truth::Violated);

        let index = Index::default().with("sodium", vec![parent]).with(
            "fabric-api",
            vec![release("fabric-api", "0.9", "2026-01-01")],
        );
        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        let diag = find(&res, DiagnosticKind::VersionRequirementViolated);
        assert_eq!(diag.severity, Severity::Blocker);
        assert!(
            diag.message.contains("0.5"),
            "the message must name the requirement: {}",
            diag.message
        );
        assert_eq!(diag.required_by, vec!["sodium".to_string()]);
    }

    #[test]
    fn missing_version_metadata_is_unknown_not_satisfied() {
        let index = Index::default();
        let strict = edge(
            "local-jar-mod",
            EdgeKind::Required,
            Requirement::Range("0.5".to_string()),
        );
        let mut anonymous = release("local-jar-mod", "0.6", "2026-01-01");
        anonymous.version_number = String::new();

        assert_eq!(
            evaluate(&strict, std::slice::from_ref(&anonymous), &index),
            Truth::Unknown,
            "a version we cannot name cannot satisfy a range"
        );

        let mut parent = release("sodium", "0.6", "2026-02-01");
        parent.dependencies.push(strict.clone());
        let index = Index::default()
            .with("sodium", vec![parent])
            .with("local-jar-mod", vec![anonymous]);
        let res = resolve(&target(), &[declared("sodium")], &lock_with(&[]), &index).unwrap();

        let diag = find(&res, DiagnosticKind::UnknownDependencyVersion);
        assert_eq!(diag.severity, Severity::Warning);
        assert!(res.is_complete(), "unknown is reported, not fatal");
    }

    #[test]
    fn incompatible_edge_reports_a_conflict() {
        let mut parent = release("sodium", "0.6", "2026-02-01");
        parent.dependencies.push(edge(
            &project_id("optifine-shim"),
            EdgeKind::Incompatible,
            Requirement::Any,
        ));
        let shim = release("optifine-shim", "1.0", "2026-01-01");

        assert_eq!(
            evaluate(
                &parent.dependencies[0],
                std::slice::from_ref(&shim),
                &Index::default()
            ),
            Truth::Violated
        );

        let index = Index::default()
            .with("sodium", vec![parent])
            .with("optifine-shim", vec![shim]);
        let res = resolve(
            &target(),
            &[declared("sodium"), declared("optifine-shim")],
            &lock_with(&[]),
            &index,
        )
        .unwrap();

        let diag = find(&res, DiagnosticKind::Incompatible);
        assert_eq!(diag.severity, Severity::Blocker);
        assert!(
            diag.message.contains("optifine-shim"),
            "the message must name the conflicting mod: {}",
            diag.message
        );
    }
    #[test]
    fn explicit_ferritecore_hotfix_pin_overrides_latest_even_when_upgrading() {
        let project = "ferrite-core";
        let hotfix = "7.0.2-hotfix-fabric";
        let index = Index::default().with(
            project,
            vec![
                release(project, "7.0.3", "2026-02-01"),
                release(project, hotfix, "2026-01-01"),
                release(project, "7.0.2-hotfix-fabric-extra", "2026-03-01"),
                candidate(
                    project,
                    hotfix,
                    Channel::Release,
                    OTHER_MC,
                    Environment::ClientAndServer,
                    "2026-05-01",
                ),
            ],
        );
        let mut target = target();
        target.upgrade = Upgrade::All;
        let old = lock_with(&[(project, "ferrite-core-7.0.3")]);
        let before = old.mods[0].version_id.clone();
        let wanted = Declared {
            project: project.into(),
            requirement: Requirement::Range(hotfix.into()),
        };
        let res = resolve(&target, &[wanted], &old, &index).unwrap();
        assert!(res.is_complete());
        assert_eq!(selected(&res, project).unwrap().version_number, hotfix);
        assert_eq!(old.mods[0].version_id, before);
        let res = resolve(
            &target,
            &[Declared {
                project: project.into(),
                requirement: Requirement::Range("7.0.0-unavailable".into()),
            }],
            &old,
            &index,
        )
        .unwrap();
        assert!(!res.is_complete());
        assert!(selected(&res, project).is_none());
        assert_eq!(
            find(&res, DiagnosticKind::VersionRequirementViolated).severity,
            Severity::Blocker
        );
        assert_eq!(old.mods[0].version_id, before);
    }

    #[test]
    fn root_alias_constraints_are_intersected_and_prerelease_policy_uses_only_matching_candidates()
    {
        let project = "ferrite-core";
        let index = Index::default().with(
            project,
            vec![
                release(project, "7.0.3", "2026-02-01"),
                candidate(
                    project,
                    "7.0.2-hotfix-fabric",
                    Channel::Beta,
                    MC,
                    Environment::ClientAndServer,
                    "2026-01-01",
                ),
            ],
        );
        let target = target();
        let declaration = |project: String, range: &str| Declared {
            project,
            requirement: Requirement::Range(range.into()),
        };
        let declarations = [
            declaration(project.into(), "7.0"),
            declaration(project_id(project), "7.0.2-hotfix-fabric"),
        ];
        let res = resolve(&target, &declarations, &lock_with(&[]), &index).unwrap();
        assert!(res.is_complete());
        assert_eq!(
            selected(&res, project).unwrap().version_number,
            "7.0.2-hotfix-fabric"
        );
        let conflict = [
            declaration(project.into(), "=7.0.3"),
            declaration(project_id(project), "7.0.2-hotfix-fabric"),
        ];
        let res = resolve(&target, &conflict, &lock_with(&[]), &index).unwrap();
        assert!(!res.is_complete());
        assert!(selected(&res, project).is_none());
    }
}

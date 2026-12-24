//! `TargetPlan`: what `mcv pin` / `mcv lock` would do, computed without touching disk.
//!
//! Pure, like `ModSync`: instance + lock + resolution in, declaration delta + lock delta + report
//! out. The commands only render and write.

use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod, SolveLock};
use crate::mc::modsync::SideFilter;
use crate::mc::resolve::{
    Change, Diagnostic, DiagnosticKind, Prerelease, Resolution, Severity, Target,
};

/// How many blocker derivations the text report spells out before summarising the rest.
const MAX_CHAINS: usize = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    Info,
    Warning,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReportLine {
    pub level: Level,
    pub text: String,
}

/// The decision a command applies: which mods to lock, what to say about it.
#[derive(Debug, Clone)]
pub struct TargetPlan {
    pub mods: Vec<LockedMod>,
    pub solve: SolveLock,
    /// Resolution diagnostics plus the ones only an instance can produce (side filtering).
    pub diagnostics: Vec<Diagnostic>,
    pub changes: Vec<Change>,
    /// No `Blocker` anywhere: a command may write this plan.
    pub complete: bool,
    pub lines: Vec<ReportLine>,
}

impl TargetPlan {
    pub fn new(current: &Lock, resolution: Resolution, target: &Target, side: SideFilter) -> Self {
        // Completeness is the resolution's call; side findings are warnings by construction.
        let complete = resolution.is_complete();
        let Resolution {
            mods,
            mut diagnostics,
            changes,
        } = resolution;
        let side = side_findings(&mods, side);
        debug_assert!(
            side.iter().all(|d| d.severity != Severity::Blocker),
            "a side finding must never block a plan"
        );
        diagnostics.extend(side);
        let blockers = diagnostics
            .iter()
            .filter(|d| d.severity == Severity::Blocker)
            .count();
        let lines = render(
            &mods,
            current,
            &changes,
            &diagnostics,
            target,
            complete,
            blockers,
        );
        TargetPlan {
            mods,
            solve: SolveLock {
                loader: target.loader.clone(),
                prerelease: prerelease_name(target.prerelease).to_string(),
                // Which routes answered is a property of the installation, not of the target, so the
                // command layer fills it in when it writes the lock (see `plan::route_drift`).
                routes: Vec::new(),
                exclude_newer: target.exclude_newer.clone(),
            },
            diagnostics,
            changes,
            complete,
            lines,
        }
    }

    /// Machine-readable form for `--json`: a fixed shape, so scripts can rely on it.
    pub fn json(&self, target: &Target) -> serde_json::Value {
        serde_json::json!({
            "complete": self.complete,
            "target": {
                "minecraft": target.minecraft,
                "loader": target.loader,
                "prerelease": prerelease_name(target.prerelease),
            },
            "changes": self.changes.iter().map(change_json).collect::<Vec<_>>(),
            "diagnostics": self.diagnostics.iter().map(diagnostic_json).collect::<Vec<_>>(),
            "mods": self.mods.iter().map(|m| serde_json::json!({
                "slug": m.slug,
                "project_id": m.project_id,
                "version_id": m.version_id,
                "version_number": m.version_number,
                "filename": m.filename,
                "sha1": m.sha1,
                "side": m.side,
                "declared": m.declared,
            })).collect::<Vec<_>>(),
        })
    }
}

fn change_json(change: &Change) -> serde_json::Value {
    match change {
        Change::Added(slug) => serde_json::json!({ "kind": "added", "project": slug }),
        Change::Kept(slug) => serde_json::json!({ "kind": "kept", "project": slug }),
        Change::Upgraded { project, from, to } => {
            serde_json::json!({ "kind": "upgraded", "project": project, "from": from, "to": to })
        }
        Change::Downgraded { project, from, to } => {
            serde_json::json!({ "kind": "downgraded", "project": project, "from": from, "to": to })
        }
        Change::Dropped(slug) => serde_json::json!({ "kind": "dropped", "project": slug }),
    }
}

fn diagnostic_json(diag: &Diagnostic) -> serde_json::Value {
    serde_json::json!({
        "severity": severity_name(diag.severity),
        "kind": kind_name(diag.kind),
        "project": diag.project,
        "required_by": diag.required_by,
        "message": diag.message,
        "fix": diag.fix,
    })
}

pub fn severity_name(severity: Severity) -> &'static str {
    match severity {
        Severity::Blocker => "blocker",
        Severity::Warning => "warning",
        Severity::Note => "note",
    }
}

pub fn kind_name(kind: DiagnosticKind) -> &'static str {
    match kind {
        DiagnosticKind::NoCompatibleVersion => "no-compatible-version",
        DiagnosticKind::OnlyPrereleaseAvailable => "only-prerelease-available",
        DiagnosticKind::MissingRequiredDependency => "missing-required-dependency",
        DiagnosticKind::VersionRequirementViolated => "version-requirement-violated",
        DiagnosticKind::UnknownDependencyVersion => "unknown-dependency-version",
        DiagnosticKind::ClientOnlyOnServer => "client-only-on-server",
        DiagnosticKind::ClientOnlyDependency => "client-only-dependency",
        DiagnosticKind::Incompatible => "incompatible",
        DiagnosticKind::ProjectNotIndexed => "project-not-indexed",
        DiagnosticKind::AvoidedConflict => "avoided-conflict",
        DiagnosticKind::UnjudgedVersion => "unjudged-version",
    }
}

/// Files the previous lock owned that the new resolution does not: `sync` has to delete them.
///
/// Overwriting the lock drops the only record of those files, after which they look like
/// untracked local jars and are preserved forever.
pub fn superseded_entries(previous: &Lock, mods: &[LockedMod]) -> Vec<String> {
    let mut out: Vec<String> = previous
        .superseded
        .iter()
        .filter(|entry| {
            !mods
                .iter()
                .any(|m| format!("{}/{}", m.path, m.filename) == **entry)
        })
        .cloned()
        .collect();
    for old in &previous.mods {
        let still_wanted = mods
            .iter()
            .any(|m| m.path == old.path && m.filename == old.filename);
        let entry = format!("{}/{}", old.path, old.filename);
        if !still_wanted && !out.contains(&entry) {
            out.push(entry);
        }
    }
    out
}

/// The solve inputs a caller wants the lock checked against.
///
/// `None` means "this caller has no opinion": `mcv sync --locked` has no prerelease flag, so it
/// must not call a lock stale over a policy it never asked about.
#[derive(Debug, Clone, Default)]
pub struct SolveRequest {
    pub prerelease: Option<Prerelease>,
    pub exclude_newer: Option<String>,
}

/// What a check found. `mcv lock --check` and `mcv sync --locked` both go through
/// [`lock_state`], so "we cannot tell" is never reported as "fine".
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LockState {
    Current,
    Stale(String),
    /// The lock records no version to compare, so the declaration cannot be verified offline.
    Unverifiable(String),
}

/// Whether the routes a lock was solved through still match this installation's.
///
/// Not a staleness input: a route changes how fresh an answer is, not which project a key names, so
/// the pinned bytes stay the pinned bytes. It is worth saying anyway, because a mirror that lags
/// behind the registry is the difference between "this is the newest version" and "this is the
/// newest version the mirror has seen". A lock with no recorded routes is *unknown*, not matching:
/// locks written before routes were recorded must not look like a drift.
pub fn route_drift(lock: &Lock, current: &[String]) -> Option<String> {
    let recorded = lock
        .solve
        .as_ref()
        .map(|s| s.routes.as_slice())
        .unwrap_or(&[]);
    if recorded.is_empty() {
        return None;
    }
    let mut recorded: Vec<&str> = recorded.iter().map(String::as_str).collect();
    let mut current: Vec<&str> = current.iter().map(String::as_str).collect();
    recorded.sort_unstable();
    current.sort_unstable();
    match recorded == current {
        true => None,
        false => Some(format!(
            "lock was solved through {} but this install uses {} — the versions may be as of a different moment",
            recorded.join(", "),
            current.join(", ")
        )),
    }
}

/// The one entry point for "is this lock usable as it stands".
pub fn lock_state(inst: &Instance, lock: &Lock, request: &SolveRequest) -> LockState {
    if let Some(reason) = lock_unverifiable(inst, lock) {
        return LockState::Unverifiable(reason);
    }
    match lock_staleness(inst, lock, request) {
        None => LockState::Current,
        Some(reason) => LockState::Stale(reason),
    }
}

/// Declared requirements the lock cannot be checked against.
///
/// A local jar (or a pack index that omitted it) carries no version number, so a declared range
/// over it is unverifiable. Passing that silently would be the exact failure mode ADR 0002 calls
/// out: `Unknown` must never read as `Satisfied`.
pub fn lock_unverifiable(inst: &Instance, lock: &Lock) -> Option<String> {
    for (slug, requirement) in &inst.dependencies {
        let requirement = requirement.trim();
        if requirement.is_empty() || requirement == "*" {
            continue;
        }
        let wanted = crate::mc::source::canonical(slug);
        let entry = lock
            .mods
            .iter()
            .find(|m| m.declared && m.keys().contains(&wanted));
        // A missing entry is a staleness problem, which the staleness check reports.
        let Some(entry) = entry else { continue };
        if entry.version_number.trim().is_empty() {
            return Some(format!(
                "{slug} is locked to a version the lock cannot name, so the requirement {requirement} cannot be verified"
            ));
        }
    }
    None
}

/// Why the lock no longer matches the declaration, or `None` when it is current.
///
/// This is uv's `--check`: only the declaration and its constraints decide, so **a newly released
/// mod version does not make a lock stale**. Entirely offline, which is what lets it gate CI.
pub fn lock_staleness(inst: &Instance, lock: &Lock, request: &SolveRequest) -> Option<String> {
    if lock.minecraft.id != inst.instance.minecraft {
        return Some(format!(
            "lock targets minecraft {}, the instance declares {}",
            lock.minecraft.id, inst.instance.minecraft
        ));
    }
    if let Some(solve) = &lock.solve {
        if !solve.loader.is_empty() && solve.loader != inst.instance.loader {
            return Some(format!(
                "lock was solved for loader {}, the instance declares {}",
                solve.loader, inst.instance.loader
            ));
        }
        // The policy is only compared when the caller states one: `sync --locked` has no
        // prerelease flag and must not call a lock stale over a policy it never asked about.
        if let Some(prerelease) = request.prerelease {
            let wanted = prerelease_name(prerelease);
            if !solve.prerelease.is_empty() && solve.prerelease != wanted {
                return Some(format!(
                    "lock was solved with --prerelease {}, not {wanted}",
                    solve.prerelease
                ));
            }
        }
        if let Some(cutoff) = &request.exclude_newer
            && solve.exclude_newer.as_deref() != Some(cutoff.as_str())
        {
            return Some(format!(
                "lock was solved with --exclude-newer {}, not {cutoff}",
                solve.exclude_newer.as_deref().unwrap_or("none")
            ));
        }
    }

    for (slug, requirement) in &inst.dependencies {
        let wanted = crate::mc::source::canonical(slug);
        let Some(entry) = lock
            .mods
            .iter()
            .find(|m| m.declared && m.keys().contains(&wanted))
        else {
            return Some(format!("{slug} is declared in mcv.toml but not locked"));
        };
        let requirement = requirement.trim();
        if !entry.version_number.is_empty()
            && !requirement.is_empty()
            && requirement != "*"
            && !crate::mc::modrinth::range_matches(&entry.version_number, requirement)
        {
            return Some(format!(
                "{slug} {} no longer satisfies the declared requirement {requirement}",
                entry.version_number
            ));
        }
    }

    // Both sides are compared in one spelling: a declaration written `mr:sodium` and an entry whose
    // key is a CurseForge one must not be mistaken for each other just because one is unprefixed,
    // and a declaration written as a project id must still find its entry.
    let declared: std::collections::HashSet<String> = inst
        .dependencies
        .keys()
        .map(|key| crate::mc::source::canonical(key))
        .collect();
    if let Some(extra) = lock
        .mods
        .iter()
        .find(|m| m.declared && !m.keys().iter().any(|k| declared.contains(k)))
    {
        return Some(format!(
            "{} is locked as declared but is no longer in mcv.toml",
            extra.slug
        ));
    }
    None
}

fn prerelease_name(prerelease: Prerelease) -> &'static str {
    match prerelease {
        Prerelease::IfNecessary => "if-necessary",
        Prerelease::Allow => "allow",
        Prerelease::Disallow => "disallow",
    }
}

/// The declaration change to apply, or `None` when `mcv.toml` already says this.
///
/// Changing the target clears `loader_version`: the pinned loader version belongs to the old
/// Minecraft version, and the command re-pins it for the new one.
pub fn declaration_delta(inst: &Instance, target: &Target) -> Option<Instance> {
    let unchanged = inst.instance.minecraft == target.minecraft
        && inst.instance.loader == target.loader
        && inst.instance.loader_version.is_none();
    if unchanged {
        return None;
    }
    let mut updated = inst.clone();
    updated.instance.minecraft = target.minecraft.clone();
    updated.instance.loader = target.loader.clone();
    updated.instance.loader_version = None;
    Some(updated)
}

/// Client-only mods a server instance will never install.
///
/// Side is a marker in the lock, not a solve constraint (ADR 0002): the lock stays universal and
/// the instance filters at sync time. The finding is still a warning, never a blocker.
fn side_findings(mods: &[LockedMod], side: SideFilter) -> Vec<Diagnostic> {
    if side != SideFilter::ServerOnly {
        return Vec::new();
    }
    mods.iter()
        .filter(|m| m.side == "client")
        .map(|m| {
            let parents: Vec<String> = mods
                .iter()
                .filter(|p| p.slug != m.slug && p.dependencies.iter().any(|d| d == &m.slug))
                .map(|p| p.slug.clone())
                .collect();
            Diagnostic {
                severity: Severity::Warning,
                kind: if m.declared {
                    DiagnosticKind::ClientOnlyOnServer
                } else {
                    DiagnosticKind::ClientOnlyDependency
                },
                project: m.slug.clone(),
                required_by: parents,
                message: format!(
                    "{} is client-only and will not be installed in a server instance",
                    m.slug
                ),
                fix: Some("expected: a dedicated server does not need it".to_string()),
            }
        })
        .collect()
}

fn render(
    mods: &[LockedMod],
    current: &Lock,
    changes: &[Change],
    diagnostics: &[Diagnostic],
    target: &Target,
    complete: bool,
    blockers: usize,
) -> Vec<ReportLine> {
    let mut out = vec![ReportLine {
        level: Level::Info,
        text: format!(
            "resolve minecraft {} ({}) -> {} mods",
            target.minecraft,
            target.loader,
            mods.len()
        ),
    }];

    out.extend(changes.iter().map(|c| change_line(c, current, mods)));

    let chains: Vec<&Diagnostic> = diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Blocker)
        .collect();
    for diag in chains.iter().take(MAX_CHAINS) {
        out.push(ReportLine {
            level: Level::Error,
            text: format!("\u{00d7} {}", derivation(diag)),
        });
        if let Some(fix) = &diag.fix {
            out.push(ReportLine {
                level: Level::Info,
                text: format!("    fix: {fix}"),
            });
        }
    }
    if chains.len() > MAX_CHAINS {
        out.push(ReportLine {
            level: Level::Error,
            text: format!("\u{00d7} … and {} more blockers", chains.len() - MAX_CHAINS),
        });
    }

    for diag in diagnostics
        .iter()
        .filter(|d| d.severity == Severity::Warning)
    {
        out.push(ReportLine {
            level: Level::Warning,
            text: diag.message.clone(),
        });
    }

    // Notes explain a choice (a version skipped to avoid a conflict), so they belong in the report.
    for diag in diagnostics.iter().filter(|d| d.severity == Severity::Note) {
        out.push(ReportLine {
            level: Level::Info,
            text: diag.message.clone(),
        });
    }

    if complete {
        out.push(ReportLine {
            level: Level::Info,
            text: "resolved".to_string(),
        });
    } else {
        out.push(ReportLine {
            level: Level::Error,
            text: format!(
                "{blockers} blocker(s): nothing was written (use --force to apply the resolvable subset)"
            ),
        });
    }
    out
}

/// One change, with version numbers where we can name them (ids are the fallback).
fn change_line(change: &Change, current: &Lock, mods: &[LockedMod]) -> ReportLine {
    match change {
        Change::Added(slug) => ReportLine {
            level: Level::Info,
            text: format!("  + {slug} {}", version_label(mods, slug, "")),
        },
        Change::Kept(slug) => ReportLine {
            level: Level::Info,
            text: format!("  = {slug}"),
        },
        Change::Upgraded { project, from, to } => ReportLine {
            level: Level::Info,
            text: format!(
                "  ~ {project} {} -> {}",
                version_label(&current.mods, project, from),
                version_label(mods, project, to)
            ),
        },
        Change::Downgraded { project, from, to } => ReportLine {
            level: Level::Warning,
            text: format!(
                "  ~ {project} {} -> {} (downgrade)",
                version_label(&current.mods, project, from),
                version_label(mods, project, to)
            ),
        },
        Change::Dropped(slug) => ReportLine {
            level: Level::Error,
            text: format!("  - {slug}"),
        },
    }
}

/// The human name of a version, falling back to its id.
///
/// An empty `version_id` means "the only entry for this project", e.g. an `Added` change.
fn version_label(mods: &[LockedMod], slug: &str, version_id: &str) -> String {
    let found = mods
        .iter()
        .find(|m| m.slug == slug && (version_id.is_empty() || m.version_id == version_id));
    match found {
        Some(m) if !m.version_number.is_empty() => m.version_number.clone(),
        Some(m) => m.version_id.clone(),
        None => version_id.to_string(),
    }
}

/// uv-style derivation: say what pulled the failure in, so the user knows what to remove.
///
/// `"Because the instance declares pack-mod, and pack-mod requires library, and library requires
/// core-lib, and core-lib is required but has no version for minecraft 1.21.5 with loader fabric,
/// the instance cannot be resolved."`
fn derivation(diag: &Diagnostic) -> String {
    let mut steps: Vec<String> = Vec::new();
    match diag.required_by.split_first() {
        None => steps.push(format!("the instance declares {}", diag.project)),
        Some((root, rest)) => {
            steps.push(format!("the instance declares {root}"));
            let mut parent = root.clone();
            for name in rest {
                steps.push(format!("{parent} requires {name}"));
                parent = name.clone();
            }
            // A finding about the declaring project itself (a negative edge) must not read as a
            // self-dependency: its message already names what it conflicts with.
            if parent != diag.project {
                steps.push(format!("{parent} requires {}", diag.project));
            }
        }
    }
    steps.push(diag.message.clone());
    format!(
        "Because {}, the instance cannot be resolved.",
        steps.join(", and ")
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::lock::{LockedMod, MinecraftLock};

    fn target() -> Target {
        Target {
            minecraft: "1.21.5".to_string(),
            loader: "fabric".to_string(),
            prerelease: Prerelease::IfNecessary,
            exclude_newer: None,
            upgrade: crate::mc::resolve::Upgrade::None,
            with_dependencies: true,
        }
    }

    fn locked(
        slug: &str,
        version_id: &str,
        version_number: &str,
        side: &str,
        deps: &[&str],
    ) -> LockedMod {
        LockedMod {
            slug: slug.to_string(),
            project_id: format!("{slug}-proj"),
            version_id: version_id.to_string(),
            version_number: version_number.to_string(),
            name: slug.to_string(),
            filename: format!("{slug}.jar"),
            sha1: format!("{slug}-sha1"),
            url: format!("https://example.com/{slug}.jar"),
            fallback_urls: Vec::new(),
            size: 1,
            path: "mods".to_string(),
            declared: true,
            dependencies: deps.iter().map(|s| s.to_string()).collect(),
            side: side.to_string(),
            client_env: None,
            server_env: None,
        }
    }

    fn empty_lock() -> Lock {
        Lock {
            version: 1,
            minecraft: MinecraftLock {
                id: "1.21.1".to_string(),
                sha1: "old".to_string(),
            },
            solve: None,
            superseded: Vec::new(),
            mods: Vec::new(),
        }
    }

    fn resolution(
        mods: Vec<LockedMod>,
        diagnostics: Vec<Diagnostic>,
        changes: Vec<Change>,
    ) -> Resolution {
        Resolution {
            mods,
            diagnostics,
            changes,
        }
    }

    fn blocker(kind: DiagnosticKind, project: &str, chain: &[&str], message: &str) -> Diagnostic {
        Diagnostic {
            severity: Severity::Blocker,
            kind,
            project: project.to_string(),
            required_by: chain.iter().map(|s| s.to_string()).collect(),
            message: message.to_string(),
            fix: Some("remove it".to_string()),
        }
    }

    #[test]
    fn declaration_is_unchanged_when_the_target_already_matches() {
        let inst = Instance::new(
            "test".to_string(),
            "1.21.5".to_string(),
            "fabric".to_string(),
        );

        assert!(declaration_delta(&inst, &target()).is_none());
    }

    #[test]
    fn pinning_a_new_target_clears_the_loader_version() {
        let mut inst = Instance::new(
            "test".to_string(),
            "1.21.1".to_string(),
            "fabric".to_string(),
        );
        inst.instance.loader_version = Some("0.16.9".to_string());

        let updated = declaration_delta(&inst, &target()).expect("the target changed");
        assert_eq!(updated.instance.minecraft, "1.21.5");
        assert!(
            updated.instance.loader_version.is_none(),
            "a loader version pinned for 1.21.1 must not survive"
        );
    }

    #[test]
    fn the_solve_section_records_the_policy_and_source() {
        let plan = TargetPlan::new(
            &empty_lock(),
            resolution(Vec::new(), Vec::new(), Vec::new()),
            &target(),
            SideFilter::All,
        );

        assert_eq!(plan.solve.prerelease, "if-necessary");
        assert!(
            plan.solve.routes.is_empty(),
            "routes belong to the installation, so the command layer records them when it writes"
        );
    }

    #[test]
    fn route_drift_is_reported_but_never_as_staleness() {
        let mut lock = Lock::new("1.21.5", "sha");
        let mirror = crate::mc::source::route_specs(crate::mc::source::Route::Mirror);
        let official = crate::mc::source::route_specs(crate::mc::source::Route::Official);

        // Nothing recorded: unknown, not equal — a lock from before routes were recorded must not
        // look like it drifted.
        assert_eq!(route_drift(&lock, &mirror), None);

        lock.solve = Some(SolveLock {
            routes: mirror.clone(),
            ..Default::default()
        });
        assert_eq!(
            route_drift(&lock, &mirror),
            None,
            "same route, nothing to say"
        );
        let drift = route_drift(&lock, &official).expect("a different route is worth saying");
        assert!(drift.contains("curseforge:mirror"), "{drift}");
        assert!(drift.contains("curseforge:official"), "{drift}");
        assert!(
            drift.contains("as of a different moment"),
            "it is a freshness caveat, not a broken lock: {drift}"
        );
    }

    #[test]
    fn client_only_mod_is_warned_about_in_a_server_instance() {
        let mods = vec![locked("sodium", "sodium-0.6", "0.6", "client", &[])];

        let plan = TargetPlan::new(
            &empty_lock(),
            resolution(mods, Vec::new(), Vec::new()),
            &target(),
            SideFilter::ServerOnly,
        );

        let diag = plan
            .diagnostics
            .iter()
            .find(|d| d.kind == DiagnosticKind::ClientOnlyOnServer)
            .expect("declared client-only mod on a server");
        assert_eq!(diag.severity, Severity::Warning);
        assert!(
            plan.complete,
            "expected filtering is not a failure: {:?}",
            plan.diagnostics
        );
    }

    #[test]
    fn client_only_dependency_names_who_requires_it() {
        let mods = vec![
            locked("server-mod", "v1", "1.0", "both", &["client-shader-helper"]),
            {
                let mut dep = locked("client-shader-helper", "v1", "1.0", "client", &[]);
                dep.declared = false;
                dep
            },
        ];

        let plan = TargetPlan::new(
            &empty_lock(),
            resolution(mods, Vec::new(), Vec::new()),
            &target(),
            SideFilter::ServerOnly,
        );

        let diag = plan
            .diagnostics
            .iter()
            .find(|d| d.kind == DiagnosticKind::ClientOnlyDependency)
            .expect("a server mod requiring a client-only dependency");
        assert_eq!(diag.required_by, vec!["server-mod".to_string()]);
        assert_eq!(diag.severity, Severity::Warning);
    }

    #[test]
    fn superseded_entries_names_what_the_new_lock_no_longer_owns() {
        let mut previous = empty_lock();
        previous
            .mods
            .push(locked("sodium", "sodium-v1", "0.6", "client", &[]));
        previous
            .mods
            .push(locked("kept", "kept-v1", "1.0", "both", &[]));
        previous.superseded = vec!["mods/old-pending.jar".to_string()];

        let kept = locked("kept", "kept-v1", "1.0", "both", &[]);
        let superseded = superseded_entries(&previous, std::slice::from_ref(&kept));

        assert!(
            superseded.contains(&"mods/sodium.jar".to_string()),
            "{superseded:?}"
        );
        assert!(
            superseded.contains(&"mods/old-pending.jar".to_string()),
            "an earlier pending deletion must survive: {superseded:?}"
        );
        assert!(
            !superseded.contains(&"mods/kept.jar".to_string()),
            "a file the new lock still owns is not superseded: {superseded:?}"
        );
    }

    #[test]
    fn a_finding_about_the_declaring_project_does_not_read_as_a_self_dependency() {
        // A negative edge is reported against the project that declares it, with itself as the last
        // step of the chain: "sodium requires sodium" would be nonsense.
        let diag = Diagnostic {
            severity: Severity::Blocker,
            kind: DiagnosticKind::Incompatible,
            project: "sodium".to_string(),
            required_by: vec!["sodium".to_string()],
            message: "sodium declares incompatibility with iris, and both are selected".to_string(),
            fix: None,
        };

        let sentence = derivation(&diag);

        assert!(!sentence.contains("sodium requires sodium"), "{sentence}");
        assert!(
            sentence.contains("the instance declares sodium"),
            "{sentence}"
        );
        assert!(sentence.contains("incompatibility with iris"), "{sentence}");
    }

    #[test]
    fn a_blocker_renders_a_derivation_chain_and_refuses_to_write() {
        let diag = blocker(
            DiagnosticKind::MissingRequiredDependency,
            "core-lib",
            &["pack-mod", "library"],
            "core-lib is required but has no version for minecraft 1.21.5 with loader fabric",
        );

        let plan = TargetPlan::new(
            &empty_lock(),
            resolution(Vec::new(), vec![diag], Vec::new()),
            &target(),
            SideFilter::All,
        );

        assert!(!plan.complete);
        let text = plan
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            text.contains("Because the instance declares pack-mod"),
            "{text}"
        );
        assert!(text.contains("pack-mod requires library"), "{text}");
        assert!(text.contains("library requires core-lib"), "{text}");
        assert!(text.contains("nothing was written"), "{text}");
        assert!(text.contains("fix: remove it"), "{text}");
    }

    #[test]
    fn change_lines_name_old_and_new_versions() {
        let current = Lock {
            version: 1,
            minecraft: MinecraftLock {
                id: "1.21.1".to_string(),
                sha1: "old".to_string(),
            },
            solve: None,
            superseded: Vec::new(),
            mods: vec![locked("beta-mod", "beta-mod-v1", "1.0", "both", &[])],
        };
        let mods = vec![locked("beta-mod", "beta-mod-v2", "2.0", "both", &[])];

        let plan = TargetPlan::new(
            &current,
            resolution(
                mods,
                Vec::new(),
                vec![Change::Upgraded {
                    project: "beta-mod".to_string(),
                    from: "beta-mod-v1".to_string(),
                    to: "beta-mod-v2".to_string(),
                }],
            ),
            &target(),
            SideFilter::All,
        );

        let text = plan
            .lines
            .iter()
            .map(|l| l.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("~ beta-mod 1.0 -> 2.0"), "{text}");
    }

    fn inst_with(deps: &[(&str, &str)]) -> Instance {
        let mut inst = Instance::new(
            "test".to_string(),
            "1.21.5".to_string(),
            "fabric".to_string(),
        );
        for (slug, requirement) in deps {
            inst.dependencies
                .insert(slug.to_string(), requirement.to_string());
        }
        inst
    }

    fn current_lock() -> Lock {
        let mut lock = empty_lock();
        lock.minecraft.id = "1.21.5".to_string();
        lock.solve = Some(SolveLock {
            loader: "fabric".to_string(),
            prerelease: "if-necessary".to_string(),
            routes: Vec::new(),
            exclude_newer: None,
        });
        lock.mods
            .push(locked("sodium", "sodium-v1", "0.6", "client", &[]));
        lock
    }

    /// The default policy `mcv lock --check` uses.
    fn stale(inst: &Instance, lock: &Lock) -> Option<String> {
        lock_staleness(
            inst,
            lock,
            &SolveRequest {
                prerelease: Some(Prerelease::IfNecessary),
                exclude_newer: None,
            },
        )
    }

    #[test]
    fn lock_is_current_when_the_declaration_matches() {
        let inst = inst_with(&[("sodium", "*")]);

        assert_eq!(stale(&inst, &current_lock()), None);
    }

    #[test]
    fn a_declaration_may_name_a_project_by_its_id() {
        // `AANobbMI = "*"` is a documented Modrinth spelling, and the index resolves it. Reading the
        // entry only by slug made --check call a lock stale immediately after writing it.
        let inst = inst_with(&[("AANobbMI", "*")]);
        let mut lock = current_lock();
        lock.mods[0].project_id = "AANobbMI".to_string();
        assert_eq!(stale(&inst, &lock), None);

        // The same in the other direction: an entry whose slug the declaration never used, but
        // whose project id it did.
        lock.mods[0].slug = "unnamed-in-lock".to_string();
        assert_eq!(stale(&inst, &lock), None);
    }

    #[test]
    fn a_declaration_for_another_registry_is_not_satisfied_by_this_entry() {
        // A CurseForge `jei` and a Modrinth `jei` are different projects, and the bare key is the
        // default registry's: one must never answer for the other.
        let inst = inst_with(&[("cf:jei", "*")]);
        let mut lock = current_lock();
        lock.mods[0].slug = "jei".to_string();
        lock.mods[0].project_id = "mrjei".to_string();

        assert!(
            stale(&inst, &lock).is_some(),
            "a Modrinth jei cannot satisfy a CurseForge declaration"
        );
    }

    #[test]
    fn lock_is_stale_when_the_target_changed() {
        let inst = inst_with(&[("sodium", "*")]);
        let mut lock = current_lock();
        lock.minecraft.id = "1.21.1".to_string();

        let reason = stale(&inst, &lock).unwrap();
        assert!(reason.contains("1.21.1"), "{reason}");
        assert!(reason.contains("1.21.5"), "{reason}");
    }

    #[test]
    fn lock_is_stale_when_a_declared_mod_is_not_locked() {
        let inst = inst_with(&[("sodium", "*"), ("lithium", "*")]);

        let reason = stale(&inst, &current_lock()).unwrap();
        assert!(reason.contains("lithium"), "{reason}");
    }

    #[test]
    fn lock_is_stale_when_the_locked_version_leaves_the_declared_range() {
        let inst = inst_with(&[("sodium", "0.5")]);

        let reason = stale(&inst, &current_lock()).unwrap();
        assert!(reason.contains("0.6"), "{reason}");
        assert!(reason.contains("0.5"), "{reason}");
    }

    #[test]
    fn lock_is_stale_when_a_locked_declaration_disappeared() {
        let inst = inst_with(&[]);

        let reason = stale(&inst, &current_lock()).unwrap();
        assert!(reason.contains("sodium"), "{reason}");
    }

    #[test]
    fn lock_is_stale_when_the_prerelease_policy_changed() {
        let inst = inst_with(&[("sodium", "*")]);

        let reason = lock_staleness(
            &inst,
            &current_lock(),
            &SolveRequest {
                prerelease: Some(Prerelease::Disallow),
                exclude_newer: None,
            },
        )
        .unwrap();
        assert!(reason.contains("if-necessary"), "{reason}");
    }

    #[test]
    fn lock_is_stale_when_the_date_cutoff_changed() {
        let inst = inst_with(&[("sodium", "*")]);
        let mut lock = current_lock();
        if let Some(solve) = &mut lock.solve {
            solve.exclude_newer = Some("2026-02-01".to_string());
        }

        // No cutoff requested: the caller has no opinion, so nothing is judged.
        assert_eq!(
            lock_staleness(
                &inst,
                &lock,
                &SolveRequest {
                    prerelease: Some(Prerelease::IfNecessary),
                    exclude_newer: None,
                }
            ),
            None
        );

        // A different cutoff is a different solve input.
        let reason = lock_staleness(
            &inst,
            &lock,
            &SolveRequest {
                prerelease: Some(Prerelease::IfNecessary),
                exclude_newer: Some("2026-03-01".to_string()),
            },
        )
        .unwrap();
        assert!(reason.contains("2026-02-01"), "{reason}");
    }

    #[test]
    fn a_requirement_over_an_unnamed_version_is_unverifiable_not_current() {
        let inst = inst_with(&[("local-jar-mod", "0.5")]);
        let mut lock = current_lock();
        lock.mods = vec![{
            let mut entry = locked("local-jar-mod", "local-v1", "", "both", &[]);
            entry.declared = true;
            entry
        }];

        let state = lock_state(
            &inst,
            &lock,
            &SolveRequest {
                prerelease: Some(Prerelease::IfNecessary),
                exclude_newer: None,
            },
        );

        match state {
            LockState::Unverifiable(reason) => assert!(reason.contains("0.5"), "{reason}"),
            other => panic!("expected unverifiable, got {other:?}"),
        }
    }

    #[test]
    fn a_wildcard_requirement_over_a_local_jar_needs_no_version_number() {
        let inst = inst_with(&[("local-jar-mod", "*")]);
        let mut lock = current_lock();
        lock.mods = vec![{
            let mut entry = locked("local-jar-mod", "local-v1", "", "both", &[]);
            entry.declared = true;
            entry
        }];

        assert_eq!(
            lock_state(
                &inst,
                &lock,
                &SolveRequest {
                    prerelease: Some(Prerelease::IfNecessary),
                    exclude_newer: None,
                }
            ),
            LockState::Current
        );
    }

    #[test]
    fn lock_state_maps_a_moved_target_to_stale() {
        let inst = inst_with(&[("sodium", "*")]);
        let mut lock = current_lock();
        lock.minecraft.id = "1.21.1".to_string();

        assert!(matches!(
            lock_state(&inst, &lock, &SolveRequest::default()),
            LockState::Stale(_)
        ));
    }

    #[test]
    fn a_caller_without_a_policy_does_not_judge_the_recorded_one() {
        // `mcv sync --locked` has no --prerelease flag; a lock solved with `allow` is not stale
        // just because the default is `if-necessary`.
        let inst = inst_with(&[("sodium", "*")]);
        let mut lock = current_lock();
        lock.solve = Some(SolveLock {
            loader: "fabric".to_string(),
            prerelease: "allow".to_string(),
            routes: Vec::new(),
            exclude_newer: None,
        });

        assert_eq!(lock_staleness(&inst, &lock, &SolveRequest::default()), None);
    }
}

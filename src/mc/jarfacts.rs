//! Facts read out of mod jars — the bytes, as opposed to what a platform says about them.
//!
//! These are the constraints registries cannot give us: real version ranges, and dependency edges
//! that were never declared on Modrinth. They are only available for jars we actually have (a
//! candidate version is not downloaded yet when the resolver picks it), which is why they feed the
//! diagnostics of `mcv doctor` rather than candidate selection.
//!
//! Facts are immutable per SHA-1, so they are cached under `~/.mcv/jarfacts/<sha1>.json`.

use std::io::Read;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::paths;
use crate::mc::modsync::SideFilter;
use crate::mc::resolve::{Environment, Severity, Truth};

/// Which loader a metadata file belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Loader {
    Fabric,
    Quilt,
    Forge,
    NeoForge,
}

impl Loader {
    /// The `mcv.toml` loader name this corresponds to.
    pub fn name(self) -> &'static str {
        match self {
            Loader::Fabric => "fabric",
            Loader::Quilt => "quilt",
            Loader::Forge => "forge",
            Loader::NeoForge => "neoforge",
        }
    }

    /// Two loaders that can run the same jar: Quilt runs Fabric mods.
    pub fn accepts(self, target: &str) -> bool {
        match target {
            "fabric" => matches!(self, Loader::Fabric | Loader::Quilt),
            "quilt" => matches!(self, Loader::Quilt | Loader::Fabric),
            "forge" => matches!(self, Loader::Forge),
            "neoforge" => matches!(self, Loader::NeoForge | Loader::Forge),
            _ => false,
        }
    }
}

/// Which grammar a range is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dialect {
    /// fabric-loader's version predicates (`>=1.20 <1.21`, `~1.20.1`, `1.20.x`).
    Fabric,
    /// Maven version ranges (`[1.0,2.0)`, `(,1.0]`).
    Maven,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DepKind {
    Required,
    Optional,
    Breaks,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Dep {
    pub id: String,
    pub kind: DepKind,
    /// `None` means "any version" (`*`).
    pub range: Option<String>,
    pub dialect: Dialect,
    /// A dependency that only applies on one side (Forge `side`).
    pub side: Option<Environment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModEntry {
    pub id: String,
    /// `None` when the jar ships an unprocessed `${version}` placeholder.
    pub version: Option<String>,
    /// Extra ids this jar satisfies (Fabric `provides`).
    pub provides: Vec<String>,
    pub deps: Vec<Dep>,
    pub environment: Environment,
    pub loader: Loader,
    /// True when this entry came from a jar bundled inside another jar.
    ///
    /// Bundled modules are how Fabric distributes API modules: sodium embeds the ones it uses, as
    /// does Fabric API itself, and the loader picks one at runtime. Two *bundled* copies of an id
    /// are therefore normal, while two top-level mods claiming one id is a real conflict.
    #[serde(default)]
    pub bundled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JarFacts {
    /// Bumped when the reader learns to see more; a cache entry from an older reader is stale even
    /// though the jar's SHA-1 still matches.
    #[serde(default)]
    pub format: u32,
    /// Empty when the jar carries no metadata we understand (a resource pack, a library, …).
    pub mods: Vec<ModEntry>,
}

/// Version of the facts this build produces. Bump it whenever [`read`] starts reporting more — a
/// cache entry that predates a parser change is stale even though the SHA-1 still matches.
pub const FACTS_FORMAT: u32 = 3;

impl Default for JarFacts {
    fn default() -> Self {
        JarFacts {
            format: FACTS_FORMAT,
            mods: Vec::new(),
        }
    }
}

impl JarFacts {
    pub fn loaders(&self) -> Vec<Loader> {
        let mut out: Vec<Loader> = Vec::new();
        for m in &self.mods {
            if !out.contains(&m.loader) {
                out.push(m.loader);
            }
        }
        out
    }

    /// Every id this jar answers to: the mod ids it declares plus what it provides.
    pub fn ids(&self) -> Vec<&str> {
        let mut out: Vec<&str> = Vec::new();
        for m in &self.mods {
            out.push(&m.id);
            out.extend(m.provides.iter().map(String::as_str));
        }
        out
    }

    fn version_of(&self, id: &str) -> Option<&str> {
        self.provider(id).and_then(|m| m.version.as_deref())
    }

    /// The mod that declares `id` or provides it.
    fn provider(&self, id: &str) -> Option<&ModEntry> {
        self.mods
            .iter()
            .find(|m| m.id == id || m.provides.iter().any(|p| p == id))
    }
}

// ------------------------------------------------------------------------------------------
// Reading
// ------------------------------------------------------------------------------------------

/// Read the metadata of an already-downloaded jar, including the jars it bundles.
///
/// Bundling is the norm, not the exception: Fabric API ships its ~40 modules as nested jars under
/// `META-INF/jars/`, and every one of them is a mod providing an id other mods depend on. Reading
/// only the top level made those dependencies look missing.
pub fn read(path: &Path) -> Result<JarFacts> {
    let bytes = std::fs::read(path).with_context(|| format!("failed to open {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(std::io::Cursor::new(bytes))
        .with_context(|| format!("{} is not a readable jar", path.display()))?;
    let mut facts = JarFacts::default();
    read_archive(&mut archive, &mut facts, 0)?;
    Ok(facts)
}

/// How deep to follow nested jars: bundles inside bundles exist, zip bombs do not get to decide.
const MAX_NESTED_DEPTH: u32 = 2;
const MAX_METADATA_SIZE: u64 = 4 * 1024 * 1024;
const MAX_NESTED_JAR_SIZE: u64 = 32 * 1024 * 1024;

fn read_archive<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    facts: &mut JarFacts,
    depth: u32,
) -> Result<()> {
    let before = facts.mods.len();
    // A multi-loader jar can carry several metadata files; read all of them.
    if let Some(text) = read_entry(zip, "fabric.mod.json")? {
        facts.mods.extend(parse_fabric(&text, Loader::Fabric)?);
    }
    if let Some(text) = read_entry(zip, "quilt.mod.json")? {
        facts.mods.extend(parse_quilt(&text)?);
    }
    if let Some(text) = read_entry(zip, "META-INF/neoforge.mods.toml")? {
        facts
            .mods
            .extend(parse_mods_toml(&text, Loader::NeoForge)?);
    }
    if let Some(text) = read_entry(zip, "META-INF/mods.toml")? {
        facts.mods.extend(parse_mods_toml(&text, Loader::Forge)?);
    }
    if depth > 0 {
        for entry in &mut facts.mods[before..] {
            entry.bundled = true;
        }
    }

    if depth >= MAX_NESTED_DEPTH {
        return Ok(());
    }
    // Names first: reading an entry borrows the archive mutably.
    let nested: Vec<String> = (0..zip.len())
        .filter_map(|i| zip.by_index(i).ok().map(|entry| entry.name().to_string()))
        .filter(|name| is_nested_jar(name))
        .collect();
    for name in nested {
        let Some(bytes) = read_entry_bytes(zip, &name, MAX_NESTED_JAR_SIZE)? else {
            continue;
        };
        if let Ok(mut inner) = zip::ZipArchive::new(std::io::Cursor::new(bytes)) {
            // A nested jar that is not a mod (a plain library) simply contributes nothing.
            let _ = read_archive(&mut inner, facts, depth + 1);
        }
    }
    Ok(())
}

fn is_nested_jar(name: &str) -> bool {
    let dir = name.starts_with("META-INF/jars/") || name.starts_with("META-INF/jarjar/");
    dir && name.ends_with(".jar")
}

/// Facts for a jar by its SHA-1, cached because the bytes never change under a hash.
///
/// `jar` is where the file lives; a missing file is not an error (the lock may describe something
/// that has not been downloaded yet).
pub fn read_cached(sha1: &str, jar: &Path) -> Result<JarFacts> {
    if let Some(cached) = cache_load(sha1) {
        return Ok(cached);
    }
    let facts = read(jar)?;
    cache_store(sha1, &facts)?;
    Ok(facts)
}

fn default_facts_dir() -> PathBuf {
    paths::mcv_home().join("jarfacts")
}

fn cache_load(sha1: &str) -> Option<JarFacts> {
    cache_load_in(&default_facts_dir(), sha1)
}

fn cache_store(sha1: &str, facts: &JarFacts) -> Result<()> {
    cache_store_in(&default_facts_dir(), sha1, facts)
}

fn cache_load_in(dir: &Path, sha1: &str) -> Option<JarFacts> {
    if sha1.trim().is_empty() {
        return None;
    }
    let text = std::fs::read_to_string(cache_path_in(dir, sha1)).ok()?;
    let facts: JarFacts = serde_json::from_str(&text).ok()?;
    // Facts written by an older reader are not facts about this reader's questions.
    (facts.format == FACTS_FORMAT).then_some(facts)
}

fn cache_store_in(dir: &Path, sha1: &str, facts: &JarFacts) -> Result<()> {
    if sha1.trim().is_empty() {
        return Ok(());
    }
    std::fs::create_dir_all(dir)?;
    std::fs::write(cache_path_in(dir, sha1), serde_json::to_string(facts)?)?;
    Ok(())
}

fn cache_path_in(dir: &Path, sha1: &str) -> PathBuf {
    let name = crate::util::safe_file_name(sha1).unwrap_or_else(|| "unknown".to_string());
    dir.join(format!("{name}.json"))
}

fn read_entry<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
) -> Result<Option<String>> {
    let Some(bytes) = read_entry_bytes(zip, name, MAX_METADATA_SIZE)? else {
        return Ok(None);
    };
    let text = String::from_utf8(bytes).with_context(|| format!("{name} is not valid UTF-8"))?;
    Ok(Some(text))
}

fn read_entry_bytes<R: Read + std::io::Seek>(
    zip: &mut zip::ZipArchive<R>,
    name: &str,
    cap: u64,
) -> Result<Option<Vec<u8>>> {
    let mut entry = match zip.by_name(name) {
        Ok(entry) => entry,
        Err(zip::result::ZipError::FileNotFound) => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("failed to read {name} from the jar")),
    };
    // Metadata and bundled mods are small; anything huge is a malformed jar, not a mod.
    if entry.size() > cap {
        bail!("{name} is suspiciously large ({} bytes)", entry.size());
    }
    let mut bytes = Vec::new();
    entry
        .read_to_end(&mut bytes)
        .with_context(|| format!("failed to read {name} from the jar"))?;
    Ok(Some(bytes))
}

// ------------------------------------------------------------------------------------------
// fabric.mod.json / quilt.mod.json / mods.toml
// ------------------------------------------------------------------------------------------

fn parse_fabric(text: &str, loader: Loader) -> Result<Vec<ModEntry>> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("fabric.mod.json is not valid JSON")?;
    let Some(id) = value["id"].as_str() else {
        return Ok(Vec::new());
    };
    let mut deps = Vec::new();
    for (table, kind) in [
        ("depends", DepKind::Required),
        ("recommends", DepKind::Optional),
        ("suggests", DepKind::Optional),
        ("breaks", DepKind::Breaks),
        ("conflicts", DepKind::Breaks),
    ] {
        if let Some(map) = value[table].as_object() {
            for (dep_id, predicate) in map {
                deps.push(fabric_dep(dep_id, predicate.as_str(), kind));
            }
        }
    }
    Ok(vec![ModEntry {
        id: id.to_string(),
        version: mod_version(value["version"].as_str()),
        provides: string_array(&value["provides"]),
        deps,
        environment: fabric_environment(value["environment"].as_str()),
        loader,
        bundled: false,
    }])
}

fn fabric_dep(id: &str, predicate: Option<&str>, kind: DepKind) -> Dep {
    Dep {
        id: id.to_string(),
        kind,
        range: predicate
            .map(str::trim)
            .filter(|p| !p.is_empty() && *p != "*")
            .map(str::to_string),
        dialect: Dialect::Fabric,
        side: None,
    }
}

/// Quilt metadata keeps dependencies in an array of `{ id, versions }`.
fn parse_quilt(text: &str) -> Result<Vec<ModEntry>> {
    let value: serde_json::Value =
        serde_json::from_str(text).context("quilt.mod.json is not valid JSON")?;
    let ql = &value["quilt_loader"];
    let Some(id) = ql["id"].as_str() else {
        return Ok(Vec::new());
    };
    let mut deps = Vec::new();
    if let Some(list) = ql["depends"].as_array() {
        for entry in list {
            let Some(dep_id) = entry["id"].as_str() else {
                continue;
            };
            let versions = entry["versions"].as_str();
            if versions == Some("any") {
                continue;
            }
            deps.push(fabric_dep(dep_id, versions, DepKind::Required));
        }
    }
    if let Some(list) = ql["breaks"].as_array() {
        for entry in list {
            let Some(dep_id) = entry["id"].as_str() else {
                continue;
            };
            deps.push(fabric_dep(dep_id, entry["versions"].as_str(), DepKind::Breaks));
        }
    }
    Ok(vec![ModEntry {
        id: id.to_string(),
        version: mod_version(ql["version"].as_str()),
        provides: string_array(&ql["provides"]),
        deps,
        environment: Environment::Unknown,
        loader: Loader::Quilt,
        bundled: false,
    }])
}

/// Forge and NeoForge share the `mods.toml` shape: `[[mods]]` plus `[[dependencies.<modId>]]`.
fn parse_mods_toml(text: &str, loader: Loader) -> Result<Vec<ModEntry>> {
    let value: toml::Value = toml::from_str(text).context("mods.toml is not valid TOML")?;
    let mut out = Vec::new();
    let Some(mods) = value.get("mods").and_then(|m| m.as_array()) else {
        return Ok(out);
    };
    for entry in mods {
        let Some(id) = entry.get("modId").and_then(|v| v.as_str()) else {
            continue;
        };
        let mut deps = Vec::new();
        if let Some(table) = value.get("dependencies").and_then(|d| d.as_table())
            && let Some(list) = table.get(id).and_then(|d| d.as_array())
        {
            for dep in list {
                let Some(dep_id) = dep.get("modId").and_then(|v| v.as_str()) else {
                    continue;
                };
                let mandatory = dep
                    .get("mandatory")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let range = dep
                    .get("versionRange")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    // Maven's "soft" requirement matches anything.
                    .filter(|r| !r.is_empty() && *r != "*" && *r != "[0,)");
                deps.push(Dep {
                    id: dep_id.to_string(),
                    kind: if mandatory {
                        DepKind::Required
                    } else {
                        DepKind::Optional
                    },
                    range: range.map(str::to_string),
                    dialect: Dialect::Maven,
                    side: forge_side(dep.get("side").and_then(|v| v.as_str())),
                });
            }
        }
        out.push(ModEntry {
            id: id.to_string(),
            version: mod_version(entry.get("version").and_then(|v| v.as_str())),
            provides: Vec::new(),
            deps,
            environment: Environment::Unknown,
            loader,
            bundled: false,
        });
    }
    Ok(out)
}

/// Some jars ship the raw `${version}` placeholder instead of a version.
fn mod_version(version: Option<&str>) -> Option<String> {
    match version {
        Some(v) if !v.trim().is_empty() && !v.contains("${") => Some(v.to_string()),
        _ => None,
    }
}

fn string_array(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

fn fabric_environment(environment: Option<&str>) -> Environment {
    match environment {
        Some("client") => Environment::ClientOnly,
        Some("server") => Environment::ServerOnly,
        Some("*") => Environment::ClientAndServer,
        _ => Environment::Unknown,
    }
}

fn forge_side(side: Option<&str>) -> Option<Environment> {
    match side.map(str::to_ascii_uppercase).as_deref() {
        Some("CLIENT") => Some(Environment::ClientOnly),
        Some("SERVER") => Some(Environment::ServerOnly),
        _ => None,
    }
}

// ------------------------------------------------------------------------------------------
// Version ranges
// ------------------------------------------------------------------------------------------

/// Does `version` satisfy `range`, written in `dialect`?
///
/// Returns `Unknown` for grammars or versions this does not understand: a false "violated" would
/// be worse than an honest "cannot verify" (ADR 0002).
pub fn satisfies(dialect: Dialect, range: &str, version: &str) -> Truth {
    let range = range.trim();
    if range.is_empty() || range == "*" {
        return Truth::Satisfied;
    }
    match dialect {
        Dialect::Fabric => fabric_satisfies(range, version),
        Dialect::Maven => maven_satisfies(range, version),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct Version {
    parts: Vec<Part>,
    /// A pre-release sorts before the release it belongs to (`1.0-alpha < 1.0`).
    prerelease: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
enum Part {
    Number(u64),
    Text(String),
}

fn parse_version(text: &str) -> Version {
    let (core, rest) = match text.split_once('-') {
        Some((core, rest)) => (core, Some(rest)),
        None => (text, None),
    };
    let core = core.split('+').next().unwrap_or(core);
    let parts = core
        .split(['.', '_'])
        .map(|segment| match segment.parse::<u64>() {
            Ok(n) => Part::Number(n),
            Err(_) => Part::Text(segment.to_ascii_lowercase()),
        })
        .collect();
    Version {
        parts,
        prerelease: rest.is_some_and(|r| !r.is_empty()),
    }
}

fn semver_components(version: &str) -> Option<Vec<u64>> {
    let core = version.split('-').next()?.split('+').next()?;
    let mut out = Vec::new();
    for segment in core.split('.') {
        out.push(segment.parse::<u64>().ok()?);
    }
    Some(out)
}

/// fabric-loader's predicates: space-separated terms are ANDed, a bare version means equality,
/// `.x` wildcards expand to `^` / `~` bounds, and exclusive operators need a semantic version.
fn fabric_satisfies(range: &str, version: &str) -> Truth {
    let parsed = parse_version(version);
    let mut unknown = false;
    for term in range.split(' ').filter(|t| !t.trim().is_empty()) {
        match fabric_term(term.trim(), &parsed) {
            Truth::Violated => return Truth::Violated,
            Truth::Unknown => unknown = true,
            Truth::Satisfied => {}
        }
    }
    if unknown { Truth::Unknown } else { Truth::Satisfied }
}

fn fabric_term(term: &str, parsed: &Version) -> Truth {
    if term == "*" {
        return Truth::Satisfied;
    }
    // Longest operator first, so `>=` is not read as `>`; no operator at all means equality.
    let (op, rest) = [">=", "<=", ">", "<", "=", "^", "~"]
        .iter()
        .find_map(|op| term.strip_prefix(op).map(|rest| (*op, rest)))
        .unwrap_or(("", term));

    if rest.contains('x') || rest.contains('X') || rest.contains('*') {
        return fabric_wildcard(op, rest, parsed);
    }

    let Some(reference) = semver_components(rest) else {
        // Non-semver reference: fabric only accepts inclusive bounds, where it means equality.
        return match op {
            "" | "=" | ">=" | "<=" => Truth::from_bool(parsed == &parse_version(rest)),
            _ => Truth::Unknown,
        };
    };
    let cmp = compare_to(&parsed.parts, &reference, parsed.prerelease);
    match op {
        "" | "=" => match cmp {
            std::cmp::Ordering::Equal => Truth::Satisfied,
            _ => Truth::Violated,
        },
        ">=" => Truth::from_bool(cmp != std::cmp::Ordering::Less),
        "<=" => Truth::from_bool(cmp != std::cmp::Ordering::Greater),
        ">" => Truth::from_bool(cmp == std::cmp::Ordering::Greater),
        "<" => Truth::from_bool(cmp == std::cmp::Ordering::Less),
        // `^1.2.3` = same major, `~1.2.3` = same minor (fabric's SAME_TO_NEXT_MAJOR/MINOR).
        "^" => Truth::from_bool(
            cmp != std::cmp::Ordering::Less && target_bump(&parsed.parts, &reference, 0),
        ),
        "~" => Truth::from_bool(
            cmp != std::cmp::Ordering::Less && target_bump(&parsed.parts, &reference, 1),
        ),
        _ => Truth::Unknown,
    }
}

fn fabric_wildcard(op: &str, rest: &str, parsed: &Version) -> Truth {
    if !op.is_empty() && op != "=" {
        return Truth::Unknown;
    }
    let components: Vec<&str> = rest.split('.').collect();
    let fixed: Vec<u64> = components
        .iter()
        .take_while(|c| !c.eq_ignore_ascii_case("x") && **c != "*")
        .filter_map(|c| c.parse::<u64>().ok())
        .collect();
    if fixed.is_empty() {
        return Truth::Satisfied;
    }
    let Some(target) = semver_prefix(&parsed.parts, fixed.len()) else {
        return Truth::Unknown;
    };
    if target.iter().zip(&fixed).any(|(a, b)| a != b) {
        return Truth::Violated;
    }
    Truth::Satisfied
}

/// The first `n` numeric components of a parsed version, if they are all numeric.
fn semver_prefix(parts: &[Part], n: usize) -> Option<Vec<u64>> {
    if parts.len() < n {
        return None;
    }
    parts[..n]
        .iter()
        .map(|p| match p {
            Part::Number(n) => Some(*n),
            Part::Text(_) => None,
        })
        .collect()
}

fn compare_to(target: &[Part], reference: &[u64], prerelease: bool) -> std::cmp::Ordering {
    for (i, want) in reference.iter().enumerate() {
        let got = match target.get(i) {
            Some(Part::Number(n)) => *n,
            Some(Part::Text(_)) => return std::cmp::Ordering::Greater,
            None => 0,
        };
        match got.cmp(want) {
            std::cmp::Ordering::Equal => {}
            other => return other,
        }
    }
    // Every reference component matches; extra numeric components make it greater, and a
    // pre-release of the reference itself is less.
    let extra_numbers = target[reference.len()..]
        .iter()
        .any(|p| matches!(p, Part::Number(n) if *n > 0));
    if extra_numbers {
        return std::cmp::Ordering::Greater;
    }
    if prerelease {
        std::cmp::Ordering::Less
    } else {
        std::cmp::Ordering::Equal
    }
}

/// Is `target` still inside `reference`'s major (`^`) or minor (`~`) window?
fn target_bump(target: &[Part], reference: &[u64], index: usize) -> bool {
    let bound = match reference.get(index) {
        Some(n) => *n,
        None => return true,
    };
    match target.get(index) {
        Some(Part::Number(n)) => *n == bound,
        _ => false,
    }
}

/// Maven ranges: `[1.0,2.0)`, `(,1.0]`, `[1.0,)`, `[1.0]` (exact), a bare version (soft = any).
fn maven_satisfies(range: &str, version: &str) -> Truth {
    let parsed = parse_version(version);
    let mut unknown = false;
    for set in maven_sets(range) {
        match maven_set_satisfied(&set, &parsed) {
            Truth::Satisfied => return Truth::Satisfied,
            Truth::Unknown => unknown = true,
            Truth::Violated => {}
        }
    }
    if unknown { Truth::Unknown } else { Truth::Violated }
}

struct MavenSet {
    lower: Option<(String, bool)>,
    upper: Option<(String, bool)>,
    exact: bool,
    soft: bool,
}

fn maven_sets(range: &str) -> Vec<MavenSet> {
    let mut out = Vec::new();
    let mut rest = range.trim();
    if !(rest.starts_with('[') || rest.starts_with('(')) {
        // A soft requirement: Maven matches any version and treats this as a recommendation.
        out.push(MavenSet {
            lower: None,
            upper: None,
            exact: false,
            soft: true,
        });
        return out;
    }
    while let Some(start) = rest.find(['[', '(']) {
        let body = &rest[start + 1..];
        let Some(end) = body.find([']', ')']) else {
            break;
        };
        let inclusive_end = body.as_bytes()[end] == b']';
        let inner = &body[..end];
        let (lower, upper) = match inner.split_once(',') {
            Some((a, b)) => (a.trim(), Some(b.trim())),
            None => (inner.trim(), None),
        };
        out.push(MavenSet {
            lower: (!lower.is_empty()).then(|| (lower.to_string(), rest.as_bytes()[start] == b'[')),
            upper: match upper {
                Some(u) if !u.is_empty() => Some((u.to_string(), inclusive_end)),
                _ => None,
            },
            exact: upper.is_none() && !inner.contains(','),
            soft: false,
        });
        rest = &body[end + 1..];
    }
    if out.is_empty() {
        out.push(MavenSet {
            lower: None,
            upper: None,
            exact: false,
            soft: true,
        });
    }
    out
}

fn maven_set_satisfied(set: &MavenSet, parsed: &Version) -> Truth {
    if set.soft {
        return Truth::Satisfied;
    }
    if set.exact {
        let Some((value, _)) = &set.lower else {
            return Truth::Satisfied;
        };
        return Truth::from_bool(parsed == &parse_version(value));
    }
    let mut satisfied = true;
    if let Some((bound, inclusive)) = &set.lower {
        match parsed.cmp(&parse_version(bound)) {
            std::cmp::Ordering::Greater => {}
            std::cmp::Ordering::Equal if *inclusive => {}
            std::cmp::Ordering::Equal => satisfied = false,
            std::cmp::Ordering::Less => satisfied = false,
        }
    }
    if satisfied
        && let Some((bound, inclusive)) = &set.upper
    {
        match parsed.cmp(&parse_version(bound)) {
            std::cmp::Ordering::Less => {}
            std::cmp::Ordering::Equal if *inclusive => {}
            std::cmp::Ordering::Equal => satisfied = false,
            std::cmp::Ordering::Greater => satisfied = false,
        }
    }
    if !satisfied {
        return Truth::Violated;
    }
    Truth::Satisfied
}

impl Truth {
    fn from_bool(value: bool) -> Truth {
        if value {
            Truth::Satisfied
        } else {
            Truth::Violated
        }
    }
}

// ------------------------------------------------------------------------------------------
// Checks
// ------------------------------------------------------------------------------------------

/// One installed mod, as the checks see it: what the lock says plus what the bytes say.
pub struct Installed<'a> {
    pub slug: &'a str,
    pub filename: &'a str,
    /// The side the lock recorded (`both` / `client` / `server`).
    pub side: &'a str,
    /// `None` when the jar has no metadata we understand.
    pub facts: Option<&'a JarFacts>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Finding {
    pub severity: Severity,
    pub project: String,
    pub message: String,
    pub fix: Option<String>,
}

/// Ids that are not mods: the game, the loaders and the runtime are installed by mcv itself.
const PLATFORM_IDS: &[&str] = &[
    "minecraft",
    "java",
    "fabricloader",
    "quilt_loader",
    "quilt_base",
    "forge",
    "neoforge",
    "fml",
    "javafml",
    "lowcodefml",
];

/// What the installed jars say about each other.
///
/// Pure: the caller supplies the facts, so this is testable without touching a disk.
pub fn check(installed: &[Installed<'_>], target_loader: &str, side: SideFilter) -> Vec<Finding> {
    let mut findings = Vec::new();

    // Who answers to which id, and with which version.
    let provided: Vec<(&str, Option<&str>)> = installed
        .iter()
        .filter_map(|entry| entry.facts)
        .flat_map(|facts| facts.ids().into_iter().map(move |id| (id, facts.version_of(id))))
        .collect();
    let lookup = |id: &str| -> Option<Option<&str>> {
        provided.iter().find(|(name, _)| *name == id).map(|(_, v)| *v)
    };

    // Duplicate ids: two *top-level* jars claiming the same mod. Bundled copies are how Fabric
    // ships API modules and are de-duplicated by the loader, so they are not conflicts.
    let mut owners: Vec<(&str, &str, bool)> = Vec::new();
    for entry in installed {
        let Some(facts) = entry.facts else { continue };
        for m in facts.mods.iter().filter(|m| !m.bundled) {
            owners.push((&m.id, entry.filename, true));
            for provided in &m.provides {
                owners.push((provided, entry.filename, false));
            }
        }
    }
    let mut seen: Vec<(&str, &str, bool)> = Vec::new();
    for (id, filename, own) in owners {
        match seen.iter().find(|(name, _, _)| *name == id) {
            Some((_, other, other_own)) => {
                // Two mods naming the same id is fatal; overlapping `provides` is a redundant shim.
                let severity = match own && *other_own {
                    true => Severity::Blocker,
                    false => Severity::Warning,
                };
                findings.push(Finding {
                    severity,
                    project: filename.to_string(),
                    message: format!("'{id}' is provided by both {other} and {filename}"),
                    fix: Some("remove one of them (mcv remove <mod>)".to_string()),
                });
            }
            None => seen.push((id, filename, own)),
        }
    }

    for entry in installed {
        let Some(facts) = entry.facts else {
            findings.push(Finding {
                severity: Severity::Warning,
                project: entry.slug.to_string(),
                message: format!(
                    "{} has no mod metadata this build understands, so nothing about it can be verified",
                    entry.filename
                ),
                fix: Some("a resource pack or library in mods/ is harmless; otherwise re-download it".to_string()),
            });
            continue;
        };

        // Loader mismatch: the jar cannot load in this instance at all. Bundled modules inherit
        // the loader of the jar that ships them.
        let loaders = facts.loaders();
        if !facts.mods.iter().all(|m| m.bundled)
            && !target_loader.is_empty()
            && target_loader != "none"
            && !loaders.is_empty()
            && !loaders.iter().any(|l| l.accepts(target_loader))
        {
            let built_for = loaders.iter().map(|l| l.name()).collect::<Vec<_>>().join(", ");
            findings.push(Finding {
                severity: Severity::Blocker,
                project: entry.slug.to_string(),
                message: format!(
                    "{} is built for {built_for}, but this instance runs {target_loader}",
                    entry.filename
                ),
                fix: Some("find a build for this loader, or remove the mod".to_string()),
            });
        }

        // The lock's side marker against what the jar says.
        if side == SideFilter::ServerOnly && entry.side == "both" {
            for m in &facts.mods {
                if m.environment == Environment::ClientOnly {
                    findings.push(Finding {
                        severity: Severity::Warning,
                        project: entry.slug.to_string(),
                        message: format!(
                            "{} is client-only, but the lock records side = both",
                            entry.filename
                        ),
                        fix: Some("re-run 'mcv lock' to record the side the jar declares".to_string()),
                    });
                }
            }
        }

        for dep in facts.mods.iter().flat_map(|m| m.deps.iter()) {
            if PLATFORM_IDS.contains(&dep.id.as_str()) {
                continue;
            }
            // A dependency that only exists on the other side cannot be missing here.
            if dep.side == Some(Environment::ClientOnly) && side == SideFilter::ServerOnly {
                continue;
            }
            let present = lookup(&dep.id);
            match (dep.kind, present) {
                (DepKind::Required, None) => findings.push(Finding {
                    severity: Severity::Blocker,
                    project: entry.slug.to_string(),
                    message: format!(
                        "{} requires '{}', which is not installed",
                        entry.filename, dep.id
                    ),
                    fix: Some(format!("mcv add {}", dep.id)),
                }),
                (DepKind::Required, Some(version)) => {
                    if let Some(range) = &dep.range {
                        let verdict = match version {
                            Some(v) => satisfies(dep.dialect, range, v),
                            None => Truth::Unknown,
                        };                        match verdict {
                            Truth::Satisfied => {}
                            Truth::Violated => findings.push(Finding {
                                severity: Severity::Blocker,
                                project: entry.slug.to_string(),
                                message: format!(
                                    "{} requires '{}' {range}, but {} is installed",
                                    entry.filename,
                                    dep.id,
                                    version.unwrap_or("an unnamed version")
                                ),
                                fix: Some(format!("update {}", dep.id)),
                            }),
                            Truth::Unknown => findings.push(Finding {
                                severity: Severity::Warning,
                                project: entry.slug.to_string(),
                                message: format!(
                                    "cannot verify that '{}' satisfies {} {range}",
                                    dep.id,
                                    version.unwrap_or("an unnamed version")
                                ),
                                fix: None,
                            }),
                        }
                    }
                }
                (DepKind::Breaks, Some(version)) => {
                    let broken = match (&dep.range, version) {
                        (Some(range), Some(v)) => satisfies(dep.dialect, range, v) == Truth::Satisfied,
                        (None, _) => true,
                        _ => false,
                    };
                    if broken {
                        let wanted = match &dep.range {
                            Some(range) => format!(" {range}"),
                            None => String::new(),
                        };
                        findings.push(Finding {
                            severity: Severity::Blocker,
                            project: entry.slug.to_string(),
                            message: format!(
                                "{} declares it is incompatible with '{}'{wanted}, but {} is installed",
                                entry.filename,
                                dep.id,
                                version.unwrap_or("an unnamed version")
                            ),
                            fix: Some("remove one of them, or pick another version".to_string()),
                        });
                    }
                }
                _ => {}
            }
        }
    }

    findings
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("mcv-{tag}-{}", crate::util::uuid_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A jar with the given entries, written to a temp directory.
    fn jar_with(entries: &[(&str, &str)]) -> std::path::PathBuf {
        let dir = temp_dir("jar");
        let path = dir.join("test-mod.jar");
        let mut zip = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        let options = zip::write::SimpleFileOptions::default();
        for (name, body) in entries {
            zip.start_file(*name, options).unwrap();
            zip.write_all(body.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
        path
    }

    fn fabric_json() -> &'static str {
        r#"{
            "schemaVersion": 1,
            "id": "sodium",
            "version": "0.8.13",
            "environment": "client",
            "provides": ["sodium-api"],
            "depends": { "fabricloader": ">=0.14.0", "minecraft": "~1.21", "fabric-api": "*" },
            "breaks": { "optifabric": "*" }
        }"#
    }

    #[test]
    fn reads_fabric_metadata() {
        let path = jar_with(&[("fabric.mod.json", fabric_json())]);
        let facts = read(&path).unwrap();

        let entry = &facts.mods[0];
        assert_eq!(entry.id, "sodium");
        assert_eq!(entry.version.as_deref(), Some("0.8.13"));
        assert_eq!(entry.environment, Environment::ClientOnly);
        assert_eq!(entry.provides, vec!["sodium-api"]);
        assert!(entry.deps.iter().any(|d| d.id == "fabric-api"
            && d.kind == DepKind::Required
            && d.range.is_none()));
        assert!(entry.deps.iter().any(|d| d.id == "fabricloader"
            && d.range.as_deref() == Some(">=0.14.0")));
        assert!(entry.deps.iter().any(|d| d.id == "optifabric"
            && d.kind == DepKind::Breaks));
        assert!(!entry.bundled, "a top-level metadata file is not bundled");
    }

    #[test]
    fn reads_neoforge_metadata() {
        let toml = r#"
modLoader = "javafml"
loaderVersion = "[1,)"
license = "MIT"
[[mods]]
modId = "example"
version = "1.2.3"
[[dependencies.example]]
modId = "neoforge"
type = "required"
mandatory = true
versionRange = "[21.1,)"
ordering = "NONE"
side = "BOTH"
[[dependencies.example]]
modId = "client-only-lib"
mandatory = true
versionRange = "[1.0,2.0)"
side = "CLIENT"
[[dependencies.example]]
modId = "optional-lib"
mandatory = false
versionRange = "[0,)"
"#;
        let path = jar_with(&[("META-INF/neoforge.mods.toml", toml)]);
        let facts = read(&path).unwrap();

        let entry = &facts.mods[0];
        assert_eq!(entry.id, "example");
        assert_eq!(entry.loader, Loader::NeoForge);
        assert_eq!(entry.deps.len(), 3);
        assert_eq!(entry.deps[0].id, "neoforge");
        assert_eq!(entry.deps[0].dialect, Dialect::Maven);
        assert_eq!(entry.deps[1].side, Some(Environment::ClientOnly));
        assert_eq!(entry.deps[2].kind, DepKind::Optional);
        assert!(entry.deps[2].range.is_none(), "[0,) means any version");
    }

    #[test]
    fn reads_jars_bundled_inside_a_jar() {
        // The Fabric API shape: the modules live in nested jars and provide the ids other mods
        // depend on, so reading only the top level reports false missing dependencies.
        let mut inner = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default();
        inner.start_file("fabric.mod.json", options).unwrap();
        inner
            .write_all(br#"{"id":"fabric-renderer-api-v1","version":"3.4.1"}"#)
            .unwrap();
        let inner_bytes = inner.finish().unwrap().into_inner();

        let dir = temp_dir("jij");
        let path = dir.join("bundle.jar");
        let mut outer = zip::ZipWriter::new(std::fs::File::create(&path).unwrap());
        outer.start_file("fabric.mod.json", options).unwrap();
        outer
            .write_all(br#"{"id":"fabric-api","version":"0.116.17"}"#)
            .unwrap();
        outer
            .start_file(
                "META-INF/jars/fabric-renderer-api-v1-3.4.1.jar",
                options,
            )
            .unwrap();
        outer.write_all(&inner_bytes).unwrap();
        outer.finish().unwrap();

        let facts = read(&path).unwrap();

        let ids = facts.ids();
        assert!(ids.contains(&"fabric-api"), "{ids:?}");
        assert!(
            ids.contains(&"fabric-renderer-api-v1"),
            "a bundled module is a provider: {ids:?}"
        );
        let bundled = facts.mods.iter().find(|m| m.id == "fabric-renderer-api-v1");
        assert_eq!(bundled.map(|m| m.bundled), Some(true));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_placeholder_version_is_not_a_version() {
        let json = r#"{"id":"x","version":"${version}","depends":{}}"#;
        let path = jar_with(&[("fabric.mod.json", json)]);

        let facts = read(&path).unwrap();

        assert!(facts.mods[0].version.is_none());
    }

    #[test]
    fn the_cache_round_trips_by_hash() {
        let dir = temp_dir("jarfacts-cache");
        let facts = facts_of(fabric_json());

        cache_store_in(&dir, "deadbeef", &facts).unwrap();

        assert_eq!(cache_load_in(&dir, "deadbeef").unwrap(), facts);
        assert!(cache_load_in(&dir, "").is_none());
        assert!(cache_load_in(&dir, "missing").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- fabric predicates ---------------------------------------------------------------

    #[test]
    fn fabric_predicates_match_the_loader_grammar() {
        use Dialect::Fabric as F;
        // `*` and an empty predicate are "any".
        assert_eq!(satisfies(F, "*", "1.2.3"), Truth::Satisfied);
        // A bare version is EQUALITY in fabric, not ">=".
        assert_eq!(satisfies(F, "1.20.1", "1.20.1"), Truth::Satisfied);
        assert_eq!(satisfies(F, "1.20.1", "1.20.2"), Truth::Violated);
        // Inclusive comparison.
        assert_eq!(satisfies(F, ">=1.20", "1.21"), Truth::Satisfied);
        assert_eq!(satisfies(F, ">=1.20", "1.19.4"), Truth::Violated);
        assert_eq!(satisfies(F, "<2.0", "1.9"), Truth::Satisfied);
        assert_eq!(satisfies(F, "<2.0", "2.0"), Truth::Violated);
        // Space-separated terms are ANDed.
        assert_eq!(satisfies(F, ">=1.20 <1.21", "1.20.4"), Truth::Satisfied);
        assert_eq!(satisfies(F, ">=1.20 <1.21", "1.21"), Truth::Violated);
        // `^` is the same major, `~` the same minor.
        assert_eq!(satisfies(F, "^1.2.3", "1.9.0"), Truth::Satisfied);
        assert_eq!(satisfies(F, "^1.2.3", "2.0.0"), Truth::Violated);
        assert_eq!(satisfies(F, "~1.2.3", "1.2.9"), Truth::Satisfied);
        assert_eq!(satisfies(F, "~1.2.3", "1.3.0"), Truth::Violated);
        // `.x` wildcards: `1.20.x` is "1.20.*".
        assert_eq!(satisfies(F, "1.20.x", "1.20.4"), Truth::Satisfied);
        assert_eq!(satisfies(F, "1.20.x", "1.21.0"), Truth::Violated);
        assert_eq!(satisfies(F, "1.x", "1.9.9"), Truth::Satisfied);
        // A pre-release of the bound does not satisfy ">=" it (1.0-beta < 1.0).
        assert_eq!(satisfies(F, ">=1.0", "1.0-beta"), Truth::Violated);
        assert_eq!(satisfies(F, ">=1.0-beta", "1.0"), Truth::Satisfied);
    }

    #[test]
    fn fabric_predicates_refuse_to_guess() {
        use Dialect::Fabric as F;
        // A wildcard with an operator is invalid upstream; we say so instead of guessing.
        assert_eq!(satisfies(F, ">=1.20.x", "1.20.4"), Truth::Unknown);
        // Exclusive bounds on a non-semver reference cannot be evaluated.
        assert_eq!(satisfies(F, ">mc1", "mc2"), Truth::Unknown);
    }

    // ---- maven ranges ---------------------------------------------------------------------

    #[test]
    fn maven_ranges_match_maven_semantics() {
        use Dialect::Maven as M;
        assert_eq!(satisfies(M, "[1.0,2.0)", "1.5"), Truth::Satisfied);
        assert_eq!(satisfies(M, "[1.0,2.0)", "2.0"), Truth::Violated);
        assert_eq!(satisfies(M, "[1.0,2.0]", "2.0"), Truth::Satisfied);
        assert_eq!(satisfies(M, "(,1.0]", "0.9"), Truth::Satisfied);
        assert_eq!(satisfies(M, "(,1.0]", "1.1"), Truth::Violated);
        assert_eq!(satisfies(M, "[1.0,)", "9.9"), Truth::Satisfied);
        assert_eq!(satisfies(M, "[1.0]", "1.0"), Truth::Satisfied);
        assert_eq!(satisfies(M, "[1.0]", "1.1"), Truth::Violated);
        // A soft requirement matches any version.
        assert_eq!(satisfies(M, "1.0", "7.3.2"), Truth::Satisfied);
        // Multiple restriction sets are ORed.
        assert_eq!(satisfies(M, "(,1.0],[2.0,)", "2.5"), Truth::Satisfied);
        assert_eq!(satisfies(M, "(,1.0],[2.0,)", "1.5"), Truth::Violated);
    }

    // ---- checks ---------------------------------------------------------------------------

    fn facts_of(json: &str) -> JarFacts {
        read(&jar_with(&[("fabric.mod.json", json)])).unwrap()
    }

    #[test]
    fn a_missing_required_dependency_is_reported() {
        let facts = facts_of(
            r#"{"id":"iris","version":"1.8.8","depends":{"sodium":"*","fabricloader":">=0.14"}}"#,
        );
        let installed = [Installed {
            slug: "iris",
            filename: "iris.jar",
            side: "client",
            facts: Some(&facts),
        }];

        let findings = check(&installed, "fabric", SideFilter::All);

        let finding = findings
            .iter()
            .find(|f| f.message.contains("requires 'sodium'"))
            .expect("missing dependency");
        assert_eq!(finding.severity, Severity::Blocker);
        assert_eq!(finding.fix.as_deref(), Some("mcv add sodium"));
        assert!(
            !findings.iter().any(|f| f.message.contains("fabricloader")),
            "the loader is installed by mcv, not a mod: {findings:?}"
        );
    }

    #[test]
    fn a_present_dependency_with_the_wrong_version_is_reported() {
        let iris = facts_of(r#"{"id":"iris","version":"1.8.8","depends":{"sodium":">=0.6.0"}}"#);
        let sodium = facts_of(r#"{"id":"sodium","version":"0.5.0"}"#);
        let installed = [
            Installed {
                slug: "iris",
                filename: "iris.jar",
                side: "both",
                facts: Some(&iris),
            },
            Installed {
                slug: "sodium",
                filename: "sodium.jar",
                side: "both",
                facts: Some(&sodium),
            },
        ];

        let findings = check(&installed, "fabric", SideFilter::All);

        let finding = findings
            .iter()
            .find(|f| f.message.contains("requires 'sodium'"))
            .expect("range violation");
        assert_eq!(finding.severity, Severity::Blocker);
        assert!(finding.message.contains(">=0.6.0"), "{}", finding.message);
    }

    #[test]
    fn a_provided_id_satisfies_a_dependency() {
        let iris = facts_of(r#"{"id":"iris","version":"1.0","depends":{"sodium-api":"*"}}"#);
        let sodium = facts_of(r#"{"id":"sodium","version":"0.6","provides":["sodium-api"]}"#);
        let installed = [
            Installed {
                slug: "iris",
                filename: "iris.jar",
                side: "both",
                facts: Some(&iris),
            },
            Installed {
                slug: "sodium",
                filename: "sodium.jar",
                side: "both",
                facts: Some(&sodium),
            },
        ];

        let findings = check(&installed, "fabric", SideFilter::All);

        assert!(
            !findings.iter().any(|f| f.severity == Severity::Blocker),
            "a provided id answers the dependency: {findings:?}"
        );
    }

    #[test]
    fn the_client_only_side_is_not_a_missing_dependency_on_a_server() {
        let server_mod = facts_of(
            r#"{"id":"server-mod","version":"1.0","depends":{"client-lib":"*"}}"#,
        );
        let installed = [Installed {
            slug: "server-mod",
            filename: "server-mod.jar",
            side: "both",
            facts: Some(&server_mod),
        }];
        // Forge-style per-dependency sides are what make this distinguishable.
        let mut sided = server_mod.clone();
        sided.mods[0].deps[0].side = Some(Environment::ClientOnly);
        let installed_sided = [Installed {
            slug: "server-mod",
            filename: "server-mod.jar",
            side: "both",
            facts: Some(&sided),
        }];

        let unsided = check(&installed, "fabric", SideFilter::ServerOnly);
        let sided_findings = check(&installed_sided, "fabric", SideFilter::ServerOnly);

        assert!(
            unsided.iter().any(|f| f.message.contains("client-lib")),
            "without a side marker the dependency really is missing"
        );
        assert!(
            !sided_findings.iter().any(|f| f.message.contains("client-lib")),
            "a client-only dependency is expected to be absent on a server: {sided_findings:?}"
        );
    }

    #[test]
    fn a_duplicate_mod_id_is_reported_once_per_extra_jar() {
        let first = facts_of(r#"{"id":"sodium","version":"0.6"}"#);
        let second = facts_of(r#"{"id":"sodium","version":"0.7"}"#);
        let installed = [
            Installed {
                slug: "sodium",
                filename: "sodium-0.6.jar",
                side: "both",
                facts: Some(&first),
            },
            Installed {
                slug: "sodium",
                filename: "sodium-0.7.jar",
                side: "both",
                facts: Some(&second),
            },
        ];

        let findings = check(&installed, "fabric", SideFilter::All);

        assert_eq!(
            findings
                .iter()
                .filter(|f| f.message.contains("provided by both"))
                .count(),
            1
        );
    }

    #[test]
    fn a_wrong_loader_jar_is_reported() {
        let facts = facts_of(r#"{"id":"sodium","version":"0.6"}"#);
        let installed = [Installed {
            slug: "sodium",
            filename: "sodium.jar",
            side: "both",
            facts: Some(&facts),
        }];

        let findings = check(&installed, "neoforge", SideFilter::All);

        let finding = findings
            .iter()
            .find(|f| f.message.contains("built for fabric"))
            .expect("wrong loader");
        assert_eq!(finding.severity, Severity::Blocker);
    }

    #[test]
    fn a_jar_without_metadata_is_a_warning_not_a_verdict() {
        let installed = [Installed {
            slug: "mystery",
            filename: "mystery.jar",
            side: "both",
            facts: None,
        }];

        let findings = check(&installed, "fabric", SideFilter::All);

        assert_eq!(findings.len(), 1);
        assert_eq!(findings[0].severity, Severity::Warning);
        assert!(findings[0].message.contains("no mod metadata"));
    }
}

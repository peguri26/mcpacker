//! The constraint algebra: version ranges, in the two grammars this project has to speak.
//!
//! Shared by the resolver (registry edges and `mcv.toml` declarations) and the jar reader (what a
//! mod's own metadata declares), so both sides answer "does this version satisfy this range?" the
//! same way.
//!
//! Every answer is three-valued: a grammar or version this does not understand is `Unknown`, never
//! a violation, because a false "violated" would be worse than an honest "cannot verify".

use serde::{Deserialize, Serialize};

/// The three-valued answer to "does this dependency hold?".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Truth {
    Satisfied,
    Violated,
    /// Not enough information. Never counts as satisfied.
    Unknown,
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

/// Which grammar a range is written in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Dialect {
    /// fabric-loader's version predicates (`>=1.20 <1.21`, `~1.20.1`, `1.20.x`).
    Fabric,
    /// Maven version ranges (`[1.0,2.0)`, `(,1.0]`).
    Maven,
    /// A numeric version prefix or exact declared version spelling.
    Prefix,
}

/// Does `version` satisfy `range`, written in `dialect`?
pub fn satisfies(dialect: Dialect, range: &str, version: &str) -> Truth {
    let range = range.trim();
    if range.is_empty() || range == "*" {
        return Truth::Satisfied;
    }
    match dialect {
        Dialect::Fabric => fabric_satisfies(range, version),
        Dialect::Maven => maven_satisfies(range, version),
        Dialect::Prefix => prefix_satisfies(range, version),
    }
}

// ------------------------------------------------------------------------------------------
// fabric-loader predicates
// ------------------------------------------------------------------------------------------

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
    if unknown {
        Truth::Unknown
    } else {
        Truth::Satisfied
    }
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

// ------------------------------------------------------------------------------------------
// Maven ranges
// ------------------------------------------------------------------------------------------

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
    if unknown {
        Truth::Unknown
    } else {
        Truth::Violated
    }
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
    if satisfied && let Some((bound, inclusive)) = &set.upper {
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

// ------------------------------------------------------------------------------------------
// Prefix ranges (mcv.toml declarations and registry hints)
// ------------------------------------------------------------------------------------------

/// Keep numeric version prefixes (including numeric components embedded in
/// arbitrary Modrinth version strings). An explicit `=` pin or a literal
/// nonnumeric version spelling is exact: never reinterpret its suffix as a
/// permissive prefix or match a newer unrelated release.
fn prefix_satisfies(range: &str, version: &str) -> Truth {
    let range = range.trim();
    if range == "*" || range.is_empty() {
        return Truth::Satisfied;
    }
    if let Some(exact) = range.strip_prefix("==").or_else(|| range.strip_prefix('=')) {
        return Truth::from_bool(!exact.is_empty() && version == exact);
    }
    let clean = strip_v(range);
    let numeric = clean
        .split('.')
        .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()));
    if !numeric {
        return Truth::from_bool(version == range);
    }

    let matches_component = |candidate: &str| {
        strip_mc(strip_v(candidate))
            .strip_prefix(clean)
            .is_some_and(|rest| rest.is_empty() || rest.starts_with(['.', '-', '+', '_']))
    };
    Truth::from_bool(
        matches_component(version)
            || version
                .split(['-', '+', '_'])
                .any(|token| matches_component(token.trim())),
    )
}

fn strip_v(text: &str) -> &str {
    text.strip_prefix('v')
        .or_else(|| text.strip_prefix('V'))
        .unwrap_or(text)
}

fn strip_mc(text: &str) -> &str {
    text.strip_prefix("mc").unwrap_or(text)
}

#[cfg(test)]
mod tests {
    use super::*;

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

    // ---- prefix ranges --------------------------------------------------------------------

    #[test]
    fn prefix_ranges_keep_the_tolerant_matching_mcv_toml_used() {
        use Dialect::Prefix as P;
        assert_eq!(satisfies(P, "*", "anything"), Truth::Satisfied);
        assert_eq!(satisfies(P, "0.116", "0.116.17+1.21.1"), Truth::Satisfied);
        assert_eq!(satisfies(P, "v2.1", "2.1.0"), Truth::Satisfied);
        assert_eq!(
            satisfies(P, "0.8", "mc1.21.1-0.8.13-fabric"),
            Truth::Satisfied
        );
        assert_eq!(
            satisfies(P, "0.9", "mc1.21.1-0.8.13-fabric"),
            Truth::Violated
        );
    }
    #[test]
    fn exact_literal_and_explicit_pins_never_match_newer_or_different_suffix() {
        use Dialect::Prefix as P;
        assert_eq!(
            satisfies(P, "7.0.2-hotfix-fabric", "7.0.2-hotfix-fabric"),
            Truth::Satisfied
        );
        for different in [
            "7.0.3",
            "7.0.2-hotfix-fabric-extra",
            "7.0.2",
            "7.0.2-hotfix-forge",
        ] {
            assert_eq!(
                satisfies(P, "7.0.2-hotfix-fabric", different),
                Truth::Violated
            );
        }
        assert_eq!(satisfies(P, "=7.0.2", "7.0.2"), Truth::Satisfied);
        assert_eq!(satisfies(P, "==7.0.2", "7.0.2"), Truth::Satisfied);
        assert_eq!(satisfies(P, "=7.0.2", "7.0.2+fabric"), Truth::Violated);
        assert_eq!(
            satisfies(P, "7.0.2", "7.0.2-hotfix-fabric"),
            Truth::Satisfied
        );
        assert_eq!(satisfies(P, "7.0.2", "7.0.20"), Truth::Violated);
        assert_eq!(satisfies(P, "7.0", "7.0.3"), Truth::Satisfied);
    }
}

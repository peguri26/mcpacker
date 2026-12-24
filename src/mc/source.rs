//! Which registry a project comes from, and what can be asked of it.
//!
//! mcv reads from two registries and they are not interchangeable. Modrinth answers a dependency
//! edge with a project id but never a version range; CurseForge answers with file dependencies and
//! hashes, but reaches us through a route that changes what is possible: its own API needs a key,
//! while the community mirror (MCIM) needs none. As of October 2026 both routes can name a file from
//! its fingerprint — the mirror gained `/v1/fingerprints`, verified live against a file whose hash
//! sits above 2^31 — so what remains different is configuration, not capability. A source therefore
//! advertises [`Capabilities`] and callers stop assuming more than they get: a resolution built
//! without ranges says so, and a lock records what answered it.
//!
//! This module is the vocabulary only. The fetch side lives in [`crate::mc::modrinth`] and, for
//! CurseForge, in `crate::mc::curseforge`.

use serde::{Deserialize, Serialize};

/// The registries mcv can read.
///
/// Modrinth is the default because it is the only one reachable without configuration: a bare
/// project key means Modrinth, so every lock written before this module existed keeps its meaning.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceId {
    #[default]
    Modrinth,
    CurseForge,
}

impl SourceId {
    /// The name written in a lock and printed in reports.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceId::Modrinth => "modrinth",
            SourceId::CurseForge => "curseforge",
        }
    }

    /// The prefix that qualifies a key from this source. The default source needs none.
    pub fn prefix(self) -> &'static str {
        match self {
            SourceId::Modrinth => "mr",
            SourceId::CurseForge => "cf",
        }
    }

    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "mr" | "modrinth" => Some(SourceId::Modrinth),
            "cf" | "curseforge" => Some(SourceId::CurseForge),
            _ => None,
        }
    }
}

/// How a registry is being reached. The registry is the same either way; what it can answer is not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Route {
    /// The registry's own API, with the user's key when it needs one.
    #[default]
    Official,
    /// A third-party mirror that holds its own access, reached with no key of ours.
    Mirror,
}

impl Route {
    pub fn as_str(self) -> &'static str {
        match self {
            Route::Official => "official",
            Route::Mirror => "mirror",
        }
    }
}

/// What a source can be asked over a given route.
///
/// Read these before assuming anything is checkable. The tri-state rule at the resolution layer is
/// the consequence: what a source cannot answer stays `Unknown` and is reported, never guessed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Capabilities {
    /// Dependency edges carry version requirements, not merely "requires this project".
    pub dependency_ranges: bool,
    /// A file hash can be turned into a project and version without knowing either.
    pub hash_lookup: bool,
    /// Reading requires a credential the user has to supply.
    pub needs_key: bool,
}

impl SourceId {
    /// What this source answers over this route.
    ///
    /// Not a guess: each field is what the probe script verified in October 2026, and the mirror's
    /// missing fingerprint endpoint is why CurseForge hash lookup has a key requirement attached.
    pub fn capabilities(self, route: Route) -> Capabilities {
        match (self, route) {
            // Modrinth publishes dependency lists without ranges, and indexes every file by hash.
            (SourceId::Modrinth, _) => Capabilities {
                dependency_ranges: false,
                hash_lookup: true,
                needs_key: false,
            },
            // CurseForge's own API: fingerprint lookup, and the mirror now answers it too.
            //
            // Verified October 2026 against the mirror's own surface: `POST
            // /curseforge/v1/fingerprints` returns the official `data.exactMatches[].file` shape, so
            // a key is no longer what stands between mcv and identifying a jar.
            (SourceId::CurseForge, Route::Official) => Capabilities {
                dependency_ranges: false,
                hash_lookup: true,
                needs_key: true,
            },
            // The mirror serves projects, files, hashes, edges, download URLs and fingerprints
            // without a key of ours.
            (SourceId::CurseForge, Route::Mirror) => Capabilities {
                dependency_ranges: false,
                hash_lookup: true,
                needs_key: false,
            },
        }
    }
}

/// Split a project key from `mcv.toml`, a lock entry or a dependency edge into its source and its
/// key.
///
/// Written `<prefix>:<key>` for a non-default source (`cf:238222`) and bare otherwise (`sodium`,
/// `AANobbMI`). Qualifying Modrinth would rewrite every existing lock for no gain, and only the
/// non-default source has to be distinguishable: a CurseForge mod id is a number, a Modrinth id is
/// not, but relying on that would be relying on a coincidence.
pub fn parse_project(spec: &str) -> (SourceId, String) {
    let spec = spec.trim();
    match spec.split_once(':') {
        Some((prefix, rest)) if !rest.is_empty() => match SourceId::parse(prefix) {
            Some(source) => {
                // `mr:sodium` and `sodium` are the same key; normalising keeps one spelling in
                // the lock instead of two ways to mean one project.
                (source, qualify(source, rest.trim()))
            }
            None => (SourceId::default(), spec.to_string()),
        },
        _ => (SourceId::default(), spec.to_string()),
    }
}

/// The storage form of a project key: bare for the default source, prefixed otherwise.
pub fn qualify(source: SourceId, key: &str) -> String {
    match source {
        SourceId::Modrinth => key.to_string(),
        _ => format!("{}:{}", source.prefix(), key),
    }
}

/// The canonical form of a key however it was written, for comparing a declaration with an entry.
///
/// Both sides have to agree on one spelling: `mr:sodium` and `sodium` are one project, and a lock
/// entry answers to the same string its declaration used.
pub fn canonical(spec: &str) -> String {
    parse_project(spec).1
}

/// The routes a resolution would read through, as they are recorded in a lock.
///
/// One entry per registry, so a lock says how each of its projects was looked up. Modrinth is always
/// read from its own API; CurseForge depends on whether this install has a key.
pub fn route_specs(curseforge: Route) -> Vec<String> {
    let mut specs = vec![
        format!(
            "{}:{}",
            SourceId::Modrinth.as_str(),
            Route::Official.as_str()
        ),
        format!("{}:{}", SourceId::CurseForge.as_str(), curseforge.as_str()),
    ];
    specs.sort();
    specs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_key_is_modrinth_and_keeps_its_spelling() {
        for spec in ["sodium", "AANobbMI"] {
            let (source, key) = parse_project(spec);
            assert_eq!(source, SourceId::Modrinth);
            assert_eq!(key, spec, "{spec}");
        }
        assert_eq!(
            parse_project("  sodium  "),
            (SourceId::Modrinth, "sodium".to_string()),
            "surrounding space is the user's, not part of the key"
        );
    }

    #[test]
    fn a_curseforge_key_keeps_its_prefix_so_two_registries_cannot_collide() {
        let (source, key) = parse_project("cf:238222");
        assert_eq!(source, SourceId::CurseForge);
        assert_eq!(key, "cf:238222");
        assert_eq!(qualify(source, "238222"), key);
    }

    #[test]
    fn modrinth_prefixes_are_normalised_away() {
        for spec in ["mr:sodium", "modrinth:sodium"] {
            assert_eq!(
                parse_project(spec),
                (SourceId::Modrinth, "sodium".to_string())
            );
        }
        assert_eq!(
            parse_project("curseforge:jei"),
            (SourceId::CurseForge, "cf:jei".to_string())
        );
    }

    #[test]
    fn something_that_is_not_a_source_is_part_of_the_key() {
        // Modrinth slugs cannot contain a colon, but a key that does is still a key: guessing a
        // source from its shape would make an unknown project silently unrepresentable.
        for spec in ["weird:thing", "cf:", ":", "  "] {
            let (source, key) = parse_project(spec);
            assert_eq!(source, SourceId::Modrinth, "{spec}");
            assert_eq!(key, spec.trim(), "{spec}");
        }
    }

    #[test]
    fn canonical_is_one_spelling_for_one_project() {
        assert_eq!(canonical("sodium"), "sodium");
        assert_eq!(canonical("mr:sodium"), "sodium");
        assert_eq!(canonical("  cf:jei "), "cf:jei");
        assert_eq!(canonical("cf:238222"), "cf:238222");
    }

    #[test]
    fn routes_name_the_registry_and_the_route() {
        assert_eq!(
            route_specs(Route::Mirror),
            vec!["curseforge:mirror", "modrinth:official"]
        );
        assert_eq!(
            route_specs(Route::Official),
            vec!["curseforge:official", "modrinth:official"]
        );
    }

    #[test]
    fn capabilities_say_what_a_route_cannot_answer() {
        // The mirror is the only free CurseForge route, and it cannot answer a hash.
        let mirror = SourceId::CurseForge.capabilities(Route::Mirror);
        assert!(
            mirror.hash_lookup,
            "the mirror gained /v1/fingerprints: a key is not what stands between us and a jar"
        );
        assert!(!mirror.needs_key);

        let official = SourceId::CurseForge.capabilities(Route::Official);
        assert!(official.needs_key, "the honest reason to ask for a key");
        assert!(
            official.hash_lookup,
            "a key buys the fingerprint lookup, and the code that uses it exists"
        );

        // Modrinth answers hashes either way, and never invents ranges it does not publish.
        for route in [Route::Official, Route::Mirror] {
            let caps = SourceId::Modrinth.capabilities(route);
            assert!(caps.hash_lookup);
            assert!(!caps.needs_key);
            assert!(!caps.dependency_ranges);
        }
    }
}

//! CurseForge metadata, mapped into the shape the rest of mcv already reads.
//!
//! CurseForge is not a second-class registry here: its files carry SHA-1 hashes, fingerprints, file
//! dependencies and side tokens, which is everything the index layer needs. The official API
//! is authenticated; the MCIM adapter remains gated until required registration is completed.
//! The route is selected by [`crate::net::download::CurseForgeAccess`].
//!
//! Two mappings are worth stating out loud, because both are lossy:
//!
//! * CurseForge has no version *number*; a file's `displayName` is the closest thing, so that is
//!   what a requirement is matched against. A prefix range like `19.21` works, `*` always does.
//! * The loader and the game version arrive in one `gameVersions` list together with `Client` and
//!   `Server` tokens. Splitting them is a guess about someone else's vocabulary, so unknown tokens
//!   are treated as game versions rather than silently dropped.

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::mc::index::CachedProject;
use crate::mc::modrinth::{Dependency, Project, Version, VersionFile};
use crate::mc::resolve::Target;
use crate::mc::source::Route;
use crate::mc::source::{SourceId, qualify};
use crate::net::download::Downloader;
use crate::server_pack::sources::{self, DistributionPermission};
use chrono::Utc;

#[derive(Debug, Deserialize)]
struct Envelope<T> {
    data: T,
}

/// CurseForge's own id for Minecraft.
const GAME_MINECRAFT: u32 = 432;

/// Loader tokens CurseForge puts in `gameVersions`, lowercased for comparison.
const LOADERS: [&str; 8] = [
    "forge",
    "neoforge",
    "fabric",
    "quilt",
    "liteloader",
    "rift",
    "cauldron",
    "optifine",
];

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Mod {
    id: u32,
    #[serde(default)]
    game_id: Option<u32>,
    #[serde(default)]
    is_available: Option<bool>,
    #[serde(default)]
    allow_mod_distribution: Option<bool>,
    #[serde(default, rename = "checked_at")]
    checked_at: Option<String>,
    #[serde(default, rename = "sync_at")]
    sync_at: Option<String>,
    #[serde(default)]
    name: String,
    #[serde(default)]
    slug: String,
    #[serde(default)]
    class_id: Option<u32>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct File {
    id: u32,
    #[serde(default)]
    game_id: Option<u32>,
    #[serde(default)]
    is_available: Option<bool>,
    #[serde(default, rename = "sync_at")]
    sync_at: Option<String>,
    /// Which project the file belongs to. Unused by the listing path (the project is already known
    /// there) but essential to a fingerprint match, where the file is all the answer contains.
    #[serde(default)]
    mod_id: u32,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    file_name: String,
    #[serde(default)]
    release_type: u32,
    #[serde(default)]
    hashes: Vec<Hash>,
    #[serde(default)]
    file_date: String,
    #[serde(default)]
    file_length: i64,
    /// The CurseForge fingerprint of the file, as its API reports it. Used to check that an
    /// "exact match" really is the fingerprint we sent.
    #[serde(default)]
    file_fingerprint: i64,
    /// Absent when the author disabled third-party distribution: lockable, not installable.
    #[serde(default)]
    download_url: Option<String>,
    /// Game versions, loader names and side tokens in one list.
    #[serde(default)]
    game_versions: Vec<String>,
    #[serde(default)]
    dependencies: Vec<FileDependency>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FingerprintMatches {
    #[serde(default)]
    exact_matches: Vec<FileMatch>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileMatch {
    #[serde(default)]
    file: Option<File>,
}

#[derive(Debug, Deserialize)]
struct Hash {
    #[serde(default)]
    value: String,
    /// 1 = SHA-1, 2 = MD5.
    #[serde(default)]
    algo: u32,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct FileDependency {
    #[serde(default)]
    mod_id: u32,
    /// 1 embedded, 2 optional, 3 required, 4 tool, 5 incompatible, 6 include.
    #[serde(default)]
    relation_type: u32,
}

/// CurseForge's file fingerprint.
///
/// Not plain MurmurHash2. CurseForge hashes the file with **whitespace bytes skipped** (tab, LF, CR,
/// space) and seeds with the count of the bytes that remain, so re-spacing a file does not change
/// its identity. The reference is the C++ that CurseForge itself uses, mirrored at
/// `meza/curseforge-fingerprint` (`src/addon/fingerprint.cpp`); the tests below carry that
/// repository's two fixture vectors.
///
/// An earlier version of this was plain MurmurHash2 with the right seed and constants, which
/// produced confident and completely wrong fingerprints for every real file. It survived a
/// cross-check because the cross-check was written from the same misreading — a second
/// implementation of a wrong idea proves only that the idea is wrong twice.
pub fn file_fingerprint(data: &[u8]) -> u32 {
    const MULTIPLEX: u32 = 1_540_483_477;
    fn whitespace(byte: u8) -> bool {
        matches!(byte, 9 | 10 | 13 | 32)
    }

    let normalized = data.iter().filter(|b| !whitespace(**b)).count() as u32;
    let mut hash: u32 = 1 ^ normalized;
    let mut pending: u32 = 0;
    let mut shift = 0u32;

    for &byte in data {
        if whitespace(byte) {
            continue;
        }
        pending |= u32::from(byte) << shift;
        shift += 8;
        if shift == 32 {
            let mixed = pending.wrapping_mul(MULTIPLEX);
            let mixed = (mixed ^ (mixed >> 24)).wrapping_mul(MULTIPLEX);
            hash = hash.wrapping_mul(MULTIPLEX) ^ mixed;
            pending = 0;
            shift = 0;
        }
    }
    if shift > 0 {
        hash = (hash ^ pending).wrapping_mul(MULTIPLEX);
    }
    let mixed = (hash ^ (hash >> 13)).wrapping_mul(MULTIPLEX);
    mixed ^ (mixed >> 15)
}

/// Whether a fingerprint CurseForge reported is the hash we computed.
///
/// The API reports fingerprints as unsigned 32-bit values — of fifty sampled files, thirty-six exceed
/// 2^31 and none are negative — but an int32 spelling exists in older tooling, so a value that fits
/// either reading is accepted. What is *sent* is a different matter: see [`fingerprints_body`].
pub fn fingerprint_matches(fingerprint: i64, hash: u32) -> bool {
    fingerprint == i64::from(hash) || fingerprint == i64::from(hash as i32)
}

/// The request body for a fingerprint lookup.
///
/// Unsigned, because that is how the API reports fingerprints: sending the signed
/// reinterpretation would turn every file whose hash has the top bit set — most of them — into a
/// lookup that finds nothing.
fn fingerprints_body(hash: u32) -> serde_json::Value {
    serde_json::json!({ "fingerprints": [i64::from(hash)] })
}

/// Which published file these bytes are, by fingerprint and by their own SHA-1.
///
/// `None` means no file matched. Requests follow the selected authorized source.
pub(crate) async fn identify_by_bytes(
    dl: &Downloader,
    data: &[u8],
    sha1: &str,
) -> Result<Option<Version>> {
    let hash = file_fingerprint(data);
    let body = fingerprints_body(hash);
    let matches: FingerprintMatches = post(dl, "/fingerprints", &body).await?;
    Ok(best_match(&matches, hash, sha1).and_then(|file| version_of(file.mod_id, file)))
}

/// The first returned file that survives both checks.
///
/// Two independent ones, because this path has no live coverage here: the file's own fingerprint
/// says the API agrees with how we computed it (catching a signed/unsigned convention that is
/// wrong, or an answer about some other request), and its SHA-1 says we are looking at our bytes.
/// "Exact match" is the endpoint's claim; these are what make the claim checkable. A file that
/// names no project is not an identity either — `cf:0` would attach its edges to nothing.
fn best_match<'a>(matches: &'a FingerprintMatches, hash: u32, sha1: &str) -> Option<&'a File> {
    for file in matches.exact_matches.iter().filter_map(|f| f.file.as_ref()) {
        if file.mod_id == 0 || file.id == 0 {
            continue;
        }
        if file.file_fingerprint != 0 && !fingerprint_matches(file.file_fingerprint, hash) {
            crate::util::warn(format!(
                "CurseForge returned file {} for fingerprint {hash}, but reports its fingerprint as {}; ignoring it",
                file.id, file.file_fingerprint
            ));
            continue;
        }
        if !match_agrees(file, sha1) {
            crate::util::warn(format!(
                "CurseForge matched file {} by fingerprint, but its SHA-1 is not the one we have; ignoring it",
                file.id
            ));
            continue;
        }
        return Some(file);
    }
    None
}

/// Whether a fingerprint match carries the same bytes we hashed.
fn match_agrees(file: &File, sha1: &str) -> bool {
    file.hashes
        .iter()
        .any(|h| h.algo == 1 && h.value.eq_ignore_ascii_case(sha1))
}

/// Read a project and every file that could matter for `target`.
///
/// The unfiltered first page alone is not enough: a project's newest files can be entirely for a
/// Minecraft version this instance does not run (JEI has thousands of files, and its page 0 is all
/// 26.x). Asking for the target's game version and loader as well costs one more request and is what
/// makes an older-but-current version findable.
pub(crate) async fn project_meta(
    dl: &Downloader,
    key: &str,
    target: Option<&Target>,
) -> Result<CachedProject> {
    let (mod_id, found) = resolve_key(dl, key).await?;
    let project: Mod = match found {
        // A slug lookup already returned the project, so there is nothing left to ask for.
        Some(project) => project,
        None => get(dl, &format!("/mods/{mod_id}")).await?,
    };

    if project.id != mod_id
        || project.game_id != Some(GAME_MINECRAFT)
        || project.is_available != Some(true)
    {
        anyhow::bail!("CurseForge project identity, game, or availability does not match");
    }
    if dl.curseforge.route == Route::Mirror {
        validate_mirror_project(mod_id, &project)?;
    }
    let mut files: Vec<File> =
        get(dl, &format!("/mods/{mod_id}/files?pageSize=50&index=0")).await?;
    if let Some(target) = target {
        let scoped = |loader: Option<u32>| {
            let mut query = format!(
                "/mods/{mod_id}/files?pageSize=50&index=0&gameVersion={}",
                crate::mc::modrinth::urlencode(&target.minecraft)
            );
            if let Some(loader) = loader {
                query.push_str(&format!("&modLoaderType={loader}"));
            }
            query
        };
        let mut queries = vec![scoped(None)];
        if let Some(loader) = loader_type(&target.loader) {
            // Both are asked for: the loader-filtered one is what the resolution wants, and the
            // loader-less one is what lets a refusal say "there is a 1.21.1 file, it is just not
            // for your loader" instead of "no version supports 1.21.1".
            queries.push(scoped(Some(loader)));
        }
        for query in queries {
            match get::<Vec<File>>(dl, &query).await {
                Ok(scoped) => {
                    for file in scoped {
                        if !files.iter().any(|known| known.id == file.id) {
                            files.push(file);
                        }
                    }
                }
                // The unfiltered page is already in hand, so a failed narrowing is a lost extra, not
                // a failed read — but silence about it would be a lie about how much was asked for.
                Err(e) => crate::util::warn(format!(
                    "could not narrow {key} to minecraft {}: {e:#}",
                    target.minecraft
                )),
            }
        }
    }

    let versions: Vec<Version> = files
        .iter()
        .filter(|file| file.mod_id == project.id && file.game_id == Some(GAME_MINECRAFT))
        .filter_map(|file| {
            let mut version = version_of(project.id, file)?;
            if project.allow_mod_distribution == Some(false) || file.is_available != Some(true) {
                version.files[0].url.clear();
            }
            Some(version)
        })
        .collect();
    Ok(CachedProject::from_parts(
        &Project {
            id: qualify(SourceId::CurseForge, &project.id.to_string()),
            slug: slug_of(&project, mod_id),
            title: project.name.clone(),
            project_type: project_type(project.class_id),
            // CurseForge states the side per file, not per project; an absent token is unknown.
            client_side: "unknown".to_string(),
            server_side: "unknown".to_string(),
        },
        versions,
    ))
}

/// The numeric mod id behind `cf:238222`, or the project a slug like `cf:jei` names.
///
/// Both forms are accepted because a user knows one or the other. The lookup requires the slug to
/// match exactly: if the API ever ignores the filter it was sent, the response would be a list of
/// popular mods, and picking the first one would silently resolve the wrong project.
async fn resolve_key(dl: &Downloader, key: &str) -> Result<(u32, Option<Mod>)> {
    let raw = raw_key(key);
    if let Some(id) = parse_id(&raw) {
        return Ok((id, None));
    }
    let slug = raw.trim();
    if slug.is_empty() {
        anyhow::bail!("'{key}' names no CurseForge project (use cf:<id> or cf:<slug>)");
    }
    let found: Vec<Mod> = get(
        dl,
        &format!(
            "/mods/search?gameId={GAME_MINECRAFT}&slug={}&pageSize=10",
            crate::mc::modrinth::urlencode(slug)
        ),
    )
    .await?;
    match found
        .into_iter()
        .find(|project| project.slug.eq_ignore_ascii_case(slug))
    {
        Some(project) => Ok((project.id, Some(project))),
        None => anyhow::bail!("no CurseForge project has the slug '{slug}' (use cf:<id>)"),
    }
}

/// The key without its registry prefix.
fn raw_key(key: &str) -> String {
    let (_, raw) = crate::mc::source::parse_project(key);
    raw.strip_prefix("cf:").unwrap_or(&raw).to_string()
}

/// A numeric key is the id itself; anything else has to be looked up.
fn parse_id(raw: &str) -> Option<u32> {
    raw.trim().parse::<u32>().ok()
}

/// A slug to show a human. CurseForge slugs are optional in its responses, and inventing one from
/// the title would be guessing: the id is what actually identifies it.
fn slug_of(project: &Mod, mod_id: u32) -> String {
    match project.slug.trim().is_empty() {
        true => mod_id.to_string(),
        false => project.slug.clone(),
    }
}

/// CurseForge class ids: 6 mods, 12 resource packs, 6552 shaders, everything else unknown to us.
fn project_type(class_id: Option<u32>) -> String {
    match class_id {
        Some(12) => "resourcepack".to_string(),
        Some(6552) => "shader".to_string(),
        _ => "mod".to_string(),
    }
}

/// The CurseForge loader enum for a loader name, when its vocabulary has one.
fn loader_type(loader: &str) -> Option<u32> {
    match loader.to_ascii_lowercase().as_str() {
        "forge" => Some(1),
        "cauldron" => Some(2),
        "liteloader" => Some(3),
        "fabric" => Some(4),
        "optifine" => Some(5),
        "quilt" => Some(6),
        "neoforge" => Some(7),
        // An unknown loader narrows nothing rather than narrowing to the wrong thing.
        _ => None,
    }
}

/// A GET that unwraps CurseForge's `{"data": …}` envelope.
///
/// The envelope is unwrapped once, here, so callers name the payload type rather than the wrapper:
/// the shape mistake that double-wrapping invites is exactly what a live call found.
async fn get<T: for<'de> Deserialize<'de>>(dl: &Downloader, path: &str) -> Result<T> {
    let text = dl.curseforge_json(path, None).await?;
    let envelope: Envelope<T> =
        serde_json::from_str(&text).with_context(|| format!("解析 CurseForge 响应失败: {path}"))?;
    Ok(envelope.data)
}

/// A POST with a JSON body, for the one endpoint that takes its input as a request rather than a
/// path: a set of fingerprints.
async fn post<T: for<'de> Deserialize<'de>>(
    dl: &Downloader,
    path: &str,
    body: &serde_json::Value,
) -> Result<T> {
    let text = dl.curseforge_json(path, Some(body)).await?;
    let envelope: Envelope<T> =
        serde_json::from_str(&text).with_context(|| format!("解析 CurseForge 响应失败: {path}"))?;
    Ok(envelope.data)
}

fn valid_sha1(hash: &str) -> bool {
    hash.len() == 40 && hash.bytes().all(|b| b.is_ascii_hexdigit())
}

fn validate_mirror_project(project_id: u32, project: &Mod) -> Result<()> {
    sources::validate_mcim_project(
        project_id,
        DistributionPermission {
            id: project.id,
            game_id: project.game_id.unwrap_or_default(),
            is_available: project.is_available,
            allow_mod_distribution: project.allow_mod_distribution,
            checked_at: project.checked_at.as_deref(),
            sync_at: project.sync_at.as_deref(),
        },
        Utc::now(),
    )?;
    Ok(())
}

fn validate_locked_file(project_id: u32, file_id: u32, sha1: &str, file: &File) -> Result<()> {
    if file.mod_id != project_id
        || file.id != file_id
        || file.game_id != Some(GAME_MINECRAFT)
        || file.is_available != Some(true)
        || file.file_name.trim().is_empty()
        || !valid_sha1(sha1)
        || !file.hashes.iter().any(|hash| {
            hash.algo == 1 && valid_sha1(&hash.value) && hash.value.eq_ignore_ascii_case(sha1)
        })
    {
        anyhow::bail!(
            "CurseForge file identity, game, availability, filename, or SHA-1 does not match locked artifact"
        );
    }
    Ok(())
}

pub(crate) async fn resolve_locked_download(
    dl: &Downloader,
    project: &str,
    version_id: &str,
    _locked_url: &str,
    sha1: &str,
) -> Result<String> {
    let (source, qualified) = crate::mc::source::parse_project(project);
    if source != SourceId::CurseForge {
        anyhow::bail!("expected a qualified CurseForge project");
    }
    let project_id = qualified
        .strip_prefix("cf:")
        .and_then(|s| s.parse::<u32>().ok())
        .filter(|id| *id > 0)
        .context("CurseForge lock must name a numeric project ID")?;
    let file_id = version_id
        .parse::<u32>()
        .ok()
        .filter(|id| *id > 0)
        .context("CurseForge lock must name a numeric file ID")?;
    let project: Mod = get(dl, &format!("/mods/{project_id}")).await?;
    if project.id != project_id
        || project.game_id != Some(GAME_MINECRAFT)
        || project.is_available != Some(true)
        || project.allow_mod_distribution == Some(false)
    {
        anyhow::bail!(
            "CurseForge project is unavailable or does not permit third-party distribution"
        );
    }
    if dl.curseforge.route == Route::Mirror {
        validate_mirror_project(project_id, &project)?;
    }
    let file: File = get(dl, &format!("/mods/{project_id}/files/{file_id}")).await?;
    validate_locked_file(project_id, file_id, sha1, &file)?;
    if dl.curseforge.route == Route::Mirror {
        sources::cached_time(file.sync_at.as_deref(), Utc::now())?;
        let url = file
            .download_url
            .as_deref()
            .filter(|u| !u.is_empty())
            .context("MCIM has no permitted download URL")?;
        return sources::mcim_download_url(url, file_id, &file.file_name);
    }
    let url = match file.download_url.filter(|url| !url.is_empty()) {
        Some(url) => url,
        None => get::<Option<String>>(
            dl,
            &format!("/mods/{project_id}/files/{file_id}/download-url"),
        )
        .await?
        .filter(|url| !url.is_empty())
        .context("CurseForge did not authorize a download URL")?,
    };
    let parsed = reqwest::Url::parse(&url)?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        anyhow::bail!("CurseForge returned an invalid HTTPS download URL");
    }
    Ok(url)
}

/// One published file as a candidate the resolver can weigh.
///
/// `None` when the file carries no SHA-1: without a hash it cannot be verified or locked, so it is
/// not a candidate rather than a candidate that cannot be installed.
fn version_of(mod_id: u32, file: &File) -> Option<Version> {
    if file.mod_id != mod_id || file.id == 0 || mod_id == 0 {
        return None;
    }
    let sha1 = file
        .hashes
        .iter()
        .find(|h| h.algo == 1 && valid_sha1(&h.value))?
        .value
        .clone();
    let mut hashes = std::collections::BTreeMap::new();
    hashes.insert("sha1".to_string(), sha1);
    if let Some(md5) = file.hashes.iter().find(|h| h.algo == 2) {
        hashes.insert("md5".to_string(), md5.value.clone());
    }

    let (game_versions, loaders, environment) = split_versions(&file.game_versions);
    let mut name = file.display_name.trim().to_string();
    if name.is_empty() {
        name = file.file_name.clone();
    }
    // CurseForge publishes no version number. The display name is what a human and a pack manifest
    // both call the version, so that is what a requirement is matched against; a file that has none
    // is identified by its id rather than by an empty string.
    let version_number = match name.trim().is_empty() {
        true => file.id.to_string(),
        false => name
            .strip_suffix(".jar")
            .unwrap_or(&name)
            .trim()
            .to_string(),
    };

    Some(Version {
        id: file.id.to_string(),
        project_id: qualify(SourceId::CurseForge, &mod_id.to_string()),
        name: name.clone(),
        version_number,
        version_type: match file.release_type {
            2 => "beta".to_string(),
            3 => "alpha".to_string(),
            _ => "release".to_string(),
        },
        game_versions,
        loaders,
        environment,
        files: vec![VersionFile {
            url: file.download_url.clone().unwrap_or_default(),
            filename: match file.file_name.trim().is_empty() {
                true if !name.trim().is_empty() => format!("{name}.jar"),
                // A file with no name at all still needs one to be installed under, and its id is
                // the only identifier CurseForge always provides.
                true => format!("cf-{}.jar", file.id),
                false => file.file_name.clone(),
            },
            size: file.file_length,
            primary: true,
            hashes,
        }],
        dependencies: file.dependencies.iter().map(dependency_of).collect(),
        date_published: file.file_date.clone(),
    })
}

/// Split CurseForge's one version list into game versions, loaders and the side it runs on.
///
/// Unknown tokens are kept as game versions: guessing that something unfamiliar is a loader would
/// hide a file from the resolver entirely, while keeping it only ever makes it look narrower.
fn split_versions(tokens: &[String]) -> (Vec<String>, Vec<String>, String) {
    let mut game_versions = Vec::new();
    let mut loaders = Vec::new();
    let mut client = false;
    let mut server = false;
    for token in tokens {
        let lower = token.to_ascii_lowercase();
        match lower.as_str() {
            "client" => client = true,
            "server" => server = true,
            _ if LOADERS.contains(&lower.as_str()) => loaders.push(lower),
            _ => game_versions.push(token.clone()),
        }
    }
    let environment = match (client, server) {
        (true, true) => "client_and_server",
        (true, false) => "client_only",
        (false, true) => "server_only",
        // No side token at all: say nothing rather than picking a side for it.
        (false, false) => "",
    };
    (game_versions, loaders, environment.to_string())
}

/// A file dependency as the shared edge vocabulary spells it.
///
/// The project id is qualified, so a CurseForge dependency of a CurseForge mod is read back from
/// CurseForge and cannot be mistaken for a Modrinth project that happens to share the number.
fn dependency_of(dep: &FileDependency) -> Dependency {
    Dependency {
        project_id: Some(qualify(SourceId::CurseForge, &dep.mod_id.to_string())),
        version_id: None,
        dependency_type: match dep.relation_type {
            1 | 6 => "embedded",
            2 | 4 => "optional",
            3 => "required",
            5 => "incompatible",
            _ => "optional",
        }
        .to_string(),
    }
}

/// Whether a file may be installed by a third party at all is not modelled here: a file whose
/// distribution is disabled can still be *locked* and still says something useful ("only its
/// author's launcher may fetch this"), and the empty URL the mapping produces is how the rest of
/// the tool learns that.
#[cfg(test)]
mod tests {
    use super::*;

    fn file_json() -> &'static str {
        r#"{
            "id": 9027820,
            "modId": 238222,
            "displayName": "jei-1.21.1-fabric-19.21.0.247",
            "fileName": "jei-1.21.1-fabric-19.21.0.247.jar",
            "releaseType": 1,
            "hashes": [{"value": "abcdef0123456789abcdef0123456789abcdef01", "algo": 1}, {"value": "def456", "algo": 2}],
            "fileDate": "2026-02-01T00:00:00Z",
            "fileLength": 1234567,
            "downloadUrl": "https://edge.forgecdn.net/files/9027/820/jei.jar",
            "gameVersions": ["1.21.1", "Fabric", "Client"],
            "dependencies": [{"modId": 306612, "relationType": 3}, {"modId": 238086, "relationType": 5}]
        }"#
    }

    fn mod_json() -> &'static str {
        r#"{"id": 238222, "name": "Just Enough Items", "slug": "jei", "classId": 6, "allowModDistribution": true}"#
    }

    #[test]
    fn a_fingerprint_matches_the_reference_implementation() {
        // The fixture vectors from meza/curseforge-fingerprint (its index.test.ts against
        // src/addon/fingerprint.cpp, the C++ CurseForge uses). Both values sit above 2^31, so they
        // pin the unsigned convention down at the same time.
        let cases: [(&[u8], u32); 2] = [
            (b"# This is the first test file\n", 3608199863),
            (b"# This is the second test file\n", 3493718775),
        ];
        for (input, expected) in cases {
            assert_eq!(
                file_fingerprint(input),
                expected,
                "{:?}",
                String::from_utf8_lossy(input)
            );
            assert!(expected > 2_147_483_647, "the vector is in the high half");
        }
    }

    #[test]
    fn whitespace_does_not_change_a_fingerprint() {
        // CurseForge skips whitespace bytes before hashing, which is why a fingerprint survives
        // re-spacing. Missing that step is what made every lookup answer "no match".
        assert_eq!(
            file_fingerprint(b"abc def\tghi\njkl\rmno"),
            file_fingerprint(b"abcdefghijklmno")
        );
        // A real byte change still changes it.
        assert_ne!(
            file_fingerprint(b"abc def\tghi\njkl\rmno"),
            file_fingerprint(b"abc def\tghi\njkl\rmnp")
        );
    }

    #[test]
    fn a_fingerprint_is_sent_unsigned_even_though_it_can_be_read_signed() {
        // Both fixture vectors are above 2^31, and the API reports such values as large positive
        // numbers: asking with the signed reinterpretation asks about a file that does not exist.
        let hash = file_fingerprint(b"# This is the first test file\n");
        assert!(hash > 2_147_483_647, "the sample must be in the high half");
        let body = fingerprints_body(hash);
        assert_eq!(
            body["fingerprints"][0].as_i64(),
            Some(i64::from(hash)),
            "sent unsigned: {body}"
        );
        // Reading is the tolerant direction: older tooling spells the same hash negative.
        assert!(fingerprint_matches(3608199863, hash));
        assert!(fingerprint_matches(3608199863 - 4_294_967_296, hash));
        assert!(!fingerprint_matches(0, hash));
    }

    #[test]
    fn a_fingerprint_match_is_only_trusted_when_the_bytes_agree() {
        let file: File = serde_json::from_str(file_json()).unwrap();
        assert!(
            match_agrees(&file, "ABCDEF0123456789ABCDEF0123456789ABCDEF01"),
            "hash comparison ignores case"
        );
        assert!(
            !match_agrees(&file, "something-else"),
            "an exact-match claim that does not hold must not rename a jar"
        );
        let no_hashes: File =
            serde_json::from_str(r#"{"id": 1, "modId": 2, "hashes": []}"#).unwrap();
        assert!(!match_agrees(
            &no_hashes,
            "abcdef0123456789abcdef0123456789abcdef01"
        ));
    }

    #[test]
    fn a_file_becomes_a_candidate_the_resolver_can_weigh() {
        let file: File = serde_json::from_str(file_json()).unwrap();
        let project: Mod = serde_json::from_str(mod_json()).unwrap();

        let version = version_of(project.id, &file).expect("a hashed file is a candidate");

        assert_eq!(version.id, "9027820");
        assert_eq!(
            version.project_id, "cf:238222",
            "the project id says which registry it came from"
        );
        assert_eq!(
            version.version_number, "jei-1.21.1-fabric-19.21.0.247",
            "CurseForge has no version number: the display name is what ranges match"
        );
        assert_eq!(version.version_type, "release");
        assert_eq!(version.game_versions, vec!["1.21.1"]);
        assert_eq!(version.loaders, vec!["fabric"]);
        assert_eq!(
            version.environment, "client_only",
            "the side arrives as a game version token"
        );
        assert_eq!(
            version.files[0].hashes["sha1"],
            "abcdef0123456789abcdef0123456789abcdef01"
        );
        assert_eq!(version.files[0].hashes["md5"], "def456");
        assert_eq!(version.files[0].size, 1234567);
        assert_eq!(
            version.files[0].url, "https://edge.forgecdn.net/files/9027/820/jei.jar",
            "downloads stay pointed at the official CDN"
        );
        assert_eq!(
            version.dependencies[0].project_id.as_deref(),
            Some("cf:306612")
        );
        assert_eq!(version.dependencies[0].dependency_type, "required");
        assert_eq!(version.dependencies[1].dependency_type, "incompatible");
    }

    #[test]
    fn locked_artifact_requires_exact_identity_availability_and_sha1() {
        let sha = "abcdef0123456789abcdef0123456789abcdef01";
        let mut file: File = serde_json::from_str(file_json()).unwrap();
        file.game_id = Some(GAME_MINECRAFT);
        file.is_available = Some(true);
        assert!(validate_locked_file(238222, 9027820, sha, &file).is_ok());
        assert!(validate_locked_file(238223, 9027820, sha, &file).is_err());
        assert!(validate_locked_file(238222, 9027821, sha, &file).is_err());
        assert!(validate_locked_file(238222, 9027820, &"b".repeat(40), &file).is_err());
        file.is_available = Some(false);
        assert!(validate_locked_file(238222, 9027820, sha, &file).is_err());
    }

    #[test]
    fn a_file_without_a_sha1_is_not_a_candidate() {
        let file: File = serde_json::from_str(
            r#"{"id": 1, "modId": 2, "hashes": [{"value": "only-md5", "algo": 2}]}"#,
        )
        .unwrap();
        let project: Mod = serde_json::from_str(mod_json()).unwrap();

        assert!(
            version_of(project.id, &file).is_none(),
            "without a hash it cannot be verified or locked, so it is not installable"
        );
    }

    #[test]
    fn distribution_can_be_disabled_without_losing_the_candidate() {
        let file: File =
            serde_json::from_str(r#"{"id": 7, "modId": 238222, "hashes": [{"value": "abcdef0123456789abcdef0123456789abcdef01", "algo": 1}]}"#)
                .unwrap();
        let project: Mod = serde_json::from_str(mod_json()).unwrap();

        let version = version_of(project.id, &file).expect("still lockable");

        assert_eq!(
            version.files[0].url, "",
            "an empty url is how sync learns it cannot fetch this file"
        );
        assert_eq!(
            version.files[0].filename, "cf-7.jar",
            "a nameless file still needs a stable name to be installed under"
        );
        assert_eq!(
            version.version_number, "7",
            "and its id is the only version-like thing it has"
        );
        assert_eq!(
            version.files[0].hashes["sha1"], "abcdef0123456789abcdef0123456789abcdef01",
            "the hash is what makes it lockable without a download"
        );
    }

    #[test]
    fn unknown_tokens_stay_game_versions_instead_of_disappearing() {
        let tokens = ["1.21.1".to_string(), "SomethingNew".to_string()];
        let (games, loaders, env) = split_versions(&tokens);
        assert_eq!(games, vec!["1.21.1", "SomethingNew"]);
        assert!(loaders.is_empty());
        assert_eq!(env, "", "no side token means no claim about the side");

        let tokens = [
            "1.21.1".to_string(),
            "NeoForge".to_string(),
            "Server".to_string(),
        ];
        let (games, loaders, env) = split_versions(&tokens);
        assert_eq!(games, vec!["1.21.1"]);
        assert_eq!(loaders, vec!["neoforge"]);
        assert_eq!(env, "server_only");
    }

    #[test]
    fn a_loader_only_absence_is_visible_to_a_diagnostic() {
        // The loader-less request is what makes "there is a 1.21.1 file, it is just not for your
        // loader" sayable: the resolver can only report that if it was given the file.
        let file: File = serde_json::from_str(
            r#"{
                "id": 1, "modId": 2, "displayName": "mod-1.21.1-forge-1.0",
                "hashes": [{"value": "abcdef0123456789abcdef0123456789abcdef01", "algo": 1}],
                "gameVersions": ["1.21.1", "Forge"]
            }"#,
        )
        .unwrap();
        let version = version_of(2, &file).unwrap();

        assert_eq!(version.loaders, vec!["forge"]);
        assert_eq!(version.game_versions, vec!["1.21.1"]);
        assert!(
            version.files[0].hashes.contains_key("sha1"),
            "a file for the right game version but the wrong loader is still a candidate"
        );
    }

    #[test]
    fn a_fingerprint_answer_is_parsed_and_checked_before_it_is_trusted() {
        // The response nests the matches under `data.exactMatches`; a snake_case field name here
        // deserializes into an empty list, which would make the whole lookup silently answer
        // "nothing matched" for every file. This test exists because that is exactly what happened.
        let sha = "838b7c00daa5ca1c28bca275e088f0898c851f43";
        let payload = serde_json::json!({
            "data": {
                "exactMatches": [{
                    "id": 238222,
                    "file": {
                        "id": 9027820,
                        "modId": 238222,
                        "displayName": "jei-1.21.1-fabric-19.51.0.418",
                        "fileName": "jei-1.21.1-fabric-19.51.0.418.jar",
                        "hashes": [{"value": sha, "algo": 1}],
                        "fileFingerprint": 1968017924,
                        "gameVersions": ["1.21.1", "Fabric"]
                    }
                }]
            }
        })
        .to_string();
        // Parsed the way `post` parses it: through the envelope, since `exactMatches` lives under
        // `data`. Reading the outer object as the inner type is itself a way to get an empty list.
        let envelope: Envelope<FingerprintMatches> = serde_json::from_str(&payload).unwrap();
        let matches = envelope.data;
        assert_eq!(
            matches.exact_matches.len(),
            1,
            "exactMatches must deserialize"
        );

        let file = best_match(&matches, 1968017924, sha).expect("a verified match is accepted");
        assert_eq!(
            version_of(file.mod_id, file).unwrap().project_id,
            "cf:238222"
        );

        // A different fingerprint, a different hash, or no project at all: each is a reason to
        // keep looking rather than to rename the user's jar.
        assert!(best_match(&matches, 1, sha).is_none());
        assert!(best_match(&matches, 1968017924, "some-other-hash").is_none());
        let nameless = payload.replace("\"modId\":238222", "\"modId\":0");
        let nameless: Envelope<FingerprintMatches> = serde_json::from_str(&nameless).unwrap();
        assert!(
            best_match(&nameless.data, 1968017924, sha).is_none(),
            "a file that names no project is not an identity"
        );
    }

    #[test]
    fn a_numeric_key_is_an_id_and_a_slug_is_looked_up() {
        assert_eq!(parse_id("238222"), Some(238222));
        assert_eq!(parse_id(" 238222 "), Some(238222));
        assert_eq!(
            parse_id("jei"),
            None,
            "a slug has to be resolved, and the lookup insists on an exact slug match"
        );
        assert_eq!(parse_id(""), None);
        assert_eq!(raw_key("cf:238222"), "238222");
        assert_eq!(raw_key("cf:jei"), "jei");
    }

    #[test]
    fn the_project_carries_the_qualified_id_and_the_display_slug() {
        let project: Mod = serde_json::from_str(mod_json()).unwrap();
        let file: File = serde_json::from_str(file_json()).unwrap();
        let entry = CachedProject::from_parts(
            &Project {
                id: qualify(SourceId::CurseForge, &project.id.to_string()),
                slug: slug_of(&project, project.id),
                title: project.name.clone(),
                project_type: project_type(project.class_id),
                client_side: "unknown".to_string(),
                server_side: "unknown".to_string(),
            },
            vec![version_of(project.id, &file).unwrap()],
        );

        assert_eq!(entry.project_id, "cf:238222");
        assert_eq!(entry.slug, "jei");
        assert_eq!(entry.project_type, "mod");
        let candidate = &entry.candidates()[0];
        assert_eq!(candidate.project, "cf:238222");
        assert_eq!(candidate.slug, "jei");
        assert_eq!(candidate.sha1, "abcdef0123456789abcdef0123456789abcdef01");
        assert_eq!(candidate.path, "mods");
    }
}

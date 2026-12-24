use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::net::download::Downloader;

const API_BASE: &str = "https://api.modrinth.com/v2";

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct ModSearchHit {
    pub project_id: String,
    pub slug: String,
    pub title: String,
    pub description: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub categories: Vec<String>,
    #[serde(default)]
    pub downloads: u64,
    #[serde(default)]
    pub follows: u64,
    #[serde(default)]
    pub client_side: String,
    #[serde(default)]
    pub server_side: String,
    #[serde(default)]
    pub versions: Vec<String>,
}

#[derive(Deserialize)]
struct SearchResponse {
    hits: Vec<ModSearchHit>,
}

#[derive(Deserialize)]
pub struct Project {
    pub id: String,
    pub slug: String,
    #[serde(default)]
    pub title: String,
    #[serde(rename = "project_type")]
    pub project_type: String,
    #[serde(default)]
    pub client_side: String,
    #[serde(default)]
    pub server_side: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Version {
    pub id: String,
    #[allow(dead_code)]
    #[serde(rename = "project_id")]
    pub project_id: String,
    pub name: String,
    #[serde(rename = "version_number")]
    pub version_number: String,
    #[serde(rename = "version_type", default)]
    pub version_type: String,
    #[serde(rename = "game_versions")]
    pub game_versions: Vec<String>,
    pub loaders: Vec<String>,
    /// Where this version may run: `client_and_server`, `client_only`, `server_only`, …
    #[serde(default)]
    pub environment: String,
    pub files: Vec<VersionFile>,
    pub dependencies: Vec<Dependency>,
    #[serde(rename = "date_published")]
    pub date_published: String,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct VersionFile {
    pub url: String,
    pub filename: String,
    pub size: i64,
    #[serde(default)]
    pub primary: bool,
    pub hashes: BTreeMap<String, String>,
}

#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct Dependency {
    #[serde(rename = "project_id")]
    pub project_id: Option<String>,
    #[serde(rename = "version_id")]
    pub version_id: Option<String>,
    #[serde(rename = "dependency_type")]
    pub dependency_type: String,
}

pub(crate) async fn get_project(dl: &Downloader, slug_or_id: &str) -> Result<Project> {
    let url = format!("{API_BASE}/project/{}", urlencode(slug_or_id));
    let text = dl.get_text(&url).await?;
    let p: Project = serde_json::from_str(&text)
        .with_context(|| format!("Modrinth project not found: {slug_or_id}"))?;
    Ok(p)
}

pub(crate) async fn get_versions(
    dl: &Downloader,
    project_id: &str,
    loader: &str,
    mc_version: &str,
    project_type: &str,
) -> Result<Vec<Version>> {
    // Changelogs dominate a version list and nothing here reads them. An unfiltered call is the
    // index's business (`mc/index.rs`), so filters are only added when given.
    let mut params = vec!["include_changelog=false".to_string()];
    if project_type == "mod" && loader != "none" && !loader.is_empty() {
        params.push(format!("loaders=%5B%22{}%22%5D", urlencode(loader)));
    }
    if !mc_version.is_empty() {
        params.push(format!(
            "game_versions=%5B%22{}%22%5D",
            urlencode(mc_version)
        ));
    }
    let query = format!("?{}", params.join("&"));
    let url = format!("{API_BASE}/project/{project_id}/version{query}");
    let text = dl.get_text(&url).await?;
    let mut versions: Vec<Version> = serde_json::from_str(&text)?;

    // 兜底降级：如果带过滤返回空，尝试无过滤全量拉取
    if versions.is_empty() && params.len() > 1 {
        let fallback_url =
            format!("{API_BASE}/project/{project_id}/version?include_changelog=false");
        if let Ok(fallback_text) = dl.get_text(&fallback_url).await
            && let Ok(fallback_versions) = serde_json::from_str::<Vec<Version>>(&fallback_text)
        {
            versions = fallback_versions;
        }
    }

    // 最新在前
    versions.sort_by(|a, b| b.date_published.cmp(&a.date_published));
    Ok(versions)
}

/// Which version of which project owns these bytes.
///
/// Modrinth indexes every published file by hash, so a jar the user downloaded by hand can be
/// named from its contents alone — that is what lets it join the dependency graph instead of
/// staying an opaque file. `None` means no project claims the hash, which is a real answer: plenty
/// of jars are built locally, and reporting those as a failure would be a lie.
pub(crate) async fn version_by_hash(dl: &Downloader, sha1: &str) -> Result<Option<Version>> {
    let url = format!("{API_BASE}/version_file/{sha1}?algorithm=sha1");
    let Some(text) = dl.get_text_or_none(&url).await? else {
        return Ok(None);
    };
    let version: Version = serde_json::from_str(&text).context("解析哈希查询响应失败")?;
    Ok(Some(version))
}

/// 按加载器 + 游戏版本过滤，再按范围匹配；优先 release 类型（没有才 beta/alpha）。
/// 只有 mod 类型按实例加载器过滤（shader/resourcepack 的 loader 是 iris 等）
fn pick_version<'a>(
    versions: &'a [Version],
    loader: &str,
    mc_version: &str,
    version_range: &str,
    project_type: &str,
) -> Result<&'a Version> {
    let matched: Vec<&Version> = versions
        .iter()
        .filter(|v| {
            v.game_versions.iter().any(|g| g == mc_version)
                && (project_type != "mod"
                    || loader == "none"
                    || v.loaders.iter().any(|l| l == loader))
        })
        .filter(|v| range_matches(&v.version_number, version_range))
        .collect();
    let v = matched
        .iter()
        .find(|v| v.version_type == "release")
        .or_else(|| matched.first())
        .copied();
    v.with_context(|| no_match_reason(versions, loader, mc_version, version_range, project_type))
}

/// Why nothing matched: name the constraint that actually failed, and what the project does
/// support, instead of repeating the query back at the user.
///
/// The loader and the game version are the two common causes, and they used to collapse into one
/// line: `mcv add apotheosis` (NeoForge/Forge only) and `mcv add botania` (nothing past 1.20.1)
/// printed the same "no matching version found".
fn no_match_reason(
    versions: &[Version],
    loader: &str,
    mc_version: &str,
    version_range: &str,
    project_type: &str,
) -> String {
    // Only mods are loader-specific (shader/resourcepack loaders are things like `iris`).
    let loader_matters = project_type == "mod" && loader != "none";
    let for_loader: Vec<&Version> = versions
        .iter()
        .filter(|v| !loader_matters || v.loaders.iter().any(|l| l == loader))
        .collect();

    if for_loader.is_empty() {
        let loaders = join_unique(versions.iter().flat_map(|v| v.loaders.iter().cloned()), 6);
        return format!("no version for loader {loader} (this project ships: {loaders})");
    }

    let for_mc: Vec<&Version> = for_loader
        .iter()
        .copied()
        .filter(|v| v.game_versions.iter().any(|g| g == mc_version))
        .collect();
    if for_mc.is_empty() {
        // `versions` arrives newest-first, so this lists the most recent support first.
        let supported = join_unique(
            for_loader
                .iter()
                .flat_map(|v| v.game_versions.iter().cloned()),
            6,
        );
        let on_loader = if loader_matters {
            format!(" on {loader}")
        } else {
            String::new()
        };
        return format!(
            "no version for minecraft {mc_version}{on_loader} (available: {supported})"
        );
    }

    let range = version_range.trim();
    if range != "*" && !range.is_empty() {
        let numbers = join_unique(for_mc.iter().map(|v| v.version_number.clone()), 6);
        return format!(
            "no version matches {range} for minecraft {mc_version} (available: {numbers})"
        );
    }
    format!("no version matches minecraft {mc_version}")
}

/// Deduplicated, order-preserving, capped join — keeps an error message short and readable.
fn join_unique(items: impl Iterator<Item = String>, cap: usize) -> String {
    let mut seen = std::collections::HashSet::new();
    let mut out: Vec<String> = Vec::new();
    for item in items {
        if seen.insert(item.clone()) {
            out.push(item);
            if out.len() == cap {
                break;
            }
        }
    }
    if out.is_empty() {
        "none".to_string()
    } else {
        out.join(", ")
    }
}

/// Prefix matching for `mcv.toml` declarations and registry hints.
///
/// The algebra itself lives in [`crate::mc::verreq`], so the resolver, the jar reader and this
/// keep answering the same way; the name is the one the registry code has always used.
pub fn range_matches(version_number: &str, range: &str) -> bool {
    crate::mc::verreq::satisfies(crate::mc::verreq::Dialect::Prefix, range, version_number)
        == crate::mc::verreq::Truth::Satisfied
}

pub async fn search_mods(
    dl: &Downloader,
    query: &str,
    loader: Option<&str>,
    mc_version: Option<&str>,
    limit: usize,
) -> Result<Vec<ModSearchHit>> {
    let mut facets = vec![vec!["project_type:mod".to_string()]];
    if let Some(l) = loader
        && l != "none"
        && !l.is_empty()
    {
        facets.push(vec![format!("categories:{l}")]);
    }
    if let Some(mc) = mc_version
        && !mc.is_empty()
    {
        facets.push(vec![format!("versions:{mc}")]);
    }

    let facets_json = serde_json::to_string(&facets)?;
    let url = format!(
        "{API_BASE}/search?query={}&limit={}&facets={}",
        urlencode(query),
        limit.clamp(1, 100),
        urlencode(&facets_json)
    );
    let text = dl.get_text(&url).await?;
    let resp: SearchResponse = serde_json::from_str(&text).context("解析搜索响应失败")?;
    Ok(resp.hits)
}

/// Dependencies declared by a project's latest version matching the given loader and game
/// version — the same set `add` would install, including each entry's required/optional type.
///
/// The `/project/{id}/dependencies` endpoint returns related projects without dependency
/// types, so the version endpoint is the authoritative source for previewing an install.
pub async fn latest_version_dependencies(
    dl: &Downloader,
    project: &str,
    loader: &str,
    mc_version: &str,
) -> Result<Vec<Dependency>> {
    let proj = get_project(dl, project).await?;
    let versions = get_versions(dl, &proj.id, loader, mc_version, &proj.project_type).await?;
    let v = pick_version(&versions, loader, mc_version, "*", &proj.project_type)?;
    Ok(v.dependencies.clone())
}

/// Bulk project lookup, chunked to the API's practical limit of 50 ids per request.
pub async fn projects_by_ids(dl: &Downloader, ids: &[String]) -> Result<Vec<Project>> {
    let mut out = Vec::new();
    let unique: Vec<String> = {
        let mut v: Vec<String> = ids.iter().filter(|i| !i.is_empty()).cloned().collect();
        v.sort();
        v.dedup();
        v
    };
    for chunk in unique.chunks(50) {
        let list = serde_json::to_string(chunk)?;
        let url = format!("{API_BASE}/projects?ids={}", urlencode(&list));
        let text = dl.get_text(&url).await?;
        let projects: Vec<Project> =
            serde_json::from_str(&text).context("failed to parse project lookup")?;
        out.extend(projects);
    }
    Ok(out)
}

/// Modrinth project_type → 实例内目录
pub(crate) fn mod_dir(project_type: &str) -> &'static str {
    match project_type {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        _ => "mods",
    }
}

pub(crate) fn urlencode(s: &str) -> String {
    // 只编码非字母数字字符（slug 一般安全）
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_range_matches() {
        assert!(range_matches("0.116.17+1.21.1", "*"));
        assert!(range_matches("0.116.17+1.21.1", "0.116"));
        assert!(range_matches("0.116.17+1.21.1", "0.116.17"));
        assert!(range_matches("mc1.21.1-0.8.13-fabric", "0.8"));
        assert!(range_matches("mc1.21.1-0.8.13-fabric", "0.8.13"));
        assert!(range_matches("fabric-1.21.1-26.5.0", "26.5"));
        assert!(range_matches("v2.1.0", "2.1"));
        assert!(range_matches("v2.1.0", "v2.1"));
        assert!(range_matches("2.1.0", "v2.1"));
        assert!(range_matches("1.11.2", "1.11"));
        assert!(!range_matches("1.11.2", "2.0"));
        assert!(!range_matches("mc1.21.1-0.8.13-fabric", "0.9"));
    }

    fn ver(number: &str, mc: &[&str], loaders: &[&str], published: &str) -> Version {
        Version {
            id: format!("v-{number}"),
            project_id: "proj".to_string(),
            name: number.to_string(),
            version_number: number.to_string(),
            version_type: "release".to_string(),
            game_versions: mc.iter().map(|s| s.to_string()).collect(),
            loaders: loaders.iter().map(|s| s.to_string()).collect(),
            environment: String::new(),
            files: Vec::new(),
            dependencies: Vec::new(),
            date_published: published.to_string(),
        }
    }

    #[test]
    fn no_match_reason_names_the_failing_loader() {
        let versions = vec![ver(
            "1.0",
            &["1.21.1"],
            &["neoforge", "forge"],
            "2026-01-01",
        )];

        let msg = no_match_reason(&versions, "fabric", "1.21.1", "*", "mod");

        assert!(msg.contains("no version for loader fabric"), "{msg}");
        assert!(msg.contains("neoforge"), "{msg}");
    }

    #[test]
    fn no_match_reason_names_the_supported_game_versions_newest_first() {
        let versions = vec![
            ver("0.9", &["1.20.1"], &["fabric"], "2026-02-01"),
            ver("0.8", &["1.19.2", "1.20.1"], &["fabric"], "2026-01-01"),
        ];

        let msg = no_match_reason(&versions, "fabric", "1.21.1", "*", "mod");

        assert!(
            msg.contains("no version for minecraft 1.21.1 on fabric"),
            "{msg}"
        );
        assert!(
            msg.find("1.20.1") < msg.find("1.19.2"),
            "the newest support is listed first: {msg}"
        );
    }

    #[test]
    fn no_match_reason_names_the_available_versions_when_a_range_fails() {
        let versions = vec![
            ver("0.9", &["1.21.1"], &["fabric"], "2026-02-01"),
            ver("0.6", &["1.21.1"], &["fabric"], "2026-01-01"),
        ];

        let msg = no_match_reason(&versions, "fabric", "1.21.1", "0.5", "mod");

        assert!(msg.contains("no version matches 0.5"), "{msg}");
        assert!(msg.contains("0.9"), "{msg}");
    }

    #[test]
    fn no_match_reason_ignores_the_loader_for_non_mods() {
        let versions = vec![ver("1.0", &["1.21.1"], &["iris"], "2026-01-01")];

        let msg = no_match_reason(&versions, "fabric", "1.20.1", "*", "shader");

        assert!(msg.contains("no version for minecraft 1.20.1"), "{msg}");
        assert!(
            !msg.contains("on fabric"),
            "a shader's loader field is irrelevant: {msg}"
        );
    }
}

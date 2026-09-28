use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::core::lock::LockedMod;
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

#[derive(Deserialize, Clone)]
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
    pub files: Vec<VersionFile>,
    pub dependencies: Vec<Dependency>,
    #[serde(rename = "date_published")]
    pub date_published: String,
}

#[derive(Deserialize, Clone)]
pub struct VersionFile {
    pub url: String,
    pub filename: String,
    pub size: i64,
    #[serde(default)]
    pub primary: bool,
    pub hashes: BTreeMap<String, String>,
}

#[derive(Deserialize, Clone)]
pub struct Dependency {
    #[serde(rename = "project_id")]
    pub project_id: Option<String>,
    #[serde(rename = "version_id")]
    pub version_id: Option<String>,
    #[serde(rename = "dependency_type")]
    pub dependency_type: String,
}

/// 解析结果：一个直接声明 + 若干传递依赖
pub struct ResolvedMod {
    pub declared: LockedMod,
    pub transitive: Vec<LockedMod>,
}

struct QueueItem {
    target: String, // slug 或 project_id
    range: String,
    exact_version_id: Option<String>,
}

/// Resolve mod: query project -> filter by loader/game_version -> match range -> recursively resolve required dependencies
pub async fn resolve(
    dl: &Downloader,
    slug: &str,
    loader: &str,
    mc_version: &str,
    version_range: &str,
) -> Result<ResolvedMod> {
    let mut visited_projects = std::collections::HashSet::new();
    let mut transitive = Vec::new();
    let mut queue = std::collections::VecDeque::from([QueueItem {
        target: slug.to_string(),
        range: version_range.to_string(),
        exact_version_id: None,
    }]);
    let mut declared: Option<LockedMod> = None;

    while let Some(item) = queue.pop_front() {
        if visited_projects.contains(&item.target) {
            continue;
        }

        let project = match get_project(dl, &item.target).await {
            Ok(p) => p,
            Err(e) => {
                if declared.is_some() {
                    crate::util::warn(format!(
                        "failed to resolve transitive dependency '{}', skipping: {e:#}",
                        item.target
                    ));
                    continue;
                } else {
                    return Err(e);
                }
            }
        };

        if visited_projects.contains(&project.id) || visited_projects.contains(&project.slug) {
            continue;
        }
        visited_projects.insert(project.id.clone());
        visited_projects.insert(project.slug.clone());

        let (version, deps) = if let Some(vid) = item.exact_version_id {
            let v = get_version_by_id(dl, &vid).await?;
            let deps = v.dependencies.clone();
            (v, deps)
        } else {
            let versions =
                get_versions(dl, &project.id, loader, mc_version, &project.project_type).await?;
            let v = pick_version(
                &versions,
                loader,
                mc_version,
                &item.range,
                &project.project_type,
            )?;
            let deps = v.dependencies.clone();
            (v.clone(), deps)
        };

        let file = version
            .files
            .iter()
            .find(|f| f.primary)
            .or_else(|| version.files.first())
            .context("version has no downloadable files")?;
        let sha1 = file
            .hashes
            .get("sha1")
            .context("file is missing sha1 checksum")?
            .clone();
        let mut child_targets = Vec::new();
        for dep in deps {
            if dep.dependency_type != "required" {
                continue;
            }
            let Some(dep_project_id) = dep.project_id else {
                continue;
            };
            child_targets.push(dep_project_id.clone());
            if visited_projects.contains(&dep_project_id) {
                continue;
            }
            queue.push_back(QueueItem {
                target: dep_project_id,
                range: "*".to_string(),
                exact_version_id: dep.version_id,
            });
        }

        let side = match (project.client_side.as_str(), project.server_side.as_str()) {
            ("unsupported", _) => "server",
            (_, "unsupported") => "client",
            _ => "both",
        };

        let locked = LockedMod {
            slug: project.slug.clone(),
            project_id: project.id.clone(),
            version_id: version.id.clone(),
            name: version.name.clone(),
            filename: file.filename.clone(),
            sha1,
            url: file.url.clone(),
            size: file.size,
            path: mod_dir(&project.project_type).to_string(),
            declared: false,
            dependencies: child_targets,
            side: side.to_string(),
        };

        if declared.is_none() {
            declared = Some(locked);
        } else {
            transitive.push(locked);
        }
    }

    // Build project_id -> slug map
    let mut id_to_slug = std::collections::HashMap::new();
    if let Some(d) = &declared {
        id_to_slug.insert(d.project_id.clone(), d.slug.clone());
        id_to_slug.insert(d.slug.clone(), d.slug.clone());
    }
    for t in &transitive {
        id_to_slug.insert(t.project_id.clone(), t.slug.clone());
        id_to_slug.insert(t.slug.clone(), t.slug.clone());
    }

    // Map dependency targets to canonical slugs
    if let Some(d) = &mut declared {
        d.dependencies = d
            .dependencies
            .iter()
            .map(|target| id_to_slug.get(target).unwrap_or(target).clone())
            .collect();
        d.dependencies.dedup();
    }
    for t in &mut transitive {
        t.dependencies = t
            .dependencies
            .iter()
            .map(|target| id_to_slug.get(target).unwrap_or(target).clone())
            .collect();
        t.dependencies.dedup();
    }

    Ok(ResolvedMod {
        declared: declared.context("resolution returned empty result")?,
        transitive,
    })
}

async fn get_version_by_id(dl: &Downloader, vid: &str) -> Result<Version> {
    let url = format!("{API_BASE}/version/{vid}");
    let text = dl.get_text(&url).await?;
    let version: Version =
        serde_json::from_str(&text).with_context(|| format!("获取指定版本失败: {vid}"))?;
    Ok(version)
}

async fn get_project(dl: &Downloader, slug_or_id: &str) -> Result<Project> {
    let url = format!("{API_BASE}/project/{}", urlencode(slug_or_id));
    let text = dl.get_text(&url).await?;
    let p: Project = serde_json::from_str(&text)
        .with_context(|| format!("Modrinth project not found: {slug_or_id}"))?;
    Ok(p)
}

async fn get_versions(
    dl: &Downloader,
    project_id: &str,
    loader: &str,
    mc_version: &str,
    project_type: &str,
) -> Result<Vec<Version>> {
    let mut params = Vec::new();
    if project_type == "mod" && loader != "none" {
        params.push(format!("loaders=%5B%22{}%22%5D", urlencode(loader)));
    }
    if !mc_version.is_empty() {
        params.push(format!(
            "game_versions=%5B%22{}%22%5D",
            urlencode(mc_version)
        ));
    }
    let query = if params.is_empty() {
        String::new()
    } else {
        format!("?{}", params.join("&"))
    };
    let url = format!("{API_BASE}/project/{project_id}/version{query}");
    let text = dl.get_text(&url).await?;
    let mut versions: Vec<Version> = serde_json::from_str(&text)?;

    // 兜底降级：如果带过滤返回空，尝试无过滤全量拉取
    if versions.is_empty() && !params.is_empty() {
        let fallback_url = format!("{API_BASE}/project/{project_id}/version");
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
    v.with_context(|| {
        format!(
            "no matching version found (mc={mc_version}, loader={loader}, range={version_range})"
        )
    })
}

pub fn range_matches(version_number: &str, range: &str) -> bool {
    let range = range.trim();
    if range == "*" || range.is_empty() {
        return true;
    }
    let clean_range = range
        .strip_prefix('v')
        .or_else(|| range.strip_prefix('V'))
        .unwrap_or(range);

    // 1. 直接匹配
    if version_number.starts_with(range) || version_number.starts_with(clean_range) {
        return true;
    }
    let clean_vn = version_number
        .strip_prefix('v')
        .or_else(|| version_number.strip_prefix('V'))
        .unwrap_or(version_number);
    if clean_vn.starts_with(range) || clean_vn.starts_with(clean_range) {
        return true;
    }

    // 2. 按常见分隔符切分 tokens 匹配各语义段
    // 例如: "mc1.21.1-0.8.13-fabric" -> ["mc1.21.1", "0.8.13", "fabric"]
    // "fabric-1.21.1-26.5.0" -> ["fabric", "1.21.1", "26.5.0"]
    // "0.116.17+1.21.1" -> ["0.116.17", "1.21.1"]
    for token in version_number.split(['-', '+', '_']) {
        let t = token.trim();
        let clean_t = t
            .strip_prefix('v')
            .or_else(|| t.strip_prefix('V'))
            .unwrap_or(t);
        let clean_t = clean_t.strip_prefix("mc").unwrap_or(clean_t);
        if clean_t.starts_with(clean_range) || clean_t.starts_with(range) {
            return true;
        }
    }

    false
}

/// Newest version matching a declared range, within the loader/game-version filter.
///
/// The range has to be honored: `mcv update --check` used to ask for the newest release
/// overall, so a mod pinned to `0.5` was reported as outdated forever while `mcv update`
/// (which does respect the range) kept saying everything was up to date.
pub async fn latest_matching(
    dl: &Downloader,
    slug: &str,
    loader: &str,
    mc_version: &str,
    version_range: &str,
) -> Result<String> {
    let project = get_project(dl, slug).await?;
    let versions = get_versions(dl, &project.id, loader, mc_version, &project.project_type).await?;
    let v = pick_version(
        &versions,
        loader,
        mc_version,
        version_range,
        &project.project_type,
    )?;
    Ok(v.id.clone())
}

/// 搜索 Modrinth 上的 Mod（可按 loader 和 mc_version 过滤）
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
fn mod_dir(project_type: &str) -> &'static str {
    match project_type {
        "resourcepack" => "resourcepacks",
        "shader" => "shaderpacks",
        _ => "mods",
    }
}

fn urlencode(s: &str) -> String {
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
}

use std::collections::BTreeMap;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::core::lock::LockedMod;
use crate::net::download::Downloader;

const API_BASE: &str = "https://api.modrinth.com/v2";

#[derive(Deserialize)]
pub struct Project {
    pub id: String,
    pub slug: String,
    #[serde(rename = "project_type")]
    pub project_type: String,
}

#[derive(Deserialize, Clone)]
pub struct Version {
    pub id: String,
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

/// 解析 slug：查项目 → 按加载器/游戏版本过滤 → 匹配版本范围 → 递归 required 依赖。
/// version_range：`*` = 最新；`0.6` = version_number 前缀匹配。
pub async fn resolve(
    dl: &Downloader,
    slug: &str,
    loader: &str,
    mc_version: &str,
    version_range: &str,
) -> Result<ResolvedMod> {
    let mut visited = std::collections::HashSet::new();
    let mut transitive = Vec::new();
    let mut queue =
        std::collections::VecDeque::from([(slug.to_string(), version_range.to_string())]);
    let mut declared: Option<LockedMod> = None;

    while let Some((s, range)) = queue.pop_front() {
        if !visited.insert(s.clone()) {
            continue;
        }
        let (locked, deps) = resolve_single(dl, &s, loader, mc_version, &range).await?;
        if declared.is_none() {
            declared = Some(locked);
        } else {
            transitive.push(locked);
        }
        // 依赖入队：version_id 指定的精确版本直接构建，否则按项目最新解析
        for dep in deps {
            if dep.dependency_type != "required" {
                continue;
            }
            let Some(dep_project_id) = &dep.project_id else {
                continue;
            };
            if let Some(vid) = &dep.version_id {
                let (dl_mod, sub_deps) = resolve_version_id(dl, vid).await?;
                if visited.insert(dl_mod.slug.clone()) {
                    transitive.push(dl_mod);
                    for sd in sub_deps {
                        if sd.dependency_type == "required"
                            && let Some(sp) = &sd.project_id
                        {
                            queue.push_back((sp.clone(), "*".to_string()));
                        }
                    }
                }
            } else {
                queue.push_back((dep_project_id.clone(), "*".to_string()));
            }
        }
    }
    Ok(ResolvedMod {
        declared: declared.context("解析结果为空")?,
        transitive,
    })
}

/// 解析单个项目：返回锁定信息 + 其依赖列表
async fn resolve_single(
    dl: &Downloader,
    slug: &str,
    loader: &str,
    mc_version: &str,
    version_range: &str,
) -> Result<(LockedMod, Vec<Dependency>)> {
    let project = get_project(dl, slug).await?;
    let versions = get_versions(dl, &project.id).await?;
    let version = pick_version(
        &versions,
        loader,
        mc_version,
        version_range,
        &project.project_type,
    )?;
    let file = version
        .files
        .iter()
        .find(|f| f.primary)
        .or_else(|| version.files.first())
        .context("版本没有可下载文件")?;
    let sha1 = file.hashes.get("sha1").context("文件缺少 sha1")?.clone();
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
    };
    Ok((locked, version.dependencies.clone()))
}

/// 按 version_id 精确解析一个依赖
async fn resolve_version_id(dl: &Downloader, vid: &str) -> Result<(LockedMod, Vec<Dependency>)> {
    let dv = dl
        .client
        .get(format!("{API_BASE}/version/{vid}"))
        .send()
        .await?
        .error_for_status()?
        .json::<Version>()
        .await?;
    let p = get_project(dl, &dv.project_id).await?;
    let df = dv
        .files
        .iter()
        .find(|f| f.primary)
        .or_else(|| dv.files.first())
        .context("依赖版本没有文件")?;
    let dsha1 = df.hashes.get("sha1").context("依赖文件缺 sha1")?.clone();
    let locked = LockedMod {
        slug: p.slug.clone(),
        project_id: p.id.clone(),
        version_id: dv.id.clone(),
        name: dv.name.clone(),
        filename: df.filename.clone(),
        sha1: dsha1,
        url: df.url.clone(),
        size: df.size,
        path: mod_dir(&p.project_type).to_string(),
        declared: false,
    };
    Ok((locked, dv.dependencies.clone()))
}

async fn get_project(dl: &Downloader, slug_or_id: &str) -> Result<Project> {
    let url = format!("{API_BASE}/project/{}", urlencode(slug_or_id));
    let text = dl.get_text(&url).await?;
    let p: Project = serde_json::from_str(&text)
        .with_context(|| format!("Modrinth 项目不存在: {slug_or_id}"))?;
    Ok(p)
}

async fn get_versions(dl: &Downloader, project_id: &str) -> Result<Vec<Version>> {
    let url = format!("{API_BASE}/project/{project_id}/version");
    let text = dl.get_text(&url).await?;
    let mut versions: Vec<Version> = serde_json::from_str(&text)?;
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
        format!("没有匹配的版本（mc={mc_version}，loader={loader}，范围={version_range}）")
    })
}

fn range_matches(version_number: &str, range: &str) -> bool {
    if range == "*" {
        return true;
    }
    version_number.starts_with(range)
}

/// 项目最新匹配版本（检查更新用），返回 version_id
pub async fn latest_matching(
    dl: &Downloader,
    slug: &str,
    loader: &str,
    mc_version: &str,
) -> Result<String> {
    let project = get_project(dl, slug).await?;
    let versions = get_versions(dl, &project.id).await?;
    let v = pick_version(&versions, loader, mc_version, "*", &project.project_type)?;
    Ok(v.id.clone())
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

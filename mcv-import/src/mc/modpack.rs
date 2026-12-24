use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::core::config::Config;
use crate::core::instance::{Instance, ModpackSection};
use crate::net::download::{Downloader, Job};

/// Built-in CurseForge API proxy (same as PCL2/HMCL, overridable via config.proxy)
const CURSEFORGE_PROXY: &str = "https://mod.mcimirror.top/curseforge";
const MODRINTH_API: &str = "https://api.modrinth.com/v2";

/// Extract `(project_id, version_id)` from a Modrinth CDN download URL
fn parse_modrinth_url(url: &str) -> (String, String) {
    let Some(rest) = url.split("/data/").nth(1) else {
        return (String::new(), String::new());
    };
    // URL shape: /data/<project_id>/versions/<version_id>/<file>
    let mut parts = rest.split('/');
    let project_id = parts.next().unwrap_or_default().to_string();
    let _versions_segment = parts.next();
    let version_id = parts
        .next()
        .unwrap_or_default()
        .split('%')
        .next()
        .unwrap_or_default()
        .to_string();
    (project_id, version_id)
}

/// Side implied purely by the pack author's declared environment
fn pack_env_side(env: Option<&MrpackEnv>) -> String {
    match env {
        Some(e) => match (e.client.as_deref(), e.server.as_deref()) {
            (Some("unsupported"), _) => "server".to_string(),
            (_, Some("unsupported")) => "client".to_string(),
            _ => "both".to_string(),
        },
        None => "both".to_string(),
    }
}

/// Query Modrinth for authoritative project environment metadata in bulk.
/// Returns project_id -> "both" | "client" | "server".
///
/// Pack metadata alone is unreliable: Fabulously Optimized labels every file
/// `server: required`, yet 36 of its 51 mods are declared server-unsupported by
/// Modrinth itself. Trusting the pack would ship Sodium/Iris to a dedicated server.
async fn resolve_mrpack_sides(
    dl: &Downloader,
    files: &[MrpackFile],
) -> std::collections::HashMap<String, String> {
    let mut out = std::collections::HashMap::new();
    let mut ids: Vec<String> = files
        .iter()
        .filter_map(|f| {
            let (pid, _) = parse_modrinth_url(f.downloads.first()?);
            if pid.is_empty() { None } else { Some(pid) }
        })
        .collect();
    ids.sort();
    ids.dedup();

    for chunk in ids.chunks(50) {
        let list = serde_json::to_string(chunk).unwrap_or_else(|_| "[]".to_string());
        let url = format!("{MODRINTH_API}/projects?ids={}", urlencoding::encode(&list));
        let Ok(text) = dl.get_text(&url).await else {
            continue;
        };
        let Ok(projects) = serde_json::from_str::<Vec<serde_json::Value>>(&text) else {
            continue;
        };
        for p in projects {
            let (Some(id), Some(slug)) = (p["id"].as_str(), p["slug"].as_str()) else {
                continue;
            };
            let client = p["client_side"].as_str().unwrap_or("");
            let server = p["server_side"].as_str().unwrap_or("");
            let side = match (client, server) {
                (_, "unsupported") => "client",
                ("unsupported", _) => "server",
                _ => "both",
            };
            out.insert(id.to_string(), side.to_string());
            out.insert(slug.to_string(), side.to_string());
        }
    }

    out
}

/// Minimal percent-encoding for query values
mod urlencoding {
    pub fn encode(s: &str) -> String {
        let mut out = String::with_capacity(s.len() * 3);
        for b in s.bytes() {
            match b {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    out.push(b as char)
                }
                _ => out.push_str(&format!("%{b:02X}")),
            }
        }
        out
    }
}

#[derive(Deserialize)]
struct MrpackIndex {
    name: String,
    #[serde(rename = "versionId")]
    version_id: String,
    files: Vec<MrpackFile>,
    dependencies: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct MrpackFile {
    path: String,
    hashes: BTreeMap<String, String>,
    #[serde(default)]
    downloads: Vec<String>,
    /// Environment declared by the pack author: { client: required|optional|unsupported, server: ... }
    #[serde(default)]
    env: Option<MrpackEnv>,
}

#[derive(Deserialize)]
struct MrpackEnv {
    #[serde(default)]
    client: Option<String>,
    #[serde(default)]
    server: Option<String>,
}

#[derive(Deserialize)]
struct CurseManifest {
    name: String,
    version: String,
    minecraft: CurseMinecraft,
    files: Vec<CurseFile>,
}

#[derive(Deserialize)]
struct CurseMinecraft {
    version: String,
    #[serde(rename = "modLoaders", default)]
    mod_loaders: Vec<CurseLoader>,
}

#[derive(Deserialize)]
struct CurseLoader {
    id: String,
}

#[derive(Deserialize)]
struct CurseFile {
    #[serde(rename = "projectID")]
    project_id: i64,
    #[serde(rename = "fileID")]
    file_id: i64,
}

/// Install modpack to current directory
pub async fn install_zip(dl: &Downloader, dir: &Path, zip_path: &Path) -> Result<()> {
    if Instance::load(dir).is_ok() {
        bail!("current directory is already an mcv instance, please choose an empty directory");
    }
    let kind = detect_kind(zip_path)?;
    match kind {
        "modrinth" => install_mrpack(dl, dir, zip_path).await,
        "curseforge" => install_curseforge(dl, dir, zip_path).await,
        other => bail!("unsupported modpack format: {other}"),
    }
}

fn detect_kind(zip_path: &Path) -> Result<&'static str> {
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    if zip.by_name("modrinth.index.json").is_ok() {
        Ok("modrinth")
    } else if zip.by_name("manifest.json").is_ok() {
        Ok("curseforge")
    } else {
        bail!("zip archive contains neither modrinth.index.json nor manifest.json")
    }
}

async fn install_mrpack(dl: &Downloader, dir: &Path, zip_path: &Path) -> Result<()> {
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut idx_text = String::new();
    zip.by_name("modrinth.index.json")?
        .read_to_string(&mut idx_text)?;
    let idx: MrpackIndex =
        serde_json::from_str(&idx_text).context("failed to parse modrinth.index.json")?;

    crate::util::info(format!("modpack: {} {}", idx.name, idx.version_id));
    let loader = match idx.dependencies.keys().find(|k| *k != "minecraft") {
        Some(k) => k.clone(),
        None => {
            // A pack without a loader dependency installs as vanilla: say so instead of
            // leaving the user to discover that their mods cannot load.
            crate::util::warn(
                "index declares no mod loader; importing as a vanilla (loader = none) instance",
            );
            "none".to_string()
        }
    };
    let minecraft = idx
        .dependencies
        .get("minecraft")
        .context("index missing minecraft dependency")?
        .clone();
    let loader_clean = match loader.as_str() {
        "fabric-loader" => "fabric",
        "neoforge" => "neoforge",
        "forge" => bail!("Forge modpacks are not yet supported (Fabric/NeoForge only)"),
        "quilt-loader" => bail!("Quilt modpacks are not supported"),
        "none" => "none",
        other => bail!("unknown loader: {other}"),
    };

    let inst = Instance::new(
        idx.name.clone(),
        minecraft.clone(),
        loader_clean.to_string(),
    );
    crate::util::info(format!(
        "created instance (mc={minecraft}, loader={loader_clean})"
    ));

    let mut jobs = Vec::new();
    let mut count = 0usize;
    for f in &idx.files {
        let dest = crate::util::safe_join(dir, &f.path)
            .with_context(|| format!("pack file path '{}' is not a safe relative path", f.path))?;
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = f
            .downloads
            .first()
            .context("file has no download URL")?
            .clone();
        let sha1 = f.hashes.get("sha1").cloned();
        jobs.push(Job { url, dest, sha1 });
        count += 1;
    }
    crate::util::info(format!("downloading {count} files..."));
    dl.download_many(jobs).await?;

    // Only now is the instance real: writing mcv.toml first left a half-installed directory
    // that refused to be re-installed ("already an mcv instance") after a failed download.
    inst.save(dir)?;

    extract_overrides(&mut zip, dir, "overrides")?;

    // Resolve per-mod environment metadata (client-only mods must never reach a dedicated server)
    let sides = resolve_mrpack_sides(dl, &idx.files).await;

    // Generate mcv.lock for mrpack
    let mut lock = crate::core::lock::Lock::load_or_new(dir)?;
    lock.minecraft.id = minecraft.clone();
    for f in &idx.files {
        let filename = f.path.rsplit('/').next().unwrap_or(&f.path).to_string();
        let path = f
            .path
            .trim_end_matches(&filename)
            .trim_end_matches('/')
            .to_string();
        let sha1 = f.hashes.get("sha1").cloned().unwrap_or_default();
        // An index without sha1 is tolerated; carrying Some("") into Job would make the file
        // permanently "corrupt" for verify/sync.
        let url = f.downloads.first().cloned().unwrap_or_default();
        let (project_id, version_id) = parse_modrinth_url(&url);
        let side = sides
            .get(&project_id)
            .cloned()
            .unwrap_or_else(|| pack_env_side(f.env.as_ref()));
        lock.mods.push(crate::core::lock::LockedMod {
            slug: project_id.clone(),
            project_id,
            version_id,
            version_number: String::new(),
            name: filename.clone(),
            filename,
            sha1,
            url,
            size: 0,
            path: if path.is_empty() {
                "mods".to_string()
            } else {
                path
            },
            declared: false,
            dependencies: Vec::new(),
            side,
        });
    }
    let client_only = lock.mods.iter().filter(|m| m.side == "client").count();
    crate::util::info(format!(
        "indexed {} mods ({} client-only, will be excluded from dedicated servers)",
        lock.mods.len(),
        client_only
    ));
    lock.save(dir)?;

    let mut inst = Instance::load(dir)?;
    inst.modpack = Some(ModpackSection {
        source: "modrinth".to_string(),
        name: idx.name.clone(),
        version: idx.version_id.clone(),
    });
    inst.save(dir)?;
    crate::util::info("modpack installation complete.");
    Ok(())
}

async fn install_curseforge(dl: &Downloader, dir: &Path, zip_path: &Path) -> Result<()> {
    let cfg = Config::load()?;
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut manifest_text = String::new();
    zip.by_name("manifest.json")?
        .read_to_string(&mut manifest_text)?;
    let manifest: CurseManifest =
        serde_json::from_str(&manifest_text).context("failed to parse manifest.json")?;

    crate::util::info(format!("modpack: {} {}", manifest.name, manifest.version));
    let loader = manifest
        .minecraft
        .mod_loaders
        .iter()
        .find(|l| l.id.contains("forge") || l.id.contains("neoforge") || l.id.contains("fabric"))
        .map(|l| l.id.clone())
        .unwrap_or_default();
    let loader_clean = match loader.split('-').next() {
        Some("neoforge") => "neoforge",
        Some("forge") => bail!("Forge modpacks are not yet supported (Fabric/NeoForge only)"),
        Some("fabric") => "fabric",
        _ => "none",
    };

    let inst = Instance::new(
        manifest.name.clone(),
        manifest.minecraft.version.clone(),
        loader_clean.to_string(),
    );
    inst.save(dir)?;
    crate::util::info(format!(
        "created instance (mc={}, loader={loader_clean})",
        manifest.minecraft.version
    ));

    let mut jobs = Vec::new();
    for f in &manifest.files {
        let url = curseforge_download_url(dl, &cfg, f.project_id, f.file_id).await?;
        let fallback = format!("{}-{}.jar", f.project_id, f.file_id);
        // The URL comes from the CurseForge API (or a configured proxy): decode first, then
        // keep only the last path component so `%2F..%2F` cannot steer the write path.
        let decoded = url
            .rsplit('/')
            .next()
            .map(percent_decode)
            .unwrap_or_default();
        let filename = crate::util::safe_file_name(&decoded)
            .filter(|n| n.ends_with(".jar"))
            .unwrap_or_else(|| fallback.clone());
        let dest = crate::util::safe_join(&dir.join("mods"), &filename)?;
        jobs.push(Job {
            url,
            dest,
            sha1: None,
        });
    }
    crate::util::info(format!("downloading {} files...", jobs.len()));
    dl.download_many(jobs.clone()).await?;

    extract_overrides(&mut zip, dir, "overrides")?;

    // Generate mcv.lock for CurseForge modpack
    let mut lock = crate::core::lock::Lock::load_or_new(dir)?;
    lock.minecraft.id = manifest.minecraft.version.clone();
    for job in &jobs {
        let filename = job
            .dest
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default();
        let sha1 = crate::util::sha1_file(&job.dest).unwrap_or_default();
        lock.mods.push(crate::core::lock::LockedMod {
            slug: filename.clone(),
            project_id: String::new(),
            version_id: String::new(),
            version_number: String::new(),
            name: filename.clone(),
            filename,
            sha1,
            url: job.url.clone(),
            size: 0,
            path: "mods".to_string(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".to_string(),
        });
    }
    lock.save(dir)?;

    let mut inst = Instance::load(dir)?;
    inst.modpack = Some(ModpackSection {
        source: "curseforge".to_string(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
    });
    inst.save(dir)?;
    crate::util::info("modpack installation complete.");
    Ok(())
}

/// CurseForge 文件下载地址：已配置 key 走官方 API，否则内置公共代理
async fn curseforge_download_url(
    dl: &Downloader,
    cfg: &Config,
    project_id: i64,
    file_id: i64,
) -> Result<String> {
    if !cfg.curseforge_key.is_empty() {
        let resp = dl
            .client
            .get(format!(
                "https://api.curseforge.com/v1/mods/{project_id}/files/{file_id}/download-url"
            ))
            .header("x-api-key", &cfg.curseforge_key)
            .send()
            .await?
            .error_for_status()?;
        let json: serde_json::Value = resp.json().await?;
        return json["data"]
            .as_str()
            .map(|s| s.to_string())
            .context("CurseForge API 响应缺少 data");
    }
    let api_base = cfg
        .proxy
        .first()
        .cloned()
        .unwrap_or_else(|| CURSEFORGE_PROXY.to_string());
    // 文件直链前缀：API 代理去掉 /curseforge 后缀（edge.forgecdn.net → 代理根）
    let cdn_base = api_base.trim_end_matches("/curseforge").to_string();
    // 文件信息端点（代理支持）→ downloadUrl → 换 CDN 前缀
    let resp = dl
        .client
        .get(format!("{api_base}/v1/mods/{project_id}/files/{file_id}"))
        .send()
        .await?
        .error_for_status()?;
    let json: serde_json::Value = resp.json().await?;
    let url = json["data"]["downloadUrl"]
        .as_str()
        .context("CurseForge 代理响应缺少 downloadUrl")?;
    if let Some(rest) = url.strip_prefix("https://edge.forgecdn.net") {
        return Ok(format!("{cdn_base}{rest}"));
    }
    Ok(url.to_string())
}

/// 简单 percent 解码（文件名里的 %2b 等）
fn percent_decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v as char);
            i += 3;
            continue;
        }
        out.push(bytes[i] as char);
        i += 1;
    }
    out
}

/// 解压 zip 内 <prefix>/ 下所有文件到目标目录
fn extract_overrides(
    zip: &mut zip::ZipArchive<std::fs::File>,
    dest: &Path,
    prefix: &str,
) -> Result<()> {
    let mut extracted = 0usize;
    for i in 0..zip.len() {
        let mut entry = zip.by_index(i)?;
        let name = entry.name().to_string();
        let Some(rel) = name.strip_prefix(&format!("{prefix}/")) else {
            continue;
        };
        if rel.is_empty() || entry.is_dir() {
            continue;
        }
        let out = match crate::util::safe_join(dest, rel) {
            Ok(p) => p,
            Err(e) => {
                crate::util::warn(format!("skipping unsafe archive entry '{name}': {e:#}"));
                continue;
            }
        };
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::File::create(&out)?;
        std::io::copy(&mut entry, &mut f)?;
        extracted += 1;
    }
    if extracted > 0 {
        crate::util::info(format!("extracted overrides ({extracted} files)"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modrinth_url_splits_project_and_version() {
        let (pid, vid) = parse_modrinth_url(
            "https://cdn.modrinth.com/data/AANobbMI/versions/VERSIONID456/foo.jar",
        );
        assert_eq!(pid, "AANobbMI");
        assert_eq!(vid, "VERSIONID456", "version_id must not be the file name");
    }

    #[test]
    fn modrinth_url_tolerates_foreign_urls() {
        assert_eq!(
            parse_modrinth_url("https://example.com/x.jar"),
            (String::new(), String::new())
        );
    }
}

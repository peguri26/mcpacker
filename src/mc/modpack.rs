use std::collections::BTreeMap;
use std::io::Read;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::core::config::Config;
use crate::core::instance::{Instance, ModpackSection};
use crate::net::download::{Downloader, Job};

/// 内置 CurseForge API 代理（PCL2/HMCL 同款，config.proxy 可覆盖）
const CURSEFORGE_PROXY: &str = "https://mod.mcimirror.top/curseforge";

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

/// 安装整合包到当前目录（zip 已下载到本地）
pub async fn install_zip(dl: &Downloader, dir: &Path, zip_path: &Path) -> Result<()> {
    if Instance::load(dir).is_ok() {
        bail!("当前目录已是 mcv 实例，请换空目录安装整合包");
    }
    let kind = detect_kind(zip_path)?;
    match kind {
        "modrinth" => install_mrpack(dl, dir, zip_path).await,
        "curseforge" => install_curseforge(dl, dir, zip_path).await,
        other => bail!("未知整合包格式: {other}"),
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
        bail!("zip 内既没有 modrinth.index.json 也没有 manifest.json")
    }
}

async fn install_mrpack(dl: &Downloader, dir: &Path, zip_path: &Path) -> Result<()> {
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut idx_text = String::new();
    zip.by_name("modrinth.index.json")?
        .read_to_string(&mut idx_text)?;
    let idx: MrpackIndex = serde_json::from_str(&idx_text).context("解析 modrinth.index.json")?;

    println!("整合包: {} {}", idx.name, idx.version_id);
    let loader = match idx.dependencies.keys().find(|k| *k != "minecraft") {
        Some(k) => k.clone(),
        None => "none".to_string(),
    };
    let minecraft = idx
        .dependencies
        .get("minecraft")
        .context("index 缺少 minecraft 依赖")?
        .clone();
    let loader_clean = match loader.as_str() {
        "fabric-loader" => "fabric",
        "neoforge" => "neoforge",
        "forge" => bail!("暂不支持 Forge 整合包（M2 只做 Fabric/NeoForge）"),
        "quilt-loader" => bail!("暂不支持 Quilt 整合包"),
        "none" => "none",
        other => bail!("未知加载器: {other}"),
    };

    // 建实例
    let inst = Instance::new(
        idx.name.clone(),
        minecraft.clone(),
        loader_clean.to_string(),
    );
    inst.save(dir)?;
    println!("已建实例（mc={minecraft}，loader={loader_clean}）");

    // 下载文件（sha1 校验，按 path 落位）
    let mut jobs = Vec::new();
    let mut count = 0usize;
    for f in &idx.files {
        let dest = dir.join(&f.path);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let url = f.downloads.first().context("文件没有下载地址")?.clone();
        let sha1 = f.hashes.get("sha1").cloned();
        jobs.push(Job { url, dest, sha1 });
        count += 1;
    }
    println!("下载 {} 个文件...", count);
    dl.download_many(jobs).await?;

    // overrides 解压
    extract_overrides(&mut zip, dir, "overrides")?;

    // 写 [modpack] 段
    let mut inst = Instance::load(dir)?;
    inst.modpack = Some(ModpackSection {
        source: "modrinth".to_string(),
        name: idx.name.clone(),
        version: idx.version_id.clone(),
    });
    inst.save(dir)?;
    println!("整合包安装完成");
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
        serde_json::from_str(&manifest_text).context("解析 manifest.json")?;

    println!("整合包: {} {}", manifest.name, manifest.version);
    let loader = manifest
        .minecraft
        .mod_loaders
        .iter()
        .find(|l| l.id.contains("forge") || l.id.contains("neoforge") || l.id.contains("fabric"))
        .map(|l| l.id.clone())
        .unwrap_or_default();
    let loader_clean = match loader.split('-').next() {
        Some("neoforge") => "neoforge",
        Some("forge") => bail!("暂不支持 Forge 整合包（M2 只做 Fabric/NeoForge）"),
        Some("fabric") => "fabric",
        _ => "none",
    };

    let inst = Instance::new(
        manifest.name.clone(),
        manifest.minecraft.version.clone(),
        loader_clean.to_string(),
    );
    inst.save(dir)?;
    println!(
        "已建实例（mc={}，loader={loader_clean}）",
        manifest.minecraft.version
    );

    // 下载：key 优先 → 公共代理兜底
    let mut jobs = Vec::new();
    for f in &manifest.files {
        let url = curseforge_download_url(dl, &cfg, f.project_id, f.file_id).await?;
        let filename = url
            .rsplit('/')
            .next()
            .filter(|s| s.ends_with(".jar"))
            .map(percent_decode)
            .unwrap_or_else(|| format!("{}-{}.jar", f.project_id, f.file_id));
        let dest = dir.join("mods").join(filename);
        jobs.push(Job {
            url,
            dest,
            sha1: None,
        });
    }
    println!("下载 {} 个文件...", jobs.len());
    dl.download_many(jobs).await?;

    extract_overrides(&mut zip, dir, "overrides")?;

    let mut inst = Instance::load(dir)?;
    inst.modpack = Some(ModpackSection {
        source: "curseforge".to_string(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
    });
    inst.save(dir)?;
    println!("整合包安装完成");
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
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v as char);
                i += 3;
                continue;
            }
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
        let out = dest.join(rel);
        if let Some(p) = out.parent() {
            std::fs::create_dir_all(p)?;
        }
        let mut f = std::fs::File::create(&out)?;
        std::io::copy(&mut entry, &mut f)?;
        extracted += 1;
    }
    if extracted > 0 {
        println!("已解压 overrides（{extracted} 个文件）");
    }
    Ok(())
}

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::cache;
use crate::mc::fabric::ensure_libraries;
use crate::mc::manifest::{Library, VersionJson, maven_path};
use crate::net::download::Downloader;

const META_URL: &str =
    "https://maven.neoforged.net/releases/net/neoforged/neoforge/maven-metadata.xml";
const MAVEN_BASE: &str = "https://maven.neoforged.net/releases";

#[derive(Deserialize)]
struct InstallProfile {
    data: BTreeMap<String, DataEntry>,
    processors: Vec<Processor>,
    #[serde(default)]
    libraries: Vec<Library>,
}

#[derive(Deserialize, Clone)]
struct DataEntry {
    client: String,
    #[serde(default)]
    #[allow(dead_code)]
    server: Option<String>,
}

#[derive(Deserialize)]
struct Processor {
    jar: String,
    #[serde(default)]
    args: Vec<String>,
}

/// Ensure NeoForge is installed (idempotent): download installer -> run installertools -> generate version JSON
pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    // 1. Determine loader version
    let ver = match loader_ver {
        Some(v) => v.to_string(),
        None => latest_version_for_mc(dl, mc).await?,
    };
    let id = format!("neoforge-{ver}");
    let json_path = cache::version_json_path(&id);

    // Idempotent: return if already installed
    if json_path.exists() {
        let vj: VersionJson = serde_json::from_str(&std::fs::read_to_string(&json_path)?)?;
        ensure_libraries(dl, &vj.libraries).await?;
        return Ok(vj);
    }

    // 2. 下载 installer 并解压蓝图
    let installer_url =
        format!("{MAVEN_BASE}/net/neoforged/neoforge/{ver}/neoforge-{ver}-installer.jar");
    let workdir = crate::core::paths::cache_dir()
        .join("installers")
        .join(&ver);
    std::fs::create_dir_all(&workdir)?;
    let installer_jar = workdir.join("installer.jar");
    if !installer_jar.exists() {
        crate::util::info(format!("downloading NeoForge installer {ver}..."));
        dl.download_to(&installer_url, &installer_jar, None).await?;
    }

    let profile: InstallProfile = read_zip_json(&installer_jar, "install_profile.json")?;
    // 校验 mc 版本匹配
    // (26.x 起 install_profile 无 minecraft 字段校验，靠 installer 本身匹配)

    // 3. 解压模板版本 JSON + 二进制补丁
    let json_template: VersionJson = read_zip_json(&installer_jar, "version.json")?;
    let binpatch = workdir.join("client.lzma");
    extract_zip_file(&installer_jar, "data/client.lzma", &binpatch)?;

    // 4. 下载 processor 依赖（installertools fatjar 等）。
    //    universal jar（NeoForge 本体）单独下到标准 maven 路径：
    //    FML 从 -DlibraryDirectory 按坐标加载（GameLocator），不走 sha1 桶
    crate::util::info("downloading NeoForge toolchain...");
    let mut installer_libs = profile.libraries.clone();
    if let Some(pos) = installer_libs
        .iter()
        .position(|l| l.name.ends_with(":universal"))
    {
        let ul = installer_libs.remove(pos);
        if let Some(d) = &ul.downloads
            && let Some(a) = &d.artifact
        {
            let rel = a.path.clone().unwrap_or_else(|| maven_path(&ul.name));
            dl.download_to(&a.url, &cache::library_path(&rel, ""), Some(&a.sha1))
                .await?;
        }
    }
    ensure_libraries(dl, &installer_libs).await?;

    // 5. 找到 PROCESS_MINECRAFT_JAR processor 并执行
    let vanilla_jar = cache::version_jar_path(mc);
    if !vanilla_jar.exists() {
        bail!(
            "vanilla client jar missing: {} (run 'mcv install {mc}' first)",
            vanilla_jar.display()
        );
    }
    let patched_rel = bracketed_path(&profile.data["PATCHED"].client);
    let patched_jar = cache::library_path(&patched_rel, "");
    let java = find_installer_java()?;

    let processor = profile
        .processors
        .iter()
        .find(|p| p.args.iter().any(|a| a.contains("PROCESS_MINECRAFT_JAR")))
        .context("install_profile missing PROCESS_MINECRAFT_JAR processor")?;

    let mut vars = BTreeMap::new();
    vars.insert("INSTALLER", installer_jar.display().to_string());
    vars.insert("MINECRAFT_JAR", vanilla_jar.display().to_string());
    vars.insert(
        "ROOT",
        crate::core::paths::cache_dir().display().to_string(),
    );
    vars.insert("PATCHED", patched_jar.display().to_string());
    vars.insert("BINPATCH", binpatch.display().to_string());

    let tool_jar = find_processor_jar(dl, &profile.libraries, &processor.jar)?;
    crate::util::info("applying NeoForge binary patches to vanilla jar...");
    let mut cmd = std::process::Command::new(&java);
    cmd.arg("-jar").arg(&tool_jar);
    for a in &processor.args {
        cmd.arg(expand_braces(a, &vars));
    }
    let status = cmd.status().context("failed to execute installertools")?;
    if !status.success() {
        bail!(
            "NeoForge patching failed (installertools exit code {:?})",
            status.code()
        );
    }
    if !patched_jar.exists() {
        bail!("patched jar was not produced: {}", patched_jar.display());
    }

    // 6. Generate version JSON
    let vj = json_template;
    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&json_path, serde_json::to_string_pretty(&vj)?)?;
    ensure_libraries(dl, &vj.libraries).await?;
    crate::util::info(format!("installed NeoForge {ver}"));
    Ok(vj)
}

/// "[net.neoforged:minecraft-client-patched:1.0]" → maven 相对路径
fn bracketed_path(s: &str) -> String {
    let coord = s.trim_start_matches('[').trim_end_matches(']');
    maven_path(coord)
}

/// 找 processor 依赖 jar 的缓存路径（按坐标匹配 install_profile.libraries）
fn find_processor_jar(dl: &Downloader, libs: &[Library], coord: &str) -> Result<PathBuf> {
    let _ = dl;
    let lib = libs
        .iter()
        .find(|l| l.name == coord)
        .with_context(|| format!("install_profile missing tool library {coord}"))?;
    let d = lib
        .downloads
        .as_ref()
        .context("tool library missing downloads")?;
    let a = d
        .artifact
        .as_ref()
        .context("tool library missing artifact")?;
    let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
    let p = cache::library_path(&rel, &a.sha1);
    if !p.exists() {
        bail!("tool library not downloaded: {}", p.display());
    }
    Ok(p)
}

/// Java runtime for installer tools
fn find_installer_java() -> Result<PathBuf> {
    if let Some((path, _)) = crate::java::detect_system_java() {
        return Ok(path);
    }
    if let Some((major, _)) = crate::java::installed_list().last() {
        let p = crate::java::java_bin(&crate::java::installed_root(*major));
        if p.exists() {
            return Ok(p);
        }
    }
    bail!("Java runtime is required to run NeoForge installer (mcv java install <major>)")
}

/// 展开 {VAR} 模板
fn expand_braces(template: &str, vars: &BTreeMap<&str, String>) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(start) = rest.find('{') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('}') {
            Some(end) => {
                let name = &after[..end];
                out.push_str(vars.get(name).map(String::as_str).unwrap_or(""));
                rest = &after[end + 1..];
            }
            None => {
                out.push('{');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 读 zip 内 JSON 文件
fn read_zip_json<T: for<'de> Deserialize<'de>>(
    zip_path: &std::path::Path,
    name: &str,
) -> Result<T> {
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file).context("打开 zip")?;
    let mut entry = zip
        .by_name(name)
        .with_context(|| format!("zip 内缺少 {name}"))?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut entry, &mut text)?;
    serde_json::from_str(&text).with_context(|| format!("解析 {name}"))
}

/// 解压 zip 内单个文件
fn extract_zip_file(zip_path: &std::path::Path, name: &str, dest: &std::path::Path) -> Result<()> {
    if dest.exists() {
        return Ok(());
    }
    let file = std::fs::File::open(zip_path)?;
    let mut zip = zip::ZipArchive::new(file)?;
    let mut entry = zip
        .by_name(name)
        .with_context(|| format!("zip archive missing {name}"))?;
    let mut out = std::fs::File::create(dest)?;
    std::io::copy(&mut entry, &mut out)?;
    Ok(())
}

/// Query latest compatible NeoForge version for a specific Minecraft release
pub async fn latest_version_for_mc(dl: &Downloader, mc: &str) -> Result<String> {
    // 1. Try BMCLAPI list endpoint first
    let bmcl_url = format!("https://bmclapi2.bangbang93.com/neoforge/list/{mc}");
    if let Ok(text) = dl.get_text(&bmcl_url).await
        && let Ok(list) = serde_json::from_str::<Vec<serde_json::Value>>(&text)
        && let Some(first) = list.first()
        && let Some(v) = first["version"].as_str()
    {
        return Ok(v.to_string());
    }

    // 2. Fallback to maven metadata xml
    let prefix = mc_to_neoforge_prefix(mc);
    if let Ok(text) = dl.get_text(META_URL).await {
        let mut matched_versions = Vec::new();
        for line in text.lines() {
            if let Some(v) = line
                .trim()
                .strip_prefix("<version>")
                .and_then(|s| s.strip_suffix("</version>"))
                && v.starts_with(&prefix)
            {
                matched_versions.push(v.to_string());
            }
        }
        if let Some(latest) = matched_versions.last() {
            return Ok(latest.clone());
        }
        if let Some(latest_global) = text
            .split("<latest>")
            .nth(1)
            .and_then(|s| s.split("</latest>").next())
        {
            return Ok(latest_global.to_string());
        }
    }

    bail!("failed to resolve NeoForge version for Minecraft {mc}")
}

fn mc_to_neoforge_prefix(mc: &str) -> String {
    if let Some(rest) = mc.strip_prefix("1.") {
        let parts: Vec<&str> = rest.split('.').collect();
        match parts.len() {
            1 => format!("{}.0.", parts[0]),
            _ => format!("{}.{}.", parts[0], parts[1]),
        }
    } else {
        format!("{mc}.")
    }
}

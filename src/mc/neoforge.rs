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

/// 确保 NeoForge 已安装（幂等）：下载 installer → 跑 installertools 打补丁 → 生成版本 JSON。
pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    // 1. 确定版本
    let ver = match loader_ver {
        Some(v) => v.to_string(),
        None => {
            let text = dl.get_text(META_URL).await?;
            text.split("<latest>")
                .nth(1)
                .and_then(|s| s.split("</latest>").next())
                .context("解析 NeoForge 元数据失败")?
                .to_string()
        }
    };
    let id = format!("neoforge-{ver}");
    let json_path = cache::version_json_path(&id);

    // 幂等：已安装则补全库后返回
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
        println!("下载 NeoForge installer {ver}...");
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
    println!("下载 NeoForge 工具链...");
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
            "vanilla 客户端缺失: {}（先 mcv install {mc}）",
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
        .context("install_profile 缺少 PROCESS_MINECRAFT_JAR processor")?;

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
    println!("对 vanilla jar 打 NeoForge 补丁...");
    let mut cmd = std::process::Command::new(&java);
    cmd.arg("-jar").arg(&tool_jar);
    for a in &processor.args {
        cmd.arg(expand_braces(a, &vars));
    }
    let status = cmd.status().context("运行 installertools 失败")?;
    if !status.success() {
        bail!(
            "NeoForge 补丁失败（installertools 退出码 {:?}）",
            status.code()
        );
    }
    if !patched_jar.exists() {
        bail!("补丁未生成: {}", patched_jar.display());
    }

    // 6. 生成版本 JSON：模板原样（patched/universal 不进 libraries，
    //    由 FML 从 -DlibraryDirectory 按坐标加载，见 GameLocator.locateProductionMinecraft）
    let vj = json_template;
    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&json_path, serde_json::to_string_pretty(&vj)?)?;
    ensure_libraries(dl, &vj.libraries).await?;
    println!("已安装 NeoForge {ver}");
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
        .with_context(|| format!("install_profile 缺少工具库 {coord}"))?;
    let d = lib.downloads.as_ref().context("工具库缺少 downloads")?;
    let a = d.artifact.as_ref().context("工具库缺少 artifact")?;
    let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
    let p = cache::library_path(&rel, &a.sha1);
    if !p.exists() {
        bail!("工具库未下载: {}", p.display());
    }
    Ok(p)
}

/// 安装器工具链 Java：优先系统 Java，其次已装运行时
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
    bail!("需要 Java 运行 NeoForge 安装器（mcv java install <主版本>）")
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
        .with_context(|| format!("zip 内缺少 {name}"))?;
    let mut out = std::fs::File::create(dest)?;
    std::io::copy(&mut entry, &mut out)?;
    Ok(())
}

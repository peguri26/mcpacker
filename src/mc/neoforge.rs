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
    /// Maven coordinates forming the tool's classpath (the tool jar included). The tools are
    /// not fat jars, so `-jar` alone cannot run them.
    #[serde(default)]
    classpath: Vec<String>,
    /// Which sides this step applies to; empty means both
    #[serde(default)]
    sides: Vec<String>,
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

    // 4. Download everything the installer needs: the processor tools and every library the
    //    loader will reference (the flat Maven layout published here is what
    //    ${library_directory} resolves against at launch).
    crate::util::info("downloading NeoForge toolchain...");
    ensure_libraries(dl, &profile.libraries).await?;

    let vanilla_jar = cache::version_jar_path(mc);
    if !vanilla_jar.exists() {
        bail!(
            "vanilla client jar missing: {} (run 'mcv install {mc}' first)",
            vanilla_jar.display()
        );
    }

    // 5. Run the install profile's processor chain.
    //
    // NeoForge has no single "patch the jar" processor (that is old Forge's
    // PROCESS_MINECRAFT_JAR). Its installer is a pipeline — installertools, jarsplitter,
    // AutoRenamingTool, binarypatcher — whose steps consume each other's output, so all of
    // them have to run, in order, with the `data` section resolved to real paths.
    let mut vars = resolve_data_vars(&profile, &installer_jar, &workdir)?;
    vars.insert("INSTALLER".to_string(), installer_jar.display().to_string());
    vars.insert(
        "MINECRAFT_JAR".to_string(),
        vanilla_jar.display().to_string(),
    );
    vars.insert(
        "ROOT".to_string(),
        crate::core::paths::cache_dir().display().to_string(),
    );
    vars.insert("SIDE".to_string(), "client".to_string());

    let java = find_installer_java()?;
    let total = profile.processors.len();
    if total == 0 {
        bail!("install_profile contains no processors");
    }

    for (i, processor) in profile.processors.iter().enumerate() {
        if !processor.sides.is_empty() && !processor.sides.iter().any(|s| s == "client") {
            continue;
        }
        let tool = find_processor_jar(&profile.libraries, &processor.jar)?;
        crate::util::info(format!(
            "applying NeoForge patch {}/{} ({})...",
            i + 1,
            total,
            processor.jar
        ));
        let classpath = processor_classpath(&profile.libraries, processor, &tool)?;
        let main = main_class_of(&tool)?;
        let mut cmd = std::process::Command::new(&java);
        cmd.arg("-cp").arg(
            classpath
                .iter()
                .map(|p| p.display().to_string())
                .collect::<Vec<_>>()
                .join(crate::launch::classpath_separator()),
        );
        cmd.arg(main);
        for arg in &processor.args {
            cmd.arg(expand_processor_arg(arg, &vars));
        }
        let status = cmd
            .status()
            .with_context(|| format!("failed to execute NeoForge processor {}", processor.jar))?;
        if !status.success() {
            bail!(
                "NeoForge processor {}/{} ({}) exited with {:?}",
                i + 1,
                total,
                processor.jar,
                status.code()
            );
        }
    }

    // The patched jar is produced by the final binarypatcher step
    let patched_rel = bracketed_path(&profile.data["PATCHED"].client);
    let patched_jar = cache::library_path(&patched_rel, "");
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

/// Resolve the install profile's `data` section into the variables its processors are invoked
/// with. Entries are either Maven coordinates (which name a file in the shared libraries
/// directory — either downloaded by the `libraries` step or produced by an earlier processor),
/// literals, or paths inside the installer jar.
fn resolve_data_vars(
    profile: &InstallProfile,
    installer_jar: &std::path::Path,
    workdir: &std::path::Path,
) -> Result<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    for (name, entry) in &profile.data {
        let spec = entry.client.trim();
        let value = if spec.starts_with('[') && spec.ends_with(']') {
            let rel = crate::mc::manifest::coord_to_path(
                spec.trim_start_matches('[').trim_end_matches(']'),
            );
            let path = crate::core::paths::flat_library_path(&rel);
            // Processors write these files themselves; the directories have to exist
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            path.display().to_string()
        } else if spec.len() >= 2 && spec.starts_with('\'') && spec.ends_with('\'') {
            spec[1..spec.len() - 1].to_string()
        } else if let Some(rel) = spec.strip_prefix('/') {
            let file = crate::util::safe_file_name(rel)
                .with_context(|| format!("installer entry '{spec}' has no usable file name"))?;
            let dest = workdir.join(file);
            extract_zip_file(installer_jar, rel, &dest)?;
            dest.display().to_string()
        } else {
            spec.to_string()
        };
        vars.insert(name.clone(), value);
    }
    Ok(vars)
}

/// "[net.neoforged:minecraft-client-patched:1.0]" → maven 相对路径
fn bracketed_path(s: &str) -> String {
    let coord = s.trim_start_matches('[').trim_end_matches(']');
    maven_path(coord)
}

/// 找 processor 依赖 jar 的缓存路径（按坐标匹配 install_profile.libraries）
fn find_processor_jar(libs: &[Library], coord: &str) -> Result<PathBuf> {
    find_processor_jar_opt(libs, coord)
        .with_context(|| format!("install_profile missing tool library {coord}"))
}

/// Same lookup, but `None` instead of an error when the entry is absent or not on disk
fn find_processor_jar_opt(libs: &[Library], coord: &str) -> Option<PathBuf> {
    // Names in the profile carry an `@ext` suffix the processor list omits
    let bare = |s: &str| s.split('@').next().unwrap_or(s).to_string();
    let wanted = bare(coord);
    let lib = libs.iter().find(|l| bare(&l.name) == wanted)?;
    let a = lib.downloads.as_ref()?.artifact.as_ref()?;
    let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
    let p = cache::library_path(&rel, &a.sha1);
    p.exists().then_some(p)
}

/// The classpath a processor tool needs, in the order the profile lists it.
fn processor_classpath(
    libs: &[Library],
    processor: &Processor,
    tool: &std::path::Path,
) -> Result<Vec<PathBuf>> {
    if processor.classpath.is_empty() {
        return Ok(vec![tool.to_path_buf()]);
    }
    let mut out = Vec::new();
    for coord in &processor.classpath {
        match find_processor_jar_opt(libs, coord) {
            Some(path) => out.push(path),
            None => bail!("install_profile classpath entry not available: {coord}"),
        }
    }
    if !out.iter().any(|p| p == tool) {
        out.push(tool.to_path_buf());
    }
    Ok(out)
}

/// `Main-Class` from a tool jar's manifest
fn main_class_of(jar: &std::path::Path) -> Result<String> {
    let file = std::fs::File::open(jar)?;
    let mut zip = zip::ZipArchive::new(file).context("failed to open processor jar")?;
    let mut manifest = zip
        .by_name("META-INF/MANIFEST.MF")
        .context("processor jar has no manifest")?;
    let mut text = String::new();
    std::io::Read::read_to_string(&mut manifest, &mut text)?;
    text.lines()
        .find_map(|l| l.strip_prefix("Main-Class:"))
        .map(|v| v.trim().to_string())
        .with_context(|| format!("{} declares no Main-Class", jar.display()))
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

/// Expand a processor argument.
///
/// Arguments carry two kinds of indirection: `{VAR}` for the profile's `data` entries, and
/// `[group:artifact:version@ext]` for an artifact's path in the shared library directory —
/// the installer resolves the latter before handing the argument to the tool (installertools
/// itself only understands plain paths).
fn expand_processor_arg(arg: &str, vars: &BTreeMap<String, String>) -> String {
    let with_vars = expand_braces(arg, vars);
    let mut out = String::with_capacity(with_vars.len());
    let mut rest = with_vars.as_str();
    while let Some(start) = rest.find('[') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find(']') {
            Some(end) => {
                let coord = &after[..end];
                let rel = crate::mc::manifest::coord_to_path(coord);
                out.push_str(
                    &crate::core::paths::flat_library_path(&rel)
                        .display()
                        .to_string(),
                );
                rest = &after[end + 1..];
            }
            None => {
                out.push('[');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 展开 {VAR} 模板
fn expand_braces(template: &str, vars: &BTreeMap<String, String>) -> String {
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

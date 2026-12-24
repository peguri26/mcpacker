use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::cache;
use crate::mc::fabric::ensure_libraries;
use crate::mc::manifest::{Library, VersionJson, maven_path};
use crate::net::download::Downloader;

/// Which side of the install profile to run
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Client,
    Server,
}

impl DataEntry {
    fn var(&self, side: Side) -> &str {
        match side {
            Side::Client => &self.client,
            Side::Server => self.server.as_deref().unwrap_or(&self.client),
        }
    }
}

impl Side {
    fn name(self) -> &'static str {
        match self {
            Side::Client => "client",
            Side::Server => "server",
        }
    }
}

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
    /// Server-side variant of the same entry
    #[serde(default)]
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

/// Ensure NeoForge is installed for the client (idempotent): download installer, run the
/// processor chain, write the generated version JSON into the shared cache.
pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    let (ver, installer_jar, profile, json_template, workdir) =
        prepare_installer(dl, mc, loader_ver).await?;
    let id = format!("neoforge-{ver}");
    let json_path = cache::version_json_path(&id);

    if json_path.exists() {
        let vj: VersionJson = serde_json::from_str(&std::fs::read_to_string(&json_path)?)?;
        ensure_libraries(dl, &vj.libraries).await?;
        return Ok(vj);
    }

    let vanilla_jar = cache::version_jar_path(mc);
    if !vanilla_jar.exists() {
        bail!(
            "vanilla client jar missing: {} (run 'mcv install {mc}' first)",
            vanilla_jar.display()
        );
    }

    run_install_profile(
        dl,
        &profile,
        &installer_jar,
        &workdir,
        &cache::version_jar_path(mc),
        Side::Client,
    )
    .await?;

    let vj = json_template;
    if let Some(parent) = json_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&json_path, serde_json::to_string_pretty(&vj)?)?;
    ensure_libraries(dl, &vj.libraries).await?;
    crate::util::info(format!("installed NeoForge {ver}"));
    Ok(vj)
}

/// Install the NeoForge **server** side into `dir`.
///
/// Writes a launcher argument file next to the server and returns its path plus the server jar
/// the profile patched. NeoForge servers are launched through that argument file (the same
/// contract the official `run.sh` uses), not with `-jar server.jar`.
pub async fn install_server(
    dl: &Downloader,
    dir: &std::path::Path,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<(std::path::PathBuf, String)> {
    let (ver, installer_jar, profile, _template, workdir) =
        prepare_installer(dl, mc, loader_ver).await?;

    let server_jar = dir.join("server.jar");
    if !server_jar.exists() {
        bail!("vanilla server jar missing: {}", server_jar.display());
    }

    let patched_rel = bracketed_path(profile.data["PATCHED"].var(Side::Server));
    let patched_jar = cache::library_path(&patched_rel, "");
    let args_dest = dir.join("neoforge_args.txt");

    // Idempotent: the processor chain takes minutes to re-run, and its outputs are already
    // here once the patched jar and the launcher arguments exist.
    if patched_jar.exists() && args_dest.exists() {
        crate::util::info(format!(
            "NeoForge {ver} server already installed (launcher args: {})",
            args_dest.file_name().unwrap_or_default().to_string_lossy()
        ));
        return Ok((args_dest, ver));
    }

    let patched = run_install_profile(
        dl,
        &profile,
        &installer_jar,
        &workdir,
        &server_jar,
        Side::Server,
    )
    .await?;

    // The profile's `serverJarPath` is what FML resolves the game jar from
    place_server_jar(&patched, mc)?;

    // The processor extracted `<root>/libraries/.../unix_args.txt` with paths relative to the
    // libraries directory; rewrite them so the file works from the server directory.
    let args_src = patched
        .parent()
        .context("patched jar has no parent directory")?
        .join(if cfg!(windows) {
            "win_args.txt"
        } else {
            "unix_args.txt"
        });
    if !args_src.exists() {
        bail!(
            "NeoForge installer did not produce {} (expected next to {})",
            args_src.display(),
            patched.display()
        );
    }
    let rewritten = rewrite_args_file(&args_src)?;
    std::fs::write(&args_dest, rewritten)?;
    crate::util::info(format!(
        "NeoForge {ver} server installed (launcher args: {})",
        args_dest.file_name().unwrap_or_default().to_string_lossy()
    ));
    Ok((args_dest, ver))
}

/// Download the installer and read everything both sides need from it
async fn prepare_installer(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<(String, PathBuf, InstallProfile, VersionJson, PathBuf)> {
    let ver = match loader_ver {
        Some(v) => v.to_string(),
        None => latest_version_for_mc(dl, mc).await?,
    };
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
    let json_template: VersionJson = read_zip_json(&installer_jar, "version.json")?;
    Ok((ver, installer_jar, profile, json_template, workdir))
}

/// Run the install profile's processor chain for one side.
///
/// Returns the patched jar the final binarypatcher step produced.
async fn run_install_profile(
    dl: &Downloader,
    profile: &InstallProfile,
    installer_jar: &std::path::Path,
    workdir: &std::path::Path,
    minecraft_jar: &std::path::Path,
    side: Side,
) -> Result<PathBuf> {
    // Every tool and loader library the profile lists, in the shared cache (the flat Maven
    // layout published here is what ${library_directory} resolves against later)
    crate::util::info("downloading NeoForge toolchain...");
    ensure_libraries(dl, &profile.libraries).await?;

    let mut vars = resolve_data_vars(profile, installer_jar, workdir, side)?;
    vars.insert("INSTALLER".to_string(), installer_jar.display().to_string());
    vars.insert(
        "MINECRAFT_JAR".to_string(),
        minecraft_jar.display().to_string(),
    );
    vars.insert(
        "ROOT".to_string(),
        crate::core::paths::cache_dir().display().to_string(),
    );
    vars.insert("SIDE".to_string(), side.name().to_string());

    let java = find_installer_java()?;
    let steps: Vec<&Processor> = profile
        .processors
        .iter()
        .filter(|p| p.sides.is_empty() || p.sides.iter().any(|s| s == side.name()))
        .collect();
    if steps.is_empty() {
        bail!(
            "install_profile contains no processors for the {} side",
            side.name()
        );
    }

    // NeoForge has no single "patch the jar" processor (that is old Forge's
    // PROCESS_MINECRAFT_JAR): its installer is a pipeline whose steps consume each other's
    // output, so all of them have to run, in order.
    for (i, processor) in steps.iter().enumerate() {
        let tool = find_processor_jar(&profile.libraries, &processor.jar)?;
        crate::util::info(format!(
            "applying NeoForge patch {}/{} ({})...",
            i + 1,
            steps.len(),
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
        // The tools are chatty (they dump their whole configuration); keep their output for
        // the failure path instead of spraying it over the user's terminal.
        let output = cmd
            .output()
            .with_context(|| format!("failed to execute NeoForge processor {}", processor.jar))?;
        if !output.status.success() {
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            for line in stdout.lines().chain(stderr.lines()) {
                crate::util::warn(line);
            }
            bail!(
                "NeoForge processor {}/{} ({}) exited with {:?}",
                i + 1,
                steps.len(),
                processor.jar,
                output.status.code()
            );
        }
    }

    let patched_rel = bracketed_path(profile.data["PATCHED"].var(side));
    let patched_jar = cache::library_path(&patched_rel, "");
    if !patched_jar.exists() {
        bail!("patched jar was not produced: {}", patched_jar.display());
    }
    Ok(patched_jar)
}

/// Copy the patched server jar to the path the profile's `serverJarPath` names, which is where
/// FML resolves the game jar from.
fn place_server_jar(patched: &std::path::Path, mc: &str) -> Result<()> {
    let dest = crate::core::paths::flat_library_path(&format!(
        "net/minecraft/server/{mc}/server-{mc}.jar"
    ));
    if dest.exists() {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::hard_link(patched, &dest).is_err() {
        std::fs::copy(patched, &dest)?;
    }
    Ok(())
}

/// Rewrite a loader argument file so its `libraries/...` references are absolute: they are
/// relative to the libraries directory, which is not the server's working directory here.
fn rewrite_args_file(src: &std::path::Path) -> Result<String> {
    let libraries = crate::core::paths::libraries_dir();
    let text = std::fs::read_to_string(src)
        .with_context(|| format!("failed to read {}", src.display()))?;
    let mut out = String::with_capacity(text.len() + 1024);
    for line in text.lines() {
        if line.starts_with("-DlibraryDirectory=") {
            out.push_str(&format!("-DlibraryDirectory={}", libraries.display()));
        } else {
            out.push_str(&text_replace_libraries(line, &libraries));
        }
        out.push('\n');
    }
    Ok(out)
}

/// Replace every `libraries/` path start with the absolute libraries directory
fn text_replace_libraries(line: &str, libraries: &std::path::Path) -> String {
    line.replace("libraries/", &format!("{}/", libraries.display()))
}

/// Resolve the install profile's `data` section into the variables its processors are invoked
/// with. Entries are either Maven coordinates (which name a file in the shared libraries
/// directory — either downloaded by the `libraries` step or produced by an earlier processor),
/// literals, or paths inside the installer jar.
fn resolve_data_vars(
    profile: &InstallProfile,
    installer_jar: &std::path::Path,
    workdir: &std::path::Path,
    side: Side,
) -> Result<BTreeMap<String, String>> {
    let mut vars = BTreeMap::new();
    for (name, entry) in &profile.data {
        // Entries carry a per-side spec: the server patches a different jar from a different
        // binary diff, and its intermediates live under net.minecraft:server.
        let spec = match side {
            Side::Client => entry.client.trim(),
            Side::Server => entry.server.as_deref().unwrap_or(&entry.client).trim(),
        };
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

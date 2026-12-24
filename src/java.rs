use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::core::config::Config;
use crate::core::paths;
use crate::net::download::Downloader;
use crate::util;

#[derive(Deserialize)]
struct AdoptiumAsset {
    binary: AdoptiumBinary,
    release_name: String,
}

#[derive(Deserialize)]
struct AdoptiumBinary {
    package: AdoptiumPackage,
}

#[derive(Deserialize)]
struct AdoptiumPackage {
    link: String,
    checksum: String,
    name: String,
}

fn adoptium_os() -> &'static str {
    match std::env::consts::OS {
        "macos" => "mac",
        "windows" => "windows",
        _ => "linux",
    }
}

fn adoptium_arch() -> &'static str {
    match std::env::consts::ARCH {
        "x86_64" => "x64",
        "aarch64" => "aarch64",
        "x86" => "x86",
        _ => "x64",
    }
}

/// 某 major 版本的已装运行时根目录（~/.mcv/java/<major>/jdk）
pub fn installed_root(major: i32) -> PathBuf {
    paths::java_dir().join(major.to_string()).join("jdk")
}

/// mcv 管理的 Java 可执行文件路径（mac 是 Contents/Home/bin/java）
/// Name of the Java launcher on this platform
pub fn java_exe_name() -> &'static str {
    if cfg!(windows) { "java.exe" } else { "java" }
}

pub fn java_bin(root: &Path) -> PathBuf {
    let mac = root.join("Contents/Home/bin").join(java_exe_name());
    if mac.exists() {
        mac
    } else {
        root.join("bin").join(java_exe_name())
    }
}

/// 解析 release 文件中的 JAVA_VERSION（如 "25.0.1"）→ 主版本号
pub fn java_version_from_release(root: &Path) -> Option<String> {
    for rel in [root.join("release"), root.join("Contents/Home/release")] {
        if let Ok(text) = std::fs::read_to_string(rel) {
            for line in text.lines() {
                if let Some(v) = line.strip_prefix("JAVA_VERSION=\"") {
                    return Some(v.trim_end_matches('"').to_string());
                }
            }
        }
    }
    None
}

/// Download and install Adoptium JDK into ~/.mcv/java/<major>/jdk
pub async fn install(major: &str) -> Result<()> {
    let major_num: i32 = major.parse().context("major version must be an integer")?;
    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    let url = format!(
        "https://api.adoptium.net/v3/assets/latest/{major_num}/hotspot?os={}&architecture={}&image_type=jdk",
        adoptium_os(),
        adoptium_arch()
    );
    util::info(format!("querying Adoptium (Java {major_num})..."));
    let text = dl.get_text(&url).await?;
    let assets: Vec<AdoptiumAsset> =
        serde_json::from_str(&text).context("failed to parse Adoptium response")?;
    let asset = assets
        .first()
        .with_context(|| format!("Adoptium has no builds for Java {major_num}"))?;
    let pkg = &asset.binary.package;
    util::info(format!(
        "downloading {} ({})...",
        asset.release_name, pkg.name
    ));

    let java_dir = paths::java_dir().join(major_num.to_string());
    std::fs::create_dir_all(&java_dir)?;
    let archive = java_dir.join("download.tmp");
    let _ = std::fs::remove_file(&archive);
    dl.download_to(&pkg.link, &archive, None).await?;

    // Verify sha256
    let got = util::sha256_file(&archive)?;
    if got != pkg.checksum {
        bail!("sha256 checksum mismatch: {got} != {}", pkg.checksum);
    }

    let root = installed_root(major_num);
    if root.exists() {
        std::fs::remove_dir_all(&root)?;
    }
    let extract = java_dir.join("extract");
    if extract.exists() {
        std::fs::remove_dir_all(&extract)?;
    }
    std::fs::create_dir_all(&extract)?;
    if cfg!(windows) {
        extract_zip(&archive, &extract)?;
    } else {
        extract_targz(&archive, &extract)?;
    }

    let top = std::fs::read_dir(&extract)?
        .flatten()
        .map(|e| e.path())
        .find(|p| p.is_dir())
        .with_context(|| format!("unexpected extraction layout: {}", extract.display()))?;
    std::fs::rename(&top, &root)?;
    let _ = std::fs::remove_file(&archive);
    let _ = std::fs::remove_dir_all(&extract);

    let java = java_bin(&root);
    if !java.exists() {
        bail!("installation finished but '{}' not found", java.display());
    }

    // Smoke-test the runtime: Adoptium builds are glibc-linked, so on musl distros
    // (Alpine) the binary exists but cannot execute. Without this check the failure
    // only surfaces later as a bare "No such file or directory (os error 2)".
    if !jvm_runs(&java) {
        // Report failure rather than success: the files are on disk, but a runtime that
        // cannot execute is not an installed Java, and `resolve_java` will skip it.
        bail!(
            "installed Java {major_num} at {} cannot execute on this system.\n  \
             Adoptium builds link against glibc; on musl-based distros (e.g. Alpine) install a \
             musl JDK instead (apk add openjdk21) or use a glibc-based distribution.",
            java.display()
        );
    }

    util::info(format!(
        "installed Java {}: {} ({})",
        major_num,
        java.display(),
        java_version_from_release(&root).unwrap_or_default()
    ));
    Ok(())
}

/// Probe whether a JVM binary can actually execute here
fn jvm_runs(java: &Path) -> bool {
    std::process::Command::new(java)
        .env_remove("CURSEFORGE_API_KEY")
        .arg("-version")
        .output()
        .is_ok_and(|out| out.status.success())
}

fn extract_targz(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let tar = flate2::read::GzDecoder::new(file);
    let mut ar = tar::Archive::new(tar);
    ar.unpack(dest).context("failed to extract tar.gz")?;
    Ok(())
}

fn extract_zip(archive: &Path, dest: &Path) -> Result<()> {
    let file = std::fs::File::open(archive)?;
    let mut zip = zip::ZipArchive::new(file).context("failed to open zip")?;
    zip.extract(dest).context("failed to extract zip")?;
    Ok(())
}

/// Resolve Java executable for major version: managed -> JAVA_HOME -> PATH
pub fn resolve_java(major: i32) -> Result<PathBuf> {
    let managed = installed_root(major);
    let managed_bin = java_bin(&managed);
    // Only accept a managed runtime that actually executes here: on a musl distro the
    // glibc-linked Adoptium build exists on disk but cannot run, and preferring it over a
    // working system JVM turned every launch into "No such file or directory (os error 2)".
    if managed_bin.exists() && jvm_runs(&managed_bin) {
        return Ok(managed_bin);
    }
    if let Some((path, detected)) = detect_system_java() {
        if detected == major {
            return Ok(path);
        }
        if detected < major {
            // A class-file version mismatch: the game jar cannot even load
            crate::util::warn(format!(
                "Java {major} is required, but the newest Java on this system is {detected} ({}).",
                path.display()
            ));
            crate::util::warn(format!(
                "run 'mcv java install {major}' to get a matching runtime."
            ));
            return Ok(path);
        }
        crate::util::warn(format!(
            "this version expects Java {major}; using Java {detected} from {}",
            path.display()
        ));
        return Ok(path);
    }
    bail!(
        "Java {major} required by version manifest, but not found. Run 'mcv java install {major}' to install."
    );
}

/// 检测系统 Java：JAVA_HOME 优先，其次 PATH 上的 java。返回 (路径, 主版本号)
pub fn detect_system_java() -> Option<(PathBuf, i32)> {
    if let Ok(jh) = std::env::var("JAVA_HOME") {
        let p = PathBuf::from(jh).join("bin").join(java_exe_name());
        if p.exists()
            && let Some(v) = probe_version(&p)
        {
            return Some((p, v));
        }
    }
    // PATH 上的 java（Unix 风格查找）
    if let Ok(path) = std::env::var("PATH") {
        for dir in std::env::split_paths(&std::ffi::OsString::from(path)) {
            let cand = dir.join(java_exe_name());
            if cand.exists()
                && let Some(v) = probe_version(&cand)
            {
                return Some((cand, v));
            }
        }
    }
    None
}

/// 运行 <java> -version 解析主版本号
fn probe_version(java: &Path) -> Option<i32> {
    let out = std::process::Command::new(java)
        .env_remove("CURSEFORGE_API_KEY")
        .arg("-version")
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stderr);
    let line = text.lines().next()?;
    let quoted = line.split('"').nth(1)?;
    parse_major(quoted)
}

/// "25.0.1" → 25；"1.8.0_392" → 8
fn parse_major(ver: &str) -> Option<i32> {
    if let Some(rest) = ver.strip_prefix("1.") {
        return rest.split('.').next()?.parse().ok();
    }
    ver.split(['.', '-', '+']).next()?.parse().ok()
}

/// 列出已装运行时（~/.mcv/java/<major>/jdk）及其版本
pub fn installed_list() -> Vec<(i32, String)> {
    let dir = paths::java_dir();
    let mut out = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            if let Ok(major) = e.file_name().to_string_lossy().parse::<i32>() {
                let root = e.path().join("jdk");
                if root.exists() {
                    out.push((major, java_version_from_release(&root).unwrap_or_default()));
                }
            }
        }
    }
    out.sort_by_key(|(m, _)| *m);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn major_parsing() {
        assert_eq!(parse_major("25.0.1"), Some(25));
        assert_eq!(parse_major("1.8.0_392"), Some(8));
        assert_eq!(parse_major("21.0.4+7"), Some(21));
        assert_eq!(parse_major("17.0.12"), Some(17));
    }
}

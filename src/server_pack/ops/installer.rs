use crate::net::artifact::{
    DownloadAccess, HashAlgorithm, artifact_client, check_status, compute_hash, fetch_download,
    stream_to,
};
use crate::server_pack::models::{LoaderType, ServerContext};
use crate::server_pack::sources::{DownloadOrigin, MinecraftSource};
use crate::server_pack::ui::{print_info, print_success, print_warn, style};
use crate::server_pack::utils::{safe_destination, validate_relative_path};
use anyhow::{Context, Result, bail};
use futures::StreamExt;
use indicatif::{ProgressBar, ProgressStyle};
use reqwest::Client;
use serde::Deserialize;
use std::io::Read;
use std::path::Path;

pub async fn install_loader(
    context: &ServerContext,
    output_dir: &Path,
    java_path: &str,
    skip_installer_verify: bool,
    installer_hash: Option<&str>,
    proxy: Option<&str>,
    source: MinecraftSource,
) -> Result<String> {
    validate_version(&context.minecraft_version)?;
    if context.loader_type == LoaderType::Vanilla {
        return install_vanilla(context, output_dir, proxy).await;
    }
    validate_version(&context.loader_version)?;
    let client = artifact_client(proxy)?;

    match context.loader_type {
        LoaderType::Vanilla => unreachable!("vanilla handled above"),
        LoaderType::Fabric => {
            print_info(
                "Loader source",
                "Fabric official (dynamic launcher has no verified mirror checksum)",
            );
            install_fabric_like(
                &client,
                context,
                output_dir,
                skip_installer_verify,
                installer_hash,
            )
            .await
        }
        LoaderType::Quilt => {
            print_info(
                "Loader source",
                "Quilt official (mirror support is not confirmed)",
            );
            install_quilt(
                &client,
                context,
                output_dir,
                java_path,
                skip_installer_verify,
                installer_hash,
            )
            .await
        }
        LoaderType::Forge | LoaderType::NeoForge => {
            install_forge_like(
                &client,
                context,
                output_dir,
                java_path,
                skip_installer_verify,
                installer_hash,
                source,
            )
            .await
        }
    }
}

async fn install_vanilla(
    context: &ServerContext,
    output_dir: &Path,
    proxy: Option<&str>,
) -> Result<String> {
    let mut cfg = crate::core::config::Config::load()?;
    if let Some(proxy) = proxy {
        cfg.proxy_url = proxy.to_owned();
    }
    let dl = crate::net::download::Downloader::new(&cfg);
    let version =
        crate::mc::version::ensure_manifest(&dl, &context.minecraft_version, None).await?;
    if version.id != context.minecraft_version {
        bail!("Minecraft version did not resolve to the exact requested version");
    }
    let artifact = version
        .downloads
        .server
        .as_ref()
        .context("version manifest has no official server.jar download")?;
    let dest = safe_destination(output_dir, Path::new("server.jar"))?;
    dl.download_to(&artifact.url, &dest, Some(&artifact.sha1))
        .await?;
    Ok("server.jar".to_owned())
}

async fn download_file_with_progress(
    client: &Client,
    url: &str,
    output_path: &Path,
    label: &str,
    expected_hash: Option<&str>,
    skip_verify: bool,
    is_installer: bool,
) -> Result<()> {
    let access = DownloadAccess {
        origin: DownloadOrigin::Modrinth,
        api_key: None,
    };
    let response = fetch_download(client, url, access)
        .await
        .with_context(|| format!("Failed to request {label}"))?;
    check_status(&response, access)?;
    let total_size = response.content_length().unwrap_or(0);
    let pb = ProgressBar::new(total_size);
    pb.set_style(ProgressStyle::with_template(
        "{spinner:.green} [{elapsed_precise}] {bar:40.cyan/blue} {bytes}/{total_bytes} ({bytes_per_sec}, {eta}) {msg}",
    )?.progress_chars("━╸ "));
    pb.set_message(format!("Downloading: {}", label));
    // Stage on the same filesystem so failed checks never publish a running or cached artifact.
    let staging = tempfile::tempdir_in(
        output_path
            .parent()
            .context("download has no parent directory")?,
    )?;
    let staged = staging.path().join("artifact.part");
    let expected = if !skip_verify {
        expected_hash
            .map(|hash| detect_hash_algorithm(Some(hash)).map(|algorithm| (algorithm, hash)))
            .transpose()?
    } else {
        None
    };
    let (_, hash_ok) = stream_to(response, &staged, expected, |n| pb.inc(n)).await?;
    if !hash_ok {
        bail!("Installer checksum mismatch for {label}");
    }
    std::fs::rename(&staged, output_path)?;
    pb.finish_with_message(format!("{} download complete", label));

    if is_installer {
        let algorithm = select_hash_algorithm(expected_hash, skip_verify)?;
        let computed_hash = compute_hash(output_path, algorithm).await?;
        match expected_hash {
            Some(expected) if skip_verify => {
                print_warn("Installer hash verification skipped by flag.");
                println!(
                    "   Installer hash (computed): {}",
                    style(&computed_hash).cyan()
                );
                println!("   Installer hash (expected): {}", style(expected).cyan());
            }
            Some(expected) => {
                println!("   Verifying installer hash: {}", style(expected).cyan());
                verify_installer_hash(&computed_hash, expected)?;
                print_success("Installer hash verified.");
            }
            None => {
                print_warn("Installer hash not provided; skipping verification.");
                println!(
                    "   Installer SHA-256 (computed): {}",
                    style(&computed_hash).cyan()
                );
            }
        }
    }

    Ok(())
}

async fn install_fabric_like(
    client: &Client,
    context: &ServerContext,
    output_dir: &Path,
    _skip_installer_verify: bool,
    _installer_hash: Option<&str>,
) -> Result<String> {
    let base_url = format!(
        "https://meta.fabricmc.net/v2/versions/loader/{}/{}/1.0.1/server/jar",
        context.minecraft_version, context.loader_version
    );
    let jar_path = safe_destination(output_dir, Path::new("server.jar"))?;
    download_file_with_progress(
        client,
        &base_url,
        &jar_path,
        "Server Jar",
        None,
        false,
        false,
    )
    .await?;

    Ok("server.jar".to_string())
}

#[derive(Deserialize)]
struct QuiltInstallerRelease {
    version: String,
    url: String,
    hashes: QuiltInstallerHashes,
}

#[derive(Deserialize)]
struct QuiltInstallerHashes {
    sha256: String,
}

fn select_quilt_installer(releases: Vec<QuiltInstallerRelease>) -> Result<QuiltInstallerRelease> {
    let release = releases
        .into_iter()
        .find(|release| {
            !release.version.is_empty()
                && release
                    .version
                    .split('.')
                    .all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit()))
        })
        .context("No stable Quilt installer was returned by Quilt Meta")?;
    let expected_url = format!(
        "https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/{v}/quilt-installer-{v}.jar",
        v = release.version
    );
    if release.url != expected_url
        || release.hashes.sha256.len() != 64
        || !release.hashes.sha256.bytes().all(|c| c.is_ascii_hexdigit())
    {
        bail!("Invalid installer URL or checksum returned by Quilt Meta");
    }
    Ok(release)
}

async fn install_quilt(
    client: &Client,
    context: &ServerContext,
    output_dir: &Path,
    java_path: &str,
    skip_installer_verify: bool,
    installer_hash: Option<&str>,
) -> Result<String> {
    let releases: Vec<QuiltInstallerRelease> = fetch_download(
        client,
        "https://meta.quiltmc.org/v3/versions/installer",
        DownloadAccess {
            origin: DownloadOrigin::Modrinth,
            api_key: None,
        },
    )
    .await?
    .error_for_status()?
    .json()
    .await?;
    let release = select_quilt_installer(releases)?;
    let staging = tempfile::tempdir_in(output_dir)?;
    let installer = staging.path().join("quilt-installer.jar");
    download_file_with_progress(
        client,
        &release.url,
        &installer,
        "Quilt Installer",
        installer_hash.or(Some(&release.hashes.sha256)),
        skip_installer_verify,
        true,
    )
    .await?;

    let log_path = safe_destination(output_dir, Path::new("installer.log"))?;
    let log = std::fs::File::create(&log_path)?;
    let status = tokio::process::Command::new(java_path)
        .env_remove("CURSEFORGE_API_KEY")
        .args([
            "-jar",
            "quilt-installer.jar",
            "install",
            "server",
            &context.minecraft_version,
            &context.loader_version,
            "--download-server",
            "--install-dir=.",
        ])
        .current_dir(staging.path())
        .stdout(std::process::Stdio::from(log.try_clone()?))
        .stderr(std::process::Stdio::from(log))
        .status()
        .await
        .with_context(|| format!("Failed to run Quilt installer; log: {}", log_path.display()))?;
    if !status.success() {
        bail!(
            "Quilt installer exited with {}; log: {}",
            status,
            log_path.display()
        );
    }

    verify_quilt_outputs(staging.path(), &context.loader_version).with_context(|| {
        format!(
            "Quilt installer did not produce a complete installation; log: {}",
            log_path.display()
        )
    })?;
    move_installed_files(staging.path(), staging.path(), output_dir)?;
    Ok("quilt-server-launch.jar".into())
}

fn jar_manifest(path: &Path) -> Result<String> {
    let file = std::fs::File::open(path)
        .with_context(|| format!("Missing installed JAR: {}", path.display()))?;
    let mut archive = zip::ZipArchive::new(file)
        .with_context(|| format!("Invalid installed JAR: {}", path.display()))?;
    let mut manifest = String::new();
    archive
        .by_name("META-INF/MANIFEST.MF")?
        .read_to_string(&mut manifest)?;
    Ok(manifest)
}

fn verify_quilt_outputs(dir: &Path, loader_version: &str) -> Result<()> {
    if validate_relative_path(loader_version)?.components().count() != 1 {
        bail!("Invalid Quilt loader version");
    }
    jar_manifest(&dir.join("server.jar"))?;
    let manifest = jar_manifest(&dir.join("quilt-server-launch.jar"))?;
    let manifest = manifest.replace("\r\n", "\n").replace("\n ", "");
    if !manifest
        .lines()
        .any(|line| line == "Main-Class: org.quiltmc.loader.impl.launch.server.QuiltServerLauncher")
    {
        bail!("Quilt launcher JAR has an unexpected main class");
    }
    let classpath = manifest
        .lines()
        .find_map(|line| line.strip_prefix("Class-Path: "))
        .context("Quilt launcher JAR has no class path")?;
    let expected_loader = format!(
        "libraries/org/quiltmc/quilt-loader/{v}/quilt-loader-{v}.jar",
        v = loader_version
    );
    if !classpath
        .split_whitespace()
        .any(|path| path == expected_loader)
    {
        bail!(
            "Quilt launcher does not reference the requested loader version {}",
            loader_version
        );
    }
    for library in classpath.split_whitespace() {
        let path = validate_relative_path(library)?;
        let file = std::fs::File::open(dir.join(path))?;
        zip::ZipArchive::new(file)
            .with_context(|| format!("Missing or invalid Quilt library: {}", library))?;
    }
    Ok(())
}

fn move_installed_files(root: &Path, dir: &Path, output_dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let source = entry.path();
        let ty = entry.file_type()?;
        if ty.is_dir() {
            move_installed_files(root, &source, output_dir)?;
        } else if ty.is_file() {
            let relative = source.strip_prefix(root)?;
            let target = safe_destination(output_dir, relative)?;
            if relative == Path::new("user_jvm_args.txt") && target.is_file() {
                continue;
            }
            std::fs::rename(&source, &target)?;
        } else {
            bail!("Unexpected installer output: {}", source.display());
        }
    }
    Ok(())
}

fn validate_version(version: &str) -> Result<()> {
    if !version
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        || !version
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'+' | b'-'))
    {
        bail!("Invalid Minecraft or loader version: {}", version);
    }
    Ok(())
}

fn forge_artifact_version(context: &ServerContext) -> String {
    if context.loader_type == LoaderType::NeoForge {
        context.loader_version.clone()
    } else {
        format!("{}-{}", context.minecraft_version, context.loader_version)
    }
}

pub fn forge_args_file(context: &ServerContext, windows: bool) -> String {
    let coordinate = if context.loader_type == LoaderType::NeoForge {
        "net/neoforged/neoforge"
    } else {
        "net/minecraftforge/forge"
    };
    let filename = if windows {
        "win_args.txt"
    } else {
        "unix_args.txt"
    };
    format!(
        "libraries/{}/{}/{}",
        coordinate,
        forge_artifact_version(context),
        filename
    )
}

fn verify_forge_outputs(dir: &Path, context: &ServerContext) -> Result<String> {
    let modern_files = [
        "run.sh".to_string(),
        "run.bat".to_string(),
        "user_jvm_args.txt".to_string(),
        forge_args_file(context, false),
        forge_args_file(context, true),
    ];
    if modern_files.iter().all(|relative| {
        std::fs::metadata(dir.join(relative))
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0)
    }) {
        return Ok("run.sh".into());
    }
    let legacy = format!("forge-{}.jar", forge_artifact_version(context));
    if context.loader_type == LoaderType::Forge
        && !dir.join("run.sh").exists()
        && !dir.join("run.bat").exists()
        && jar_manifest(&dir.join(&legacy)).is_ok_and(|manifest| {
            manifest
                .lines()
                .any(|line| line.starts_with("Main-Class: "))
        })
    {
        return Ok(legacy);
    }
    bail!("Forge/NeoForge installer did not produce complete startup files");
}

fn forge_installer_paths(context: &ServerContext) -> (String, String) {
    let version_str = forge_artifact_version(context);
    let coordinate = if context.loader_type == LoaderType::NeoForge {
        format!(
            "net/neoforged/neoforge/{v}/neoforge-{v}-installer.jar",
            v = version_str
        )
    } else {
        format!(
            "net/minecraftforge/forge/{v}/forge-{v}-installer.jar",
            v = version_str
        )
    };
    let official = if context.loader_type == LoaderType::NeoForge {
        format!("https://maven.neoforged.net/releases/{coordinate}")
    } else {
        format!("https://maven.minecraftforge.net/{coordinate}")
    };
    (official, format!("/maven/{coordinate}"))
}

fn parse_checksum(text: &str, size: usize) -> Option<String> {
    let checksum = text.split_whitespace().next()?;
    (checksum.len() == size && checksum.bytes().all(|byte| byte.is_ascii_hexdigit()))
        .then(|| checksum.to_ascii_lowercase())
}

async fn official_installer_checksum(client: &Client, official_url: &str) -> Option<String> {
    for (suffix, size) in [("sha256", 64), ("sha1", 40)] {
        let access = DownloadAccess {
            origin: DownloadOrigin::Modrinth,
            api_key: None,
        };
        let Ok(Ok(response)) = tokio::time::timeout(
            std::time::Duration::from_secs(15),
            fetch_download(client, &format!("{official_url}.{suffix}"), access),
        )
        .await
        else {
            continue;
        };
        if !response.status().is_success() {
            continue;
        }
        let mut bytes = Vec::new();
        let mut stream = response.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let Ok(chunk) = chunk else {
                bytes.clear();
                break;
            };
            if bytes.len() + chunk.len() > 512 {
                bytes.clear();
                break;
            }
            bytes.extend_from_slice(&chunk);
        }
        if let Ok(text) = std::str::from_utf8(&bytes)
            && let Some(checksum) = parse_checksum(text, size)
        {
            return Some(checksum);
        }
    }
    None
}

async fn download_forge_installer(
    client: &Client,
    context: &ServerContext,
    output_path: &Path,
    installer_hash: Option<&str>,
    skip_verify: bool,
    source: MinecraftSource,
) -> Result<()> {
    let (official, mirror_path) = forge_installer_paths(context);
    let mirrors = source.loader_mirrors();
    let upstream_hash = if !skip_verify && installer_hash.is_none() {
        official_installer_checksum(client, &official).await
    } else {
        None
    };
    let trusted_hash = installer_hash.or(upstream_hash.as_deref());
    if !mirrors.is_empty() && skip_verify {
        print_warn(
            "Installer verification was disabled; using the official source instead of an unverified mirror.",
        );
    } else if !mirrors.is_empty() && trusted_hash.is_none() {
        print_warn("No trusted upstream installer checksum; skipping mirrors.");
    } else if let Some(hash) = trusted_hash {
        for (name, base) in mirrors {
            let label = format!("{name} ({base})");
            print_info("Loader installer source", &label);
            let url = format!("{base}{mirror_path}");
            match download_file_with_progress(
                client,
                &url,
                output_path,
                "Installer",
                Some(hash),
                false,
                true,
            )
            .await
            {
                Ok(()) => return Ok(()),
                Err(error) => print_warn(&format!(
                    "{name} installer download or verification failed: {error}. Trying the next configured source."
                )),
            }
        }
    }
    print_info("Loader installer source", "Official Maven");
    download_file_with_progress(
        client,
        &official,
        output_path,
        "Installer",
        trusted_hash,
        skip_verify,
        true,
    )
    .await
}

pub(crate) async fn ensure_neoforge_client_installer(
    mc: &str,
    loader_version: &str,
    output_path: &Path,
) -> Result<()> {
    ensure_client_installer(mc, loader_version, LoaderType::NeoForge, output_path).await
}

pub(crate) async fn ensure_forge_client_installer(
    mc: &str,
    loader_version: &str,
    output_path: &Path,
) -> Result<()> {
    ensure_client_installer(mc, loader_version, LoaderType::Forge, output_path).await
}

async fn ensure_client_installer(
    mc: &str,
    loader_version: &str,
    loader_type: LoaderType,
    output_path: &Path,
) -> Result<()> {
    validate_version(mc)?;
    validate_version(loader_version)?;
    let context = ServerContext {
        minecraft_version: mc.to_owned(),
        loader_type,
        loader_version: loader_version.to_owned(),
        override_dirs: vec![],
    };
    let cfg = crate::core::config::Config::load()?;
    let proxy = (!cfg.proxy_url.is_empty()).then_some(cfg.proxy_url.as_str());
    let client = artifact_client(proxy)?;
    let (official, _) = forge_installer_paths(&context);
    let hash = official_installer_checksum(&client, &official)
        .await
        .context("No trusted official checksum for client loader installer")?;
    if output_path.is_file()
        && compute_hash(output_path, detect_hash_algorithm(Some(&hash))?)
            .await
            .is_ok_and(|computed| computed.eq_ignore_ascii_case(&hash))
    {
        return Ok(());
    }
    download_forge_installer(
        &client,
        &context,
        output_path,
        Some(&hash),
        false,
        MinecraftSource::from_config(&cfg),
    )
    .await
}

async fn install_forge_like(
    client: &Client,
    context: &ServerContext,
    output_dir: &Path,
    java_path: &str,
    skip_installer_verify: bool,
    installer_hash: Option<&str>,
    source: MinecraftSource,
) -> Result<String> {
    let staging = tempfile::tempdir_in(output_dir)?;
    let installer_name = "installer.jar";
    let installer_path = staging.path().join(installer_name);
    download_forge_installer(
        client,
        context,
        &installer_path,
        installer_hash,
        skip_installer_verify,
        source,
    )
    .await?;

    #[cfg(target_os = "windows")]
    let script_name = "install_forge.bat";
    #[cfg(not(target_os = "windows"))]
    let script_name = "install_forge.sh";

    #[cfg(windows)]
    let script_content = format!(
        "@echo off\nsetlocal DisableDelayedExpansion\nset CURSEFORGE_API_KEY=\ncd /d \"%~dp0\"\n{} -jar {} --installServer\n",
        crate::server_pack::ops::generator::batch_quote(java_path),
        installer_name
    );
    #[cfg(not(windows))]
    let script_content = format!(
        "#!/bin/sh\nunset CURSEFORGE_API_KEY\ncd \"$(dirname \"$0\")\"\n{} -jar {} --installServer\n",
        crate::server_pack::ops::generator::shell_quote(java_path),
        installer_name
    );
    let script_path = safe_destination(output_dir, Path::new(script_name))?;
    std::fs::write(&script_path, script_content)?;
    crate::server_pack::ops::utils::make_executable(&script_path)?;

    let log_path = safe_destination(output_dir, Path::new("installer.log"))?;
    let log = std::fs::File::create(&log_path)?;
    let status = tokio::process::Command::new(java_path)
        .env_remove("CURSEFORGE_API_KEY")
        .args(["-jar", installer_name, "--installServer"])
        .current_dir(staging.path())
        .stdout(std::process::Stdio::from(log.try_clone()?))
        .stderr(std::process::Stdio::from(log))
        .status()
        .await;
    let verified = match status {
        Ok(status) if status.success() => verify_forge_outputs(staging.path(), context),
        Ok(status) => Err(anyhow::anyhow!("Installer exited with {}", status)),
        Err(error) => Err(error.into()),
    };
    let startup = match verified {
        Ok(startup) => startup,
        Err(error) => {
            let fallback = safe_destination(output_dir, Path::new(installer_name))?;
            std::fs::rename(&installer_path, fallback)?;
            print_warn("Automatic installation failed.");
            return Err(error).with_context(|| {
                format!("See {} or run {} manually", log_path.display(), script_name)
            });
        }
    };
    move_installed_files(staging.path(), staging.path(), output_dir)?;
    print_success("Forge/NeoForge installation successful!");
    Ok(startup)
}

fn detect_hash_algorithm(expected_hash: Option<&str>) -> Result<HashAlgorithm> {
    match expected_hash.map(str::len) {
        Some(40) => Ok(HashAlgorithm::Sha1),
        Some(64) | None => Ok(HashAlgorithm::Sha256),
        Some(128) => Ok(HashAlgorithm::Sha512),
        Some(length) => bail!(
            "Unsupported installer hash length {}. Expected SHA-1 (40), SHA-256 (64), or SHA-512 (128) hex characters",
            length
        ),
    }
}

fn select_hash_algorithm(expected_hash: Option<&str>, skip_verify: bool) -> Result<HashAlgorithm> {
    if skip_verify {
        return Ok(match expected_hash.map(str::len) {
            Some(40) => HashAlgorithm::Sha1,
            Some(128) => HashAlgorithm::Sha512,
            _ => HashAlgorithm::Sha256,
        });
    }

    detect_hash_algorithm(expected_hash)
}

fn verify_installer_hash(computed_hex: &str, expected_hex: &str) -> Result<()> {
    if !computed_hex.eq_ignore_ascii_case(expected_hex) {
        bail!(
            "Installer hash mismatch: expected {}, got {}",
            expected_hex,
            computed_hex
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{
        HashAlgorithm, detect_hash_algorithm, select_hash_algorithm, verify_installer_hash,
    };

    #[test]
    fn forge_mirror_paths_match_the_documented_maven_artifact_and_require_checksum() {
        let forge = crate::server_pack::models::ServerContext {
            minecraft_version: "1.20.1".into(),
            loader_type: crate::server_pack::models::LoaderType::Forge,
            loader_version: "47.3.0".into(),
            override_dirs: vec![],
        };
        let neo = crate::server_pack::models::ServerContext {
            minecraft_version: "1.21.1".into(),
            loader_type: crate::server_pack::models::LoaderType::NeoForge,
            loader_version: "21.1.181".into(),
            override_dirs: vec![],
        };
        for (context, reference) in [
            (
                &forge,
                "/maven/net/minecraftforge/forge/1.20.1-47.3.0/forge-1.20.1-47.3.0-installer.jar",
            ),
            (
                &neo,
                "/maven/net/neoforged/neoforge/21.1.181/neoforge-21.1.181-installer.jar",
            ),
        ] {
            let (_, path) = super::forge_installer_paths(context);
            assert_eq!(path, reference);
        }
        assert_eq!(
            super::parse_checksum(&"A".repeat(64), 64),
            Some("a".repeat(64))
        );
        assert!(super::parse_checksum(&"x".repeat(64), 64).is_none());
        assert!(super::parse_checksum("not found", 64).is_none());
        assert_eq!(
            crate::server_pack::sources::MinecraftSource::default().loader_mirrors(),
            [("BMCLAPI", "https://bmclapi2.bangbang93.com")]
        );
        assert!(
            crate::server_pack::sources::MinecraftSource::Official
                .loader_mirrors()
                .is_empty()
        );
    }

    #[test]
    fn rejects_invalid_version_tokens_before_installation() {
        for valid in ["1.21.1", "0.26.4", "24w04a", "0.15.1-beta+build.1"] {
            assert!(super::validate_version(valid).is_ok());
        }
        for invalid in ["", "--option", "1.20.1 --option", "../1", "1/2", "1\\2"] {
            assert!(super::validate_version(invalid).is_err());
        }
    }

    #[test]
    fn preserves_pack_jvm_overrides_but_replaces_installed_launcher_artifacts() {
        let stage = tempfile::tempdir().unwrap();
        let output = tempfile::tempdir().unwrap();
        for (file, contents) in [
            ("user_jvm_args.txt", "installer defaults"),
            ("run.sh", "official launcher"),
        ] {
            std::fs::write(stage.path().join(file), contents).unwrap();
        }
        std::fs::write(output.path().join("user_jvm_args.txt"), "-Xmx2G").unwrap();
        std::fs::write(output.path().join("run.sh"), "pack launcher").unwrap();
        super::move_installed_files(stage.path(), stage.path(), output.path()).unwrap();
        assert_eq!(
            std::fs::read_to_string(output.path().join("user_jvm_args.txt")).unwrap(),
            "-Xmx2G"
        );
        assert_eq!(
            std::fs::read_to_string(output.path().join("run.sh")).unwrap(),
            "official launcher"
        );
    }

    #[test]
    fn requires_real_forge_startup_artifacts_not_installer_exit_code() {
        let dir = tempfile::tempdir().unwrap();
        for context in [
            crate::server_pack::models::ServerContext {
                minecraft_version: "1.20.1".into(),
                loader_type: crate::server_pack::models::LoaderType::Forge,
                loader_version: "47.3.0".into(),
                override_dirs: vec![],
            },
            crate::server_pack::models::ServerContext {
                minecraft_version: "1.21.1".into(),
                loader_type: crate::server_pack::models::LoaderType::NeoForge,
                loader_version: "21.1.172".into(),
                override_dirs: vec![],
            },
        ] {
            assert!(super::verify_forge_outputs(dir.path(), &context).is_err());
            for relative in ["run.sh", "run.bat", "user_jvm_args.txt"] {
                std::fs::write(dir.path().join(relative), b"verified fixture artifact").unwrap();
            }
            for windows in [false, true] {
                let path = dir.path().join(super::forge_args_file(&context, windows));
                std::fs::create_dir_all(path.parent().unwrap()).unwrap();
                std::fs::write(path, b"verified fixture artifact").unwrap();
            }
            assert_eq!(
                super::verify_forge_outputs(dir.path(), &context).unwrap(),
                "run.sh"
            );
        }
    }

    #[test]
    fn selects_stable_quilt_installer_from_official_metadata() {
        let json = format!(
            r#"[{{"version":"0.16.0-beta","url":"unused","hashes":{{"sha256":"unused"}}}},
             {{"version":"0.15.1","url":"https://maven.quiltmc.org/repository/release/org/quiltmc/quilt-installer/0.15.1/quilt-installer-0.15.1.jar","hashes":{{"sha256":"{}"}}}}]"#,
            "a".repeat(64)
        );
        let release = super::select_quilt_installer(serde_json::from_str(&json).unwrap()).unwrap();
        assert_eq!(release.version, "0.15.1");
        let bad = json.replace("https://maven.quiltmc.org", "https://example.invalid");
        assert!(super::select_quilt_installer(serde_json::from_str(&bad).unwrap()).is_err());
    }

    #[test]
    fn rejects_missing_or_wrong_quilt_runtime_artifacts() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert!(super::verify_quilt_outputs(root, "0.26.4").is_err());
        let relative = "libraries/org/quiltmc/quilt-loader/0.26.4/quilt-loader-0.26.4.jar";
        let library = root.join(relative);
        std::fs::create_dir_all(library.parent().unwrap()).unwrap();
        let basic = [("META-INF/MANIFEST.MF", b"Manifest-Version: 1.0\n" as &[u8])];
        crate::server_pack::utils::write_fixture_archive(&root.join("server.jar"), &basic);
        let launcher = format!(
            "Manifest-Version: 1.0\r\nMain-Class: org.quiltmc.loader.impl.launch.server.QuiltServerLauncher\r\nClass-Path: {relative}\r\n"
        );
        crate::server_pack::utils::write_fixture_archive(
            &root.join("quilt-server-launch.jar"),
            &[("META-INF/MANIFEST.MF", launcher.as_bytes())],
        );
        assert!(super::verify_quilt_outputs(root, "0.26.4").is_err());
        crate::server_pack::utils::write_fixture_archive(&library, &basic);
        assert!(super::verify_quilt_outputs(root, "0.26.4").is_ok());
        assert!(super::verify_quilt_outputs(root, "0.26.5").is_err());
    }

    #[test]
    fn detects_supported_installer_hash_lengths() {
        assert_eq!(
            detect_hash_algorithm(Some(&"a".repeat(40))).unwrap(),
            HashAlgorithm::Sha1
        );
        assert_eq!(
            detect_hash_algorithm(Some(&"b".repeat(64))).unwrap(),
            HashAlgorithm::Sha256
        );
        assert_eq!(
            detect_hash_algorithm(Some(&"c".repeat(128))).unwrap(),
            HashAlgorithm::Sha512
        );
    }

    #[test]
    fn rejects_invalid_installer_hash_lengths() {
        assert!(detect_hash_algorithm(Some("abc")).is_err());
    }

    #[test]
    fn compares_installer_hashes_case_insensitively() {
        assert!(verify_installer_hash("deadbeef", "DEADBEEF").is_ok());
        assert!(verify_installer_hash("deadbeef", "DEADBEEE").is_err());
    }

    #[test]
    fn skip_verify_falls_back_without_rejecting_unknown_hash_length() {
        assert_eq!(
            select_hash_algorithm(Some("abc"), true).unwrap(),
            HashAlgorithm::Sha256
        );
    }
}

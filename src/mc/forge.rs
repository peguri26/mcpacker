//! Forge client installation uses the publisher's verified headless installer.
//! A dedicated temporary launcher tree keeps installation separate from the user's
//! launcher, accounts, and existing mcv instances.
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::core::paths;
use crate::mc::manifest::{Artifact, Library, VersionJson, maven_path};
use crate::mc::rules::rules_match;
use crate::mc::version::{
    checked_version_json, load_cached_profile, validate_version_id, write_profile_atomic,
};
use crate::net::download::{Downloader, Job};
use crate::server_pack::utils::{
    OutputLock, create_safe_output_root, safe_destination, validate_relative_path,
};

const PROMOTIONS: &str =
    "https://files.minecraftforge.net/net/minecraftforge/forge/promotions_slim.json";
const MAVEN_META: &str =
    "https://maven.minecraftforge.net/net/minecraftforge/forge/maven-metadata.xml";

#[derive(Deserialize)]
struct Promotions {
    promos: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct InstallProfile {
    minecraft: String,
    version: String,
    #[serde(default)]
    libraries: Vec<Library>,
    #[serde(default)]
    data: BTreeMap<String, SideData>,
}
#[derive(Deserialize)]
struct SideData {
    #[serde(default)]
    client: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct InstallReceipt {
    version_json_sha1: String,
    artifacts: BTreeMap<String, String>,
}

pub async fn latest_version_for_mc(dl: &Downloader, mc: &str) -> Result<String> {
    validate_version_id(mc)?;
    if let Ok(text) = dl.get_text(PROMOTIONS).await
        && let Ok(p) = serde_json::from_str::<Promotions>(&text)
        && let Some(v) = p
            .promos
            .get(&format!("{mc}-latest"))
            .or_else(|| p.promos.get(&format!("{mc}-recommended")))
    {
        return normalize_loader(mc, v);
    }
    let text = dl.get_text(MAVEN_META).await?;
    let prefix = format!("{mc}-");
    text.split("<version>")
        .skip(1)
        .filter_map(|s| s.split_once("</version>").map(|(v, _)| v.trim()))
        .filter_map(|v| v.strip_prefix(&prefix))
        .filter(|v| !v.is_empty())
        .last()
        .map(|v| normalize_loader(mc, v))
        .context("No compatible Forge loader found for this Minecraft version")?
}

fn normalize_loader(mc: &str, input: &str) -> Result<String> {
    validate_version_id(mc)?;
    validate_version_id(input)?;
    let ver = input.strip_prefix(&format!("{mc}-")).unwrap_or(input);
    // Forge's Maven versions are <Minecraft>-<loader>; never silently combine
    // an already qualified different Minecraft release with the requested one.
    if ver.is_empty() || ver.starts_with('-') || ver.contains('-') && ver.starts_with("1.") {
        bail!("Forge loader version does not match the selected Minecraft release");
    }
    Ok(ver.into())
}

pub(crate) fn profile_id(mc: &str, loader: &str) -> String {
    format!("{mc}-forge-{loader}")
}

pub async fn ensure_installed(
    dl: &Downloader,
    mc: &str,
    loader_ver: Option<&str>,
) -> Result<VersionJson> {
    validate_version_id(mc)?;
    let loader = match loader_ver {
        Some(v) => normalize_loader(mc, v)?,
        None => latest_version_for_mc(dl, mc).await?,
    };
    let id = profile_id(mc, &loader);
    validate_version_id(&id)?;
    let work = paths::cache_dir()
        .join("installers")
        .join(format!("forge-{mc}-{loader}"));
    let _lock = OutputLock::acquire(&work)?;
    if let Some(profile) = load_cached_profile(&id, mc)?
        && receipt_is_complete(&profile)?
    {
        return Ok(profile);
    }

    let vanilla_json = checked_version_json(mc)?;
    let vanilla: VersionJson = serde_json::from_reader(
        File::open(&vanilla_json)
            .context("Install the vanilla client runtime before installing Forge")?,
    )?;
    if vanilla.id != mc {
        bail!("Cached vanilla client manifest has the wrong version id");
    }
    let vanilla_jar = paths::version_jar_path(mc);
    let vanilla_sha1 = &vanilla
        .downloads
        .client
        .as_ref()
        .context("Missing vanilla client download")?
        .sha1;
    if !valid_sha1(vanilla_sha1) || !same_hash(&vanilla_jar, vanilla_sha1) {
        bail!("Vanilla client jar is missing or corrupt; install its exact version first");
    }

    let installer = safe_destination(&work, Path::new("installer.jar"))?;
    crate::server_pack::ops::installer::ensure_forge_client_installer(mc, &loader, &installer)
        .await?;
    let profile: InstallProfile = read_zip_json(&installer, "install_profile.json")
        .context("This Forge installer does not expose the supported client install profile")?;
    let template = normalize_version_profile(read_zip_json(&installer, "version.json")?)
        .context("This Forge installer does not publish a modern client version profile")?;
    validate_profile(&profile, &template, mc, &loader)?;

    let stage = tempfile::tempdir_in(&work)?;
    let root = stage.path();
    fs::write(root.join("launcher_profiles.json"), br#"{"profiles":{}}"#)?;
    let stage_versions = root.join("versions");
    create_safe_output_root(&stage_versions)?;
    let stage_json = safe_destination(&stage_versions, &Path::new(mc).join(format!("{mc}.json")))?;
    fs::copy(&vanilla_json, stage_json)?;
    let stage_jar = safe_destination(&stage_versions, &Path::new(mc).join(format!("{mc}.jar")))?;
    fs::copy(&vanilla_jar, stage_jar)?;
    let stage_libraries = root.join("libraries");
    create_safe_output_root(&stage_libraries)?;

    let expected = prepare_libraries(dl, &stage_libraries, &profile, &template).await?;
    let java =
        crate::java::resolve_java(vanilla.java_version.as_ref().map_or(8, |j| j.major_version))?;
    run_client_installer(&java, &installer, root).await?;

    let generated = normalize_version_profile(serde_json::from_reader(
        File::open(root.join("versions").join(&id).join(format!("{id}.json")))
            .context("Forge installer did not write the requested client profile")?,
    )?)?;
    validate_profile(&profile, &generated, mc, &loader)?;
    if serde_json::to_vec(&generated)? != serde_json::to_vec(&template)? {
        bail!("Forge installer wrote a profile different from its verified archive");
    }
    let artifacts = inspect_stage(&stage_libraries, &expected)?;
    verify_runtime_libraries(&generated.libraries, &artifacts)?;
    verify_declared_outputs(&profile, &artifacts)?;

    // Publish only a completely checked staging tree. Files use both the
    // content bucket and the exact Maven location required by Forge's module path.
    publish_artifacts(&stage_libraries, &artifacts)?;
    let receipt = InstallReceipt {
        version_json_sha1: crate::util::sha1_hex(&serde_json::to_vec_pretty(&generated)?),
        artifacts,
    };
    let receipt_path = receipt_path(&id)?;
    let mut temp = tempfile::NamedTempFile::new_in(
        receipt_path.parent().context("Missing profile directory")?,
    )?;
    temp.write_all(&serde_json::to_vec(&receipt)?)?;
    temp.persist(receipt_path)?;
    write_profile_atomic(&generated)?;
    crate::util::info(format!("installed Forge loader {loader}"));
    Ok(generated)
}

fn validate_profile(
    profile: &InstallProfile,
    version: &VersionJson,
    mc: &str,
    loader: &str,
) -> Result<()> {
    let id = profile_id(mc, loader);
    if profile.minecraft != mc
        || profile.version != id
        || version.id != id
        || version.inherits_from.as_deref() != Some(mc)
        || version.main_class.as_deref().is_none_or(str::is_empty)
    {
        bail!("Forge installer profile does not match the requested Minecraft/loader versions");
    }
    Ok(())
}

/// Forge's child profile can contain an empty logging object instead of
/// omitting it. This is an inheritance marker, not a malformed client log file.
fn normalize_version_profile(mut value: serde_json::Value) -> Result<VersionJson> {
    if value
        .get("logging")
        .and_then(serde_json::Value::as_object)
        .is_some_and(|logging| logging.is_empty())
    {
        value["logging"] = serde_json::Value::Null;
    }
    serde_json::from_value(value).context("Invalid Forge client version profile")
}

fn read_zip_json<T: for<'de> Deserialize<'de>>(path: &Path, name: &str) -> Result<T> {
    let mut archive = zip::ZipArchive::new(File::open(path)?)?;
    let mut file = archive.by_name(name)?;
    let mut data = String::new();
    file.read_to_string(&mut data)?;
    serde_json::from_str(&data).with_context(|| format!("Invalid installer entry {name}"))
}

fn valid_sha1(value: &str) -> bool {
    value.len() == 40 && value.bytes().all(|b| b.is_ascii_hexdigit())
}

fn same_hash(path: &Path, expected: &str) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && !m.file_type().is_symlink())
        && crate::util::sha1_file(path).is_ok_and(|h| h.eq_ignore_ascii_case(expected))
}

fn maven_relative(lib: &Library, a: &Artifact) -> Result<String> {
    let rel = a.path.clone().unwrap_or_else(|| maven_path(&lib.name));
    validate_relative_path(&rel)?;
    Ok(rel)
}

fn source_url(url: &str) -> Result<()> {
    let parsed =
        reqwest::Url::parse(url).map_err(|_| anyhow::anyhow!("Invalid Forge artifact URL"))?;
    if parsed.scheme() != "https"
        || parsed.port_or_known_default() != Some(443)
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
    {
        bail!("Non-public or non-HTTPS URL in Forge installer");
    }
    Ok(())
}

async fn prepare_libraries(
    dl: &Downloader,
    stage: &Path,
    profile: &InstallProfile,
    version: &VersionJson,
) -> Result<BTreeMap<String, String>> {
    let mut expected = BTreeMap::new();
    let mut jobs = BTreeMap::new();
    for lib in profile.libraries.iter().chain(&version.libraries) {
        if lib.rules.as_ref().is_some_and(|rules| !rules_match(rules)) {
            continue;
        }
        let a = lib
            .downloads
            .as_ref()
            .and_then(|d| d.artifact.as_ref())
            .with_context(|| format!("Unsupported legacy Forge library {}", lib.name))?;
        let rel = maven_relative(lib, a)?;
        if !valid_sha1(&a.sha1) {
            if a.url.is_empty() && a.sha1.is_empty() {
                continue; // an installer-generated output without a declared digest
            }
            bail!("Forge library lacks a trusted digest: {}", lib.name);
        }
        let sha = a.sha1.to_ascii_lowercase();
        if let Some(old) = expected.insert(rel.clone(), sha.clone())
            && old != sha
        {
            bail!("Conflicting Forge Maven digests for {}", lib.name);
        }
        if a.url.is_empty() {
            continue; // embedded/generated: the official installer supplies this file
        }
        source_url(&a.url)?;
        let dest = safe_destination(stage, Path::new(&rel))?;
        let bucket = paths::library_path(&rel, &sha);
        let flat = paths::flat_library_path(&rel);
        if same_hash(&bucket, &sha) {
            fs::copy(bucket, dest)?;
        } else if same_hash(&flat, &sha) {
            fs::copy(flat, dest)?;
        } else {
            jobs.insert(
                rel,
                Job {
                    url: a.url.clone(),
                    dest,
                    sha1: Some(sha),
                },
            );
        }
    }
    dl.download_many(jobs.into_values().collect()).await?;
    Ok(expected)
}

async fn run_client_installer(java: &Path, installer: &Path, root: &Path) -> Result<()> {
    let mut command = tokio::process::Command::new(java);
    command.current_dir(root).kill_on_drop(true);
    command
        .env("HOME", root)
        .env_remove("CURSEFORGE_API_KEY")
        .env_remove("JAVA_TOOL_OPTIONS")
        .env_remove("_JAVA_OPTIONS")
        .env_remove("JDK_JAVA_OPTIONS");
    command
        .arg(format!("-Duser.home={}", root.display()))
        .arg("-Djava.awt.headless=true")
        .arg("-jar")
        .arg(installer)
        .arg("--installClient")
        .arg(root);
    let output = tokio::time::timeout(std::time::Duration::from_secs(1200), command.output())
        .await
        .context("Forge client installer timed out")??;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let tail = stderr
            .lines()
            .chain(stdout.lines())
            .rev()
            .take(16)
            .collect::<Vec<_>>();
        bail!(
            "Forge client installer failed ({}): {}",
            output.status,
            tail.into_iter().rev().collect::<Vec<_>>().join("\n")
        );
    }
    Ok(())
}

fn collect_stage_files(root: &Path, dir: &Path, out: &mut BTreeMap<String, String>) -> Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let kind = entry.file_type()?;
        let rel = path
            .strip_prefix(root)?
            .to_str()
            .context("Invalid staged library path")?
            .replace('\\', "/");
        validate_relative_path(&rel)?;
        if kind.is_symlink() {
            bail!("Forge installer emitted a symbolic library path");
        }
        if kind.is_dir() {
            collect_stage_files(root, &path, out)?;
        } else if kind.is_file() {
            out.insert(rel, crate::util::sha1_file(&path)?);
        } else {
            bail!("Forge installer emitted a non-regular library file");
        }
    }
    Ok(())
}

fn inspect_stage(
    root: &Path,
    expected: &BTreeMap<String, String>,
) -> Result<BTreeMap<String, String>> {
    let mut files = BTreeMap::new();
    collect_stage_files(root, root, &mut files)?;
    if files.is_empty() {
        bail!("Forge installer produced no libraries");
    }
    for (rel, sha1) in expected {
        if let Some(actual) = files.get(rel)
            && !actual.eq_ignore_ascii_case(sha1)
        {
            bail!("Forge installed artifact checksum mismatch: {rel}");
        }
    }
    Ok(files)
}

fn verify_runtime_libraries(libs: &[Library], files: &BTreeMap<String, String>) -> Result<()> {
    for lib in libs {
        if lib.rules.as_ref().is_some_and(|rules| !rules_match(rules)) {
            continue;
        }
        let a = lib
            .downloads
            .as_ref()
            .and_then(|d| d.artifact.as_ref())
            .with_context(|| format!("Unsupported legacy runtime library {}", lib.name))?;
        let rel = maven_relative(lib, a)?;
        let actual = files
            .get(&rel)
            .with_context(|| format!("Forge runtime library not produced: {rel}"))?;
        if !a.sha1.is_empty() && !actual.eq_ignore_ascii_case(&a.sha1) {
            bail!("Forge runtime library checksum mismatch: {rel}");
        }
    }
    Ok(())
}

fn verify_declared_outputs(
    profile: &InstallProfile,
    files: &BTreeMap<String, String>,
) -> Result<()> {
    for (key, value) in &profile.data {
        let Some(output) = key.strip_suffix("_SHA") else {
            continue;
        };
        let sha = value.client.trim_matches('\'');
        let Some(coord) = profile
            .data
            .get(output)
            .and_then(|d| d.client.strip_prefix('[')?.strip_suffix(']'))
        else {
            continue;
        };
        if !valid_sha1(sha) {
            continue;
        }
        let rel = maven_path(coord);
        validate_relative_path(&rel)?;
        if !files.get(&rel).is_some_and(|h| h.eq_ignore_ascii_case(sha)) {
            bail!("Forge processor did not generate the checksum-pinned output {output}");
        }
    }
    Ok(())
}

fn install_file(src: &Path, dest: &Path, sha: &str) -> Result<()> {
    if same_hash(dest, sha) {
        return Ok(());
    }
    let mut temp =
        tempfile::NamedTempFile::new_in(dest.parent().context("Missing library parent")?)?;
    std::io::copy(&mut File::open(src)?, temp.as_file_mut())?;
    if !same_hash(temp.path(), sha) {
        bail!("Staged library changed during publication");
    }
    temp.persist(dest)?;
    Ok(())
}

fn publish_artifacts(stage: &Path, artifacts: &BTreeMap<String, String>) -> Result<()> {
    let root = paths::libraries_dir();
    create_safe_output_root(&root)?;
    for (rel, sha) in artifacts {
        let src = stage.join(rel);
        let flat = safe_destination(&root, Path::new(rel))?;
        let bucket = paths::library_path(rel, sha);
        let bucket = safe_destination(&root, bucket.strip_prefix(&root)?)?;
        install_file(&src, &bucket, sha)?;
        install_file(&bucket, &flat, sha)?;
    }
    Ok(())
}

fn receipt_path(id: &str) -> Result<PathBuf> {
    let profile = checked_version_json(id)?;
    let root = paths::versions_dir();
    safe_destination(
        &root,
        profile
            .strip_prefix(&root)?
            .parent()
            .context("Missing profile dir")?
            .join("mcv-forge-install.json")
            .as_path(),
    )
}

fn receipt_is_complete(profile: &VersionJson) -> Result<bool> {
    let file = receipt_path(&profile.id)?;
    if !file.exists() {
        return Ok(false);
    }
    let Ok(receipt) = serde_json::from_reader::<_, InstallReceipt>(File::open(file)?) else {
        return Ok(false);
    };
    if receipt.artifacts.is_empty()
        || !same_hash(
            &checked_version_json(&profile.id)?,
            &receipt.version_json_sha1,
        )
    {
        return Ok(false);
    }
    let root = paths::libraries_dir();
    create_safe_output_root(&root)?;
    for (rel, sha) in receipt.artifacts {
        validate_relative_path(&rel)?;
        if !valid_sha1(&sha) {
            return Ok(false);
        }
        let flat = safe_destination(&root, Path::new(&rel))?;
        let bucket = paths::library_path(&rel, &sha);
        let bucket = safe_destination(&root, bucket.strip_prefix(&root)?)?;
        if !same_hash(&flat, &sha) || !same_hash(&bucket, &sha) {
            return Ok(false);
        }
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn forge_requires_exact_client_profile_id_and_parent() {
        let install: InstallProfile =
            serde_json::from_str(r#"{"minecraft":"1.20.1","version":"1.20.1-forge-47.3.0"}"#)
                .unwrap();
        let profile:VersionJson=serde_json::from_str(r#"{"id":"1.20.1-forge-47.3.0","inheritsFrom":"1.20.1","mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher"}"#).unwrap();
        assert!(validate_profile(&install, &profile, "1.20.1", "47.3.0").is_ok());
        assert!(validate_profile(&install, &profile, "1.20.1", "47.3.1").is_err());
        assert!(validate_profile(&install, &profile, "1.21.1", "47.3.0").is_err());
        assert_eq!(
            normalize_loader("1.20.1", "1.20.1-47.3.0").unwrap(),
            "47.3.0"
        );
        assert!(normalize_loader("1.20.1", "1.21.1-51.0.0").is_err());
        assert!(normalize_loader("1.20.1", "../evil").is_err());
    }

    #[test]
    fn official_empty_logging_inherits_and_nonempty_logging_is_preserved() {
        let empty = serde_json::json!({
            "id":"1.20.1-forge-47.3.0","inheritsFrom":"1.20.1",
            "mainClass":"cpw.mods.bootstraplauncher.BootstrapLauncher","logging":{}
        });
        assert!(
            normalize_version_profile(empty.clone())
                .unwrap()
                .logging
                .is_none()
        );
        let mut present = empty;
        present["logging"] = serde_json::json!({"client":{
            "argument":"-Dlog4j.configurationFile=${path}","file":{
                "url":"https://fixture.invalid/log.xml","sha1":"a".repeat(40),"size":12,"path":"log.xml"}
        }});
        assert!(
            normalize_version_profile(present)
                .unwrap()
                .logging
                .is_some()
        );
    }

    #[test]
    fn staged_artifacts_are_verified_before_publication() {
        let root = tempfile::tempdir().unwrap();
        let rel = "net/minecraftforge/forge/1.20.1-47.3.0/forge-1.20.1-47.3.0-client.jar";
        let file = safe_destination(root.path(), Path::new(rel)).unwrap();
        fs::write(&file, b"patched").unwrap();
        let sha = crate::util::sha1_hex(b"patched");
        let actual =
            inspect_stage(root.path(), &BTreeMap::from([(rel.into(), sha.clone())])).unwrap();
        assert_eq!(actual.get(rel), Some(&sha));
        let install:InstallProfile=serde_json::from_str(&format!(
            r#"{{"minecraft":"1.20.1","version":"1.20.1-forge-47.3.0","data":{{"PATCHED":{{"client":"[net.minecraftforge:forge:1.20.1-47.3.0:client]"}},"PATCHED_SHA":{{"client":"'{}'"}}}}}}"#,sha)).unwrap();
        assert!(verify_declared_outputs(&install, &actual).is_ok());
        assert!(verify_declared_outputs(&install, &BTreeMap::new()).is_err());
        fs::write(file, b"bad").unwrap();
        assert!(inspect_stage(root.path(), &BTreeMap::from([(rel.into(), sha)])).is_err());
    }
}

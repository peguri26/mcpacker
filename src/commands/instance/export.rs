use std::collections::{BTreeMap, HashSet};
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::Serialize;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use crate::core::instance::Instance;
use crate::core::lock::{Lock, LockedMod};
use crate::mc::source::parse_project;
use crate::server_pack::utils::validate_relative_path;
use crate::util;

#[derive(Serialize)]
struct MrpackIndex {
    #[serde(rename = "formatVersion")]
    format_version: u32,
    game: String,
    #[serde(rename = "versionId")]
    version_id: String,
    name: String,
    summary: String,
    files: Vec<MrpackFile>,
    dependencies: BTreeMap<String, String>,
}

#[derive(Serialize)]
struct MrpackFile {
    path: String,
    hashes: BTreeMap<String, String>,
    #[serde(rename = "fileSize")]
    file_size: u64,
    downloads: Vec<String>,
    /// Per-file environment, part of the .mrpack format: without it a client-only mod is
    /// indistinguishable from a shared one, and other launchers will happily install it on a
    /// dedicated server.
    env: MrpackEnv,
}

#[derive(Serialize)]
struct MrpackEnv {
    client: String,
    server: String,
}

pub async fn run(output: Option<&str>, include_saves: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;
    let cfg = crate::core::config::Config::load()?;
    let dl = crate::net::download::Downloader::new(&cfg);

    let sanitized_name = inst
        .instance
        .name
        .replace(|c: char| !c.is_alphanumeric() && c != '-' && c != '_', "_");
    let dest_path = output
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(format!("{sanitized_name}.mrpack")));

    crate::util::info(format!(
        "exporting modpack for '{}' (mc={}, loader={})...",
        inst.instance.name, inst.instance.minecraft, inst.instance.loader
    ));

    // 1. Build dependencies map for index.
    // The resolved id from the lock is what this instance actually runs; `mcv.toml` may hold an
    // alias like "latest-release" that no launcher understands, and inventing a loader version
    // when none is pinned would describe a pack nobody is running.
    let mc_id = if lock.minecraft.id.is_empty() {
        inst.instance.minecraft.clone()
    } else {
        lock.minecraft.id.clone()
    };
    let mut dependencies = BTreeMap::new();
    dependencies.insert("minecraft".to_string(), mc_id.clone());
    if inst.instance.loader != "none" {
        let key = match inst.instance.loader.as_str() {
            "fabric" => "fabric-loader",
            "neoforge" => "neoforge",
            "quilt" => "quilt-loader",
            other => other,
        };
        let pinned = inst.instance.loader_version.clone();
        let mut resolved = pinned.clone().or_else(|| {
            crate::mc::version::installed_loader_version(&mc_id, &inst.instance.loader)
        });
        if resolved.is_none() {
            // Nothing cached and nothing pinned: ask the loader's metadata service for the
            // build this instance would run, rather than fabricating or omitting it.
            resolved =
                crate::mc::version::latest_loader_version(&dl, &mc_id, &inst.instance.loader).await;
        }
        match resolved {
            Some(ver) => {
                if pinned.is_none() {
                    crate::util::info(format!(
                        "loader version is not pinned in mcv.toml; exporting {key} {ver}"
                    ));
                }
                dependencies.insert(key.to_string(), ver);
            }
            None => crate::util::warn(format!(
                "could not determine which {key} build this instance uses: the exported pack will\
                 import as vanilla. Run the instance once, or pin loader_version in mcv.toml."
            )),
        }
    }

    let (index_files, local_overrides, tracked) = collect_pack_files(&dir, &lock)?;

    let index = MrpackIndex {
        format_version: 1,
        game: "minecraft".to_string(),
        version_id: format!("1.0.0-{}", chrono_compact()),
        name: inst.instance.name.clone(),
        summary: format!("Exported by mcv for Minecraft {mc_id}"),
        files: index_files,
        dependencies,
    };

    let override_count = write_pack(
        &dir,
        &dest_path,
        &index,
        &local_overrides,
        &tracked,
        include_saves,
    )?;

    let final_size = std::fs::metadata(&dest_path)?.len();
    crate::util::info(format!(
        "modpack exported successfully to {} ({:.2} MB, {} mods indexed, {} override files)",
        dest_path.display(),
        final_size as f64 / 1_048_576.0,
        index.files.len(),
        override_count
    ));

    Ok(())
}

type LocalOverrides = Vec<(PathBuf, String)>;

fn lock_path(m: &LockedMod) -> Result<(PathBuf, String)> {
    let relative = m.relative_path()?;
    let zip_path = relative
        .components()
        .map(|component| {
            component
                .as_os_str()
                .to_str()
                .context("Non-UTF-8 lock path")
        })
        .collect::<Result<Vec<_>>>()?
        .join("/");
    Ok((relative, zip_path))
}

fn portable_urls(m: &LockedMod) -> Result<Vec<String>> {
    // CurseForge files need their own authorized metadata/distribution path.
    // Never publish a signed/authenticated URL or embed a restricted jar in an
    // anonymous Modrinth pack. Report the unsupported conversion instead.
    if m.is_curseforge() {
        bail!(
            "Cannot export CurseForge entry '{}' as an anonymous Modrinth pack",
            m.filename
        );
    }
    let mut urls = Vec::new();
    for url in std::iter::once(&m.url).chain(&m.fallback_urls) {
        if url.is_empty() {
            continue;
        }
        let parsed = reqwest::Url::parse(url)
            .map_err(|_| anyhow::anyhow!("Invalid download URL for '{}'", m.filename))?;
        let host = parsed.host_str().unwrap_or_default();
        if host == "forgecdn.net"
            || host.ends_with(".forgecdn.net")
            || host == "curseforge.com"
            || host.ends_with(".curseforge.com")
            || host == "mcimirror.top"
            || host.ends_with(".mcimirror.top")
        {
            bail!(
                "Cannot export CurseForge distribution URL for '{}'",
                m.filename
            );
        }
        if parsed.scheme() != "https"
            || parsed.host_str().is_none()
            || !parsed.username().is_empty()
            || parsed.password().is_some()
            || parsed.query().is_some()
            || parsed.fragment().is_some()
        {
            bail!(
                "Non-portable, authenticated, or private download URL for '{}'",
                m.filename
            );
        }
        let (project, version) = crate::server_pack::parsers::modrinth::parse_modrinth_url(url);
        let expected_project = parse_project(&m.project_id).1;
        if (!project.is_empty() && !expected_project.is_empty() && project != expected_project)
            || (!version.is_empty() && !m.version_id.is_empty() && version != m.version_id)
        {
            bail!(
                "Download URL conflicts with pinned identity for '{}'",
                m.filename
            );
        }
        if !urls.contains(url) {
            urls.push(url.clone());
        }
    }
    Ok(urls)
}

fn readable_file(root: &Path, relative: &Path) -> Result<PathBuf> {
    let mut source = root.to_path_buf();
    let mut components = relative.components().peekable();
    while let Some(component) = components.next() {
        source.push(component.as_os_str());
        let metadata = std::fs::symlink_metadata(&source)
            .with_context(|| format!("Missing export file: {}", relative.display()))?;
        if metadata.file_type().is_symlink()
            || (if components.peek().is_some() {
                !metadata.is_dir()
            } else {
                !metadata.is_file()
            })
        {
            bail!("Invalid or symbolic export path: {}", relative.display());
        }
    }
    Ok(source)
}

fn export_env(m: &LockedMod) -> Result<MrpackEnv> {
    let (client, server) = match m.side.as_str() {
        "client" => ("required", "unsupported"),
        "server" => ("unsupported", "required"),
        "both" => ("required", "required"),
        other => bail!("Invalid lock environment '{other}' for '{}'", m.filename),
    };
    let client = m.client_env.as_deref().unwrap_or(client);
    let server = m.server_env.as_deref().unwrap_or(server);
    if !matches!(client, "required" | "optional" | "unsupported")
        || !matches!(server, "required" | "optional" | "unsupported")
        || (client == "unsupported" && server == "unsupported")
    {
        bail!("Invalid per-side environment for '{}'", m.filename);
    }
    Ok(MrpackEnv {
        client: client.into(),
        server: server.into(),
    })
}

fn collect_pack_files(
    dir: &Path,
    lock: &Lock,
) -> Result<(Vec<MrpackFile>, LocalOverrides, HashSet<String>)> {
    let mut index_files = Vec::new();
    let mut local_overrides = Vec::new();
    let mut tracked = HashSet::new();
    for m in &lock.mods {
        let (relative, zip_path) = lock_path(m)?;
        if !tracked.insert(zip_path.to_lowercase()) {
            bail!("Conflicting lock export path: {zip_path}");
        }
        let downloads = portable_urls(m)?;
        let local_file = m.destination(dir)?;
        // Unlike the sync destination helper, this check must never create
        // directories or follow symbolic links while reading export data.
        readable_file(dir, &relative)?;
        if !downloads.is_empty() {
            if m.url.is_empty() {
                bail!(
                    "Download alternatives without a primary URL for '{}'",
                    m.filename
                );
            }
            let sha1 = util::sha1_file(&local_file)?;
            if !m.sha1.is_empty() && !m.sha1.eq_ignore_ascii_case(&sha1) {
                bail!(
                    "Locked file '{}' does not match its recorded SHA-1; repair it before exporting",
                    m.filename
                );
            }
            let sha512 = util::sha512_file(&local_file)?;
            let hashes = BTreeMap::from([("sha1".into(), sha1), ("sha512".into(), sha512)]);
            let env = export_env(m)?;
            index_files.push(MrpackFile {
                path: zip_path,
                hashes,
                file_size: std::fs::metadata(&local_file)?.len(),
                downloads,
                env,
            });
        } else {
            let env = export_env(m)?;
            let prefix = match (env.client.as_str(), env.server.as_str()) {
                ("unsupported", _) => "server-overrides",
                (_, "unsupported") => "client-overrides",
                _ => "overrides",
            };
            local_overrides.push((local_file, format!("{prefix}/{zip_path}")));
        }
    }
    Ok((index_files, local_overrides, tracked))
}

fn write_pack(
    dir: &Path,
    dest_path: &Path,
    index: &MrpackIndex,
    local_overrides: &[(PathBuf, String)],
    tracked: &HashSet<String>,
    include_saves: bool,
) -> Result<usize> {
    let parent = dest_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    std::fs::create_dir_all(parent)?;
    let temp = tempfile::NamedTempFile::new_in(parent)?;
    let mut zip = ZipWriter::new(temp.as_file().try_clone()?);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("modrinth.index.json", options)?;
    zip.write_all(&serde_json::to_vec_pretty(index)?)?;
    let mut override_count = 0;
    for (src, archive_path) in local_overrides {
        zip.start_file(archive_path, options)?;
        std::io::copy(&mut File::open(src)?, &mut zip)?;
        override_count += 1;
    }

    // Do not export an already indexed/local lock entry a second time as an
    // override. This would shadow the downloaded artifact or produce duplicates.
    let mut override_dirs = vec!["config", "resourcepacks", "shaderpacks"];
    if include_saves {
        override_dirs.push("saves");
    }
    for od in override_dirs {
        let full_dir = dir.join(od);
        if full_dir.is_dir() {
            if std::fs::symlink_metadata(&full_dir)?
                .file_type()
                .is_symlink()
            {
                bail!("Symbolic override directory: {od}");
            }
            override_count += zip_directory_recursive(&full_dir, od, &mut zip, options, tracked)?;
        }
    }

    if !tracked.contains("options.txt") && dir.join("options.txt").is_file() {
        let options_file = readable_file(dir, Path::new("options.txt"))?;
        zip.start_file("overrides/options.txt", options)?;
        std::io::copy(&mut File::open(options_file)?, &mut zip)?;
        override_count += 1;
    }
    zip.finish()?;
    temp.persist(dest_path)?;
    Ok(override_count)
}

fn zip_directory_recursive(
    dir: &Path,
    prefix: &str,
    zip: &mut ZipWriter<File>,
    options: SimpleFileOptions,
    tracked: &HashSet<String>,
) -> Result<usize> {
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let name_str = file_name.to_str().context("Non-UTF-8 override filename")?;
        if name_str.starts_with('.') || name_str.ends_with(".tmp") || name_str.ends_with(".bak") {
            continue;
        }
        let relative = format!("{prefix}/{name_str}");
        validate_relative_path(&relative)?;
        if tracked.contains(&relative.to_lowercase()) {
            continue;
        }
        let metadata = std::fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            bail!("Symbolic override entry: {relative}");
        }
        let zip_rel = format!("overrides/{relative}");
        if metadata.is_dir() {
            zip.add_directory(format!("{zip_rel}/"), options)?;
            count += zip_directory_recursive(&path, &relative, zip, options, tracked)?;
        } else if metadata.is_file() {
            zip.start_file(zip_rel, options)?;
            std::io::copy(&mut File::open(&path)?, zip)?;
            count += 1;
        }
    }
    Ok(count)
}

fn chrono_compact() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let days = secs / 86400;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}{m:02}{d:02}")
}

fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server_pack::ops::generator;
    use crate::server_pack::parsers::modrinth;

    fn locked(path: &str, filename: &str, data: &[u8]) -> LockedMod {
        LockedMod {
            slug: filename.into(),
            project_id: String::new(),
            version_id: String::new(),
            version_number: String::new(),
            name: filename.into(),
            filename: filename.into(),
            sha1: util::sha1_hex(data),
            url: String::new(),
            fallback_urls: Vec::new(),
            size: data.len() as i64,
            path: path.into(),
            declared: false,
            dependencies: Vec::new(),
            side: "both".into(),
            client_env: None,
            server_env: None,
        }
    }

    fn index(files: Vec<MrpackFile>) -> MrpackIndex {
        MrpackIndex {
            format_version: 1,
            game: "minecraft".into(),
            version_id: "v1".into(),
            name: "fixture".into(),
            summary: "fixture".into(),
            files,
            dependencies: BTreeMap::from([
                ("minecraft".into(), "1.21.1".into()),
                ("fabric-loader".into(), "0.16.14".into()),
            ]),
        }
    }

    #[tokio::test]
    async fn exported_pack_round_trips_root_nested_and_fallback_entries_without_duplicates() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("instance");
        std::fs::create_dir_all(dir.join("config/nested")).unwrap();
        std::fs::create_dir_all(dir.join("resourcepacks/nested")).unwrap();
        std::fs::write(dir.join("root.jar"), b"root").unwrap();
        std::fs::write(dir.join("config/nested/local.txt"), b"local").unwrap();
        std::fs::write(dir.join("config/extra.txt"), b"extra").unwrap();
        std::fs::write(dir.join("resourcepacks/nested/remote.zip"), b"remote").unwrap();

        let mut lock = Lock::new("1.21.1", "");
        let mut remote = locked("resourcepacks/nested", "remote.zip", b"remote");
        remote.project_id = "PROJECT".into();
        remote.version_id = "VERSION".into();
        remote.url = "https://cdn.modrinth.com/data/PROJECT/versions/VERSION/remote.zip".into();
        remote.fallback_urls = vec![
            "https://fixture.invalid/backup.zip".into(),
            remote.url.clone(),
        ];
        remote.side = "client".into();
        remote.client_env = Some("optional".into());
        remote.server_env = Some("unsupported".into());
        let mut root = locked("", "root.jar", b"root");
        root.url = "https://fixture.invalid/root.jar".into();
        lock.mods
            .extend([root, remote, locked("config/nested", "local.txt", b"local")]);
        let (files, local, tracked) = collect_pack_files(&dir, &lock).unwrap();
        let out = temp.path().join("exported.mrpack");
        write_pack(&dir, &out, &index(files), &local, &tracked, false).unwrap();
        let plan = modrinth::read_mrpack(&out).unwrap();
        assert_eq!(plan.context.loader_version, "0.16.14");
        let root = plan
            .entries
            .iter()
            .find(|e| e.info.file_name == "root.jar")
            .unwrap();
        assert_eq!(
            root.info.relative_path.as_deref(),
            Some(Path::new("root.jar"))
        );
        let remote = plan
            .entries
            .iter()
            .find(|e| e.project_id == "PROJECT")
            .unwrap();
        assert_eq!(remote.version_id, "VERSION");
        assert_eq!(
            remote.info.relative_path.as_deref(),
            Some(Path::new("resourcepacks/nested/remote.zip"))
        );
        assert_eq!(
            remote.info.download_urls,
            [
                "https://cdn.modrinth.com/data/PROJECT/versions/VERSION/remote.zip",
                "https://fixture.invalid/backup.zip"
            ]
        );
        assert_eq!(
            remote.info.side,
            crate::server_pack::models::SideType::Client
        );
        assert_eq!(remote.client_env.as_deref(), Some("optional"));
        assert_eq!(remote.server_env.as_deref(), Some("unsupported"));
        let zip = zip::ZipArchive::new(File::open(&out).unwrap()).unwrap();
        let names = zip.file_names().collect::<Vec<_>>();
        assert_eq!(
            names
                .iter()
                .filter(|n| **n == "overrides/config/nested/local.txt")
                .count(),
            1
        );
        assert!(
            !names
                .iter()
                .any(|n| n.ends_with("overrides/resourcepacks/nested/remote.zip"))
        );
        assert!(!names.iter().any(|n| n.contains("overrides/mods/local.txt")));
        drop(zip);
        let extracted = temp.path().join("extracted");
        std::fs::create_dir(&extracted).unwrap();
        generator::extract_overrides(
            &out,
            &extracted,
            &["overrides".into(), "client-overrides".into()],
        )
        .await
        .unwrap();
        assert_eq!(
            std::fs::read(extracted.join("config/nested/local.txt")).unwrap(),
            b"local"
        );
        assert_eq!(
            std::fs::read(extracted.join("config/extra.txt")).unwrap(),
            b"extra"
        );
    }

    #[test]
    fn rejects_typed_curseforge_and_private_urls_without_echoing_credentials() {
        let mut entry = locked("mods", "test.jar", b"bytes");
        entry.project_id = "cf:1".into();
        entry.version_id = "2".into();
        assert!(portable_urls(&entry).is_err());
        entry.url = "https://example.invalid/mod.jar?opaque=secret-test-sentinel".into();
        let error = portable_urls(&entry).unwrap_err().to_string();
        assert!(!error.contains("secret-test-sentinel"));
        entry.project_id.clear();
        assert!(portable_urls(&entry).is_err());
        entry.url = "https://edge.forgecdn.net/files/1/2/test.jar".into();
        assert!(portable_urls(&entry).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_external_symlink_and_preserves_existing_output() {
        use std::os::unix::fs::symlink;
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("instance");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(dir.join("config")).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("secret.txt"), b"external-secret-sentinel").unwrap();
        symlink(&outside, dir.join("config/escape")).unwrap();
        let dest = temp.path().join("existing.mrpack");
        std::fs::write(&dest, b"previous export").unwrap();
        assert!(write_pack(&dir, &dest, &index(Vec::new()), &[], &HashSet::new(), false).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous export");
        let mut lock = Lock::new("1.21.1", "");
        lock.mods.push(locked(
            "config/escape",
            "secret.txt",
            b"external-secret-sentinel",
        ));
        assert!(collect_pack_files(&dir, &lock).is_err());
        std::fs::remove_file(dir.join("config/escape")).unwrap();
        symlink(outside.join("secret.txt"), dir.join("config/file.txt")).unwrap();
        assert!(write_pack(&dir, &dest, &index(Vec::new()), &[], &HashSet::new(), false).is_err());
        assert_eq!(std::fs::read(&dest).unwrap(), b"previous export");
    }
}

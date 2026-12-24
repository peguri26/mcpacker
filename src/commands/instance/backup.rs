use std::fs::{self, File};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::core::instance::Instance;
use crate::server_pack::utils::{check_output_root, checked_destination, validate_relative_path};

const SOURCE_FILES: [&str; 3] = ["mcv.toml", "mcv.lock", "options.txt"];
const SOURCE_DIRS: [&str; 2] = ["saves", "config"];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Directory,
    File,
    EmptySaves,
}

struct Entry {
    relative: PathBuf,
    archive_name: String,
    kind: Kind,
}

struct BackupPlan {
    root: PathBuf,
    entries: Vec<Entry>,
    has_saves: bool,
}

/// Back up world saves and instance configuration to a zip archive.
pub async fn run(output: Option<&str>) -> Result<()> {
    let dir = std::env::current_dir()?;
    // Preflight before loading mcv.toml: it too could be a symbolic link.
    let plan = BackupPlan::collect(&dir)?;
    let inst = Instance::load(&plan.root)?;

    let name = crate::util::safe_file_name(&inst.instance.name)
        .unwrap_or_else(|| "mcv-instance".to_string());
    let archive_name = format!("{name}-{}.zip", chrono_lite());
    let dest = match output {
        Some(o) => {
            let p = PathBuf::from(o);
            let is_file_target = p.extension().is_some() || (!p.is_dir() && !o.ends_with('/'));
            if is_file_target {
                p
            } else {
                p.join(&archive_name)
            }
        }
        None => dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join("mcv-backups")
            .join(&archive_name),
    };

    if !plan.has_saves {
        crate::util::warn(
            "instance has no worlds in 'saves/' yet; backing up instance configuration only",
        );
    }
    let dest = plan.write(&dest)?;
    crate::util::info(format!("backup created: {}", dest.display()));
    Ok(())
}

/// Return the kind without following links. Missing optional paths are distinct
/// from incompatible or inaccessible files.
fn existing_kind(path: &Path) -> Result<Option<Kind>> {
    let metadata = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    };
    if metadata.file_type().is_symlink() {
        bail!(
            "Refusing symbolic backup source or destination: {}",
            path.display()
        );
    }
    if metadata.is_dir() {
        Ok(Some(Kind::Directory))
    } else if metadata.is_file() {
        Ok(Some(Kind::File))
    } else {
        bail!("Refusing non-regular backup path: {}", path.display());
    }
}

impl BackupPlan {
    fn collect(dir: &Path) -> Result<Self> {
        check_output_root(dir)?;
        let root = dir.canonicalize()?;
        let mut entries = Vec::new();
        let mut has_saves = false;
        for name in SOURCE_DIRS {
            let path = root.join(name);
            match existing_kind(&path)? {
                Some(Kind::Directory) => {
                    let before = entries.len();
                    collect_tree(&root, Path::new(name), &mut entries)?;
                    if name == "saves" {
                        has_saves = entries.len() > before + 1;
                    }
                }
                None if name == "saves" => entries.push(Entry {
                    relative: PathBuf::from(name),
                    archive_name: name.into(),
                    kind: Kind::EmptySaves,
                }),
                None => {}
                _ => bail!("Backup source must be a regular directory: {name}"),
            }
        }
        for name in SOURCE_FILES {
            match existing_kind(&root.join(name))? {
                Some(Kind::File) => entries.push(Entry {
                    relative: PathBuf::from(name),
                    archive_name: name.into(),
                    kind: Kind::File,
                }),
                None if name == "mcv.toml" => bail!("No mcv.toml in this instance"),
                None => {}
                _ => bail!("Backup source must be a regular file: {name}"),
            }
        }
        Ok(Self {
            root,
            entries,
            has_saves,
        })
    }

    fn write(&self, destination: &Path) -> Result<PathBuf> {
        let dest = self.validated_destination(destination)?;
        let parent = dest
            .parent()
            .context("Backup output has no parent directory")?;
        fs::create_dir_all(parent)?;
        check_output_root(parent)?;
        // A newly created destination parent must still resolve to the planned
        // location. Never put the temporary archive in a backed-up source tree.
        if self.validated_destination(&dest)? != dest {
            bail!("Backup destination changed before archive creation");
        }
        let temp = tempfile::NamedTempFile::new_in(parent)?;
        {
            let mut zip = zip::ZipWriter::new(temp.as_file().try_clone()?);
            let opts = zip::write::SimpleFileOptions::default();
            for entry in &self.entries {
                match entry.kind {
                    Kind::EmptySaves => {
                        zip.add_directory(format!("{}/", entry.archive_name), opts)?
                    }
                    Kind::Directory => {
                        check_source_directory(&self.root, &entry.relative)?;
                        zip.add_directory(format!("{}/", entry.archive_name), opts)?;
                    }
                    Kind::File => {
                        // checked_destination rejects links in existing ancestors as
                        // well as the leaf. Recheck before opening and before reading.
                        let path = checked_destination(&self.root, &entry.relative)?;
                        if existing_kind(&path)? != Some(Kind::File) {
                            bail!("Backup source changed: {}", entry.archive_name);
                        }
                        let mut reader = File::open(&path)?;
                        if !reader.metadata()?.is_file()
                            || existing_kind(&checked_destination(&self.root, &entry.relative)?)?
                                != Some(Kind::File)
                        {
                            bail!("Backup source changed: {}", entry.archive_name);
                        }
                        zip.start_file(&entry.archive_name, opts)?;
                        std::io::copy(&mut reader, &mut zip)?;
                    }
                }
            }
            zip.finish()?;
        }
        // Preserve any existing archive until a complete new ZIP is ready.
        let actual = self.validated_destination(&dest)?;
        if actual != dest {
            bail!("Backup destination changed during archive creation");
        }
        temp.persist(&dest)?;
        Ok(dest)
    }

    fn validated_destination(&self, dest: &Path) -> Result<PathBuf> {
        let name = dest
            .file_name()
            .context("Backup must name an output file")?;
        let parent = dest
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let parent = resolve_directory(parent)?;
        let absolute = parent.join(name);
        // Resolve symlink aliases/.. in the containing path before checking
        // overlap. Compare insensitive spellings too for portable instances.
        let root_parts: Vec<_> = self.root.components().collect();
        let target_parts: Vec<_> = absolute.components().collect();
        if target_parts.len() > root_parts.len()
            && root_parts.iter().zip(&target_parts).all(|(a, b)| {
                a.as_os_str()
                    .to_string_lossy()
                    .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
            })
        {
            let first = target_parts[root_parts.len()].as_os_str().to_string_lossy();
            if SOURCE_DIRS
                .iter()
                .chain(&SOURCE_FILES)
                .any(|name| first.eq_ignore_ascii_case(name))
            {
                bail!("Backup output overlaps the instance files being archived");
            }
        }
        match existing_kind(&absolute)? {
            None | Some(Kind::File) => Ok(absolute),
            _ => bail!("Backup destination must be a regular file"),
        }
    }
}

/// Resolve existing directories (including benign /tmp aliases on macOS) and
/// normalize not-yet-created descendants without creating anything.
fn resolve_directory(path: &Path) -> Result<PathBuf> {
    let path = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Prefix(_) | Component::RootDir => out.push(part.as_os_str()),
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            Component::Normal(name) => {
                out.push(name);
                match fs::symlink_metadata(&out) {
                    Ok(_) => {
                        out = fs::canonicalize(&out)?;
                        check_output_root(&out)?;
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
            }
        }
    }
    Ok(out)
}

fn check_source_directory(root: &Path, relative: &Path) -> Result<()> {
    check_output_root(root)?;
    let mut path = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            bail!("Invalid backup directory path");
        };
        path.push(name);
        check_output_root(&path)?;
    }
    Ok(())
}

fn collect_tree(root: &Path, relative: &Path, entries: &mut Vec<Entry>) -> Result<()> {
    let archive_name = relative
        .components()
        .map(|p| {
            p.as_os_str()
                .to_str()
                .context("Backup path contains a non-UTF-8 filename")
        })
        .collect::<Result<Vec<_>>>()?
        .join("/");
    validate_relative_path(&archive_name)?;
    check_source_directory(root, relative)?;
    entries.push(Entry {
        relative: relative.to_path_buf(),
        archive_name,
        kind: Kind::Directory,
    });
    let mut files = fs::read_dir(root.join(relative))?.collect::<std::io::Result<Vec<_>>>()?;
    files.sort_by_key(|entry| entry.file_name());
    for entry in files {
        let rel = relative.join(entry.file_name());
        match existing_kind(&entry.path())? {
            Some(Kind::Directory) => collect_tree(root, &rel, entries)?,
            Some(Kind::File) => {
                let name = rel
                    .components()
                    .map(|p| {
                        p.as_os_str()
                            .to_str()
                            .context("Backup path contains a non-UTF-8 filename")
                    })
                    .collect::<Result<Vec<_>>>()?
                    .join("/");
                validate_relative_path(&name)?;
                entries.push(Entry {
                    relative: rel,
                    archive_name: name,
                    kind: Kind::File,
                });
            }
            _ => bail!("Backup source vanished during preflight"),
        }
    }
    Ok(())
}

/// Date string YYYYMMDD without external dependencies
fn chrono_lite() -> String {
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

    #[test]
    fn known_dates() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        let _ = chrono_lite();
    }
    fn instance(root: &Path) -> PathBuf {
        let dir = root.join("instance");
        fs::create_dir_all(dir.join("saves/world")).unwrap();
        fs::create_dir_all(dir.join("config/nested")).unwrap();
        fs::write(dir.join("saves/world/level.dat"), b"world").unwrap();
        fs::write(dir.join("config/nested/example.toml"), b"config").unwrap();
        fs::write(dir.join("mcv.toml"), b"[instance]\nname='fixture'").unwrap();
        fs::write(dir.join("mcv.lock"), b"lock").unwrap();
        fs::write(dir.join("options.txt"), b"options").unwrap();
        dir
    }

    #[test]
    fn valid_backup_preserves_exact_saves_configuration_and_metadata_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = instance(tmp.path());
        let plan = BackupPlan::collect(&dir).unwrap();
        assert!(plan.has_saves);
        let dest = tmp.path().join("backups").join("fixture.zip");
        let returned = plan.write(&dest).unwrap();
        assert_eq!(returned, dest.canonicalize().unwrap());
        let mut zip = zip::ZipArchive::new(File::open(&returned).unwrap()).unwrap();
        let expected = [
            ("saves/world/level.dat", b"world".as_slice()),
            ("config/nested/example.toml", b"config".as_slice()),
            ("mcv.toml", b"[instance]\nname='fixture'".as_slice()),
            ("mcv.lock", b"lock".as_slice()),
            ("options.txt", b"options".as_slice()),
        ];
        assert_eq!(zip.len(), 9); // five files and four directory entries
        for (name, bytes) in expected {
            use std::io::Read;
            let mut archived = zip.by_name(name).unwrap();
            let mut actual = Vec::new();
            archived.read_to_end(&mut actual).unwrap();
            assert_eq!(actual, bytes);
        }
        assert!(zip.by_name("saves/").unwrap().is_dir());
    }

    #[test]
    fn rejects_output_inside_source_trees_or_over_managed_files_before_writing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = instance(tmp.path());
        let plan = BackupPlan::collect(&dir).unwrap();
        for path in [
            "saves/new/back.zip",
            "config/nested/backup.zip",
            "mcv.toml",
            "mcv.lock",
            "options.txt",
            "config/../saves/world/new.zip",
        ] {
            assert!(plan.write(&dir.join(path)).is_err(), "{path}");
        }
        assert!(!dir.join("saves/new").exists());
        assert!(!dir.join("config/nested/backup.zip").exists());
        assert_eq!(fs::read(dir.join("mcv.lock")).unwrap(), b"lock");
        assert_eq!(fs::read(dir.join("options.txt")).unwrap(), b"options");
        let dest = dir.join("backup.zip");
        assert!(plan.write(&dest).is_ok());
        assert!(dest.is_file());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_symbols_and_nonregular_sources_without_reading_external_data() {
        use std::os::unix::fs::symlink;
        use std::os::unix::net::UnixListener;
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let outside = root.join("private");
        fs::create_dir(&outside).unwrap();
        let sentinel = outside.join("sentinel.txt");
        fs::write(&sentinel, b"PRIVATE SENTINEL").unwrap();
        let dir = instance(root);

        for name in SOURCE_FILES {
            let path = dir.join(name);
            let original = fs::read(&path).unwrap();
            fs::remove_file(&path).unwrap();
            symlink(&sentinel, &path).unwrap();
            assert!(BackupPlan::collect(&dir).is_err(), "{name}");
            fs::remove_file(&path).unwrap();
            fs::write(path, original).unwrap();
        }
        let original = dir.join("saves");
        let saved = root.join("worlds");
        fs::rename(&original, &saved).unwrap();
        symlink(&outside, &original).unwrap();
        assert!(BackupPlan::collect(&dir).is_err());
        fs::remove_file(&original).unwrap();
        fs::rename(&saved, &original).unwrap();

        let nested = dir.join("config/escape");
        symlink(&outside, &nested).unwrap();
        assert!(BackupPlan::collect(&dir).is_err());
        fs::remove_file(&nested).unwrap();
        symlink(&sentinel, &nested).unwrap();
        assert!(BackupPlan::collect(&dir).is_err());
        fs::remove_file(&nested).unwrap();

        let socket = dir.join("config/test.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        assert!(BackupPlan::collect(&dir).is_err());
        drop(listener);
        fs::remove_file(&socket).unwrap();

        let alias = root.join("output-alias");
        symlink(dir.join("saves"), &alias).unwrap();
        let dest = alias.join("backup.zip");
        assert!(BackupPlan::collect(&dir).unwrap().write(&dest).is_err());
        assert!(!dest.exists());
        let symbolic_root = root.join("symbolic-instance");
        symlink(&dir, &symbolic_root).unwrap();
        assert!(BackupPlan::collect(&symbolic_root).is_err());
        assert_eq!(fs::read(sentinel).unwrap(), b"PRIVATE SENTINEL");
    }

    #[cfg(unix)]
    #[test]
    fn failed_archive_keeps_previous_destination_and_never_copies_symlink() {
        use std::os::unix::fs::symlink;
        let tmp = tempfile::tempdir().unwrap();
        let dir = instance(tmp.path());
        let dest = tmp.path().join("previous.zip");
        fs::write(&dest, b"previous archive").unwrap();
        let sentinel = tmp.path().join("private.txt");
        fs::write(&sentinel, b"SECRET").unwrap();
        let plan = BackupPlan::collect(&dir).unwrap();
        let path = dir.join("config/nested/example.toml");
        fs::remove_file(&path).unwrap();
        symlink(&sentinel, &path).unwrap();
        assert!(plan.write(&dest).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"previous archive");
        assert_eq!(fs::read(&sentinel).unwrap(), b"SECRET");
        assert!(BackupPlan::collect(&dir).is_err());
        fs::remove_file(&path).unwrap();
        fs::write(&path, b"restored").unwrap();
        let alias = tmp.path().join("symbolic.zip");
        symlink(&dest, &alias).unwrap();
        assert!(BackupPlan::collect(&dir).unwrap().write(&alias).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"previous archive");
    }
}

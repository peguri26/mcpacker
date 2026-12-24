use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| match c {
            '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
            c if c.is_control() => '_',
            _ => c,
        })
        .collect();

    let trimmed = cleaned.trim().trim_matches('.');
    if trimmed.is_empty() {
        "unnamed".to_string()
    } else {
        trimmed.to_string()
    }
}

pub(crate) const UPGRADE_TRANSACTION_PREFIX: &str = ".mcv-upgrade-";

pub fn validate_relative_path(name: &str) -> Result<PathBuf> {
    let mut path = PathBuf::new();
    for part in name.split('/') {
        if part.is_empty()
            || matches!(part, "." | "..")
            || part.ends_with(['.', ' '])
            || part.chars().any(|c| {
                c.is_control() || matches!(c, '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|')
            })
        {
            bail!("Invalid relative modpack path: {}", name);
        }
        let stem = part
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
            || (stem.len() == 4
                && (stem.starts_with("COM") || stem.starts_with("LPT"))
                && stem.as_bytes()[3].is_ascii_digit())
        {
            bail!("Invalid relative modpack path: {}", name);
        }
        path.push(part);
    }
    if name.split('/').next().is_some_and(|part| {
        part.to_ascii_lowercase()
            .starts_with(UPGRADE_TRANSACTION_PREFIX)
            || [
                ".mcpacker.lock",
                ".mcvx.lock",
                ".mcvx-launch.toml",
                ".mcv-pack-state.toml",
                "mcv.toml",
                "mcv.lock",
            ]
            .iter()
            .any(|name| part.eq_ignore_ascii_case(name))
    }) {
        bail!("Reserved modpack path: {}", name);
    }
    Ok(path)
}

pub fn check_output_root(root: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(root)?;
    if !metadata.is_dir() || metadata.file_type().is_symlink() {
        bail!("Output is not a regular directory: {}", root.display());
    }
    Ok(())
}

pub fn create_safe_output_root(root: &Path) -> Result<()> {
    std::fs::create_dir_all(root)?;
    check_output_root(root)
}

/// Resolve a relative file inside an existing output directory without changing the disk.
/// Every existing descendant must be a regular directory (intermediate) or file (leaf).
pub fn checked_destination(root: &Path, relative: &Path) -> Result<PathBuf> {
    check_output_root(root)?;
    let mut path = root.to_path_buf();
    let mut components = relative.components().peekable();
    if components.peek().is_none() {
        bail!("Empty output path");
    }
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            bail!("Invalid relative output path: {}", relative.display());
        };
        path.push(name);
        let last = components.peek().is_none();
        match std::fs::symlink_metadata(&path) {
            Ok(metadata)
                if !metadata.file_type().is_symlink()
                    && (if last {
                        metadata.is_file()
                    } else {
                        metadata.is_dir()
                    }) => {}
            Ok(_) => bail!(
                "Refusing incompatible or symbolic output path: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

/// Validate a planned file path independently of the lock data that produced it.
/// The path must be portable, relative to root, and not a managed control file.
pub fn checked_plan_path(root: &Path, candidate: &Path) -> Result<PathBuf> {
    let relative = candidate
        .strip_prefix(root)
        .context("Planned path is outside the instance")?;
    let mut parts = Vec::new();
    for component in relative.components() {
        let std::path::Component::Normal(name) = component else {
            bail!("Invalid planned relative path");
        };
        parts.push(name.to_str().context("Planned path is not valid UTF-8")?);
    }
    let relative = validate_relative_path(&parts.join("/"))?;
    checked_destination(root, &relative)
}

pub fn safe_destination(root: &Path, relative: &Path) -> Result<PathBuf> {
    checked_destination(root, relative)?;
    let mut path = root.to_path_buf();
    let mut components = relative.components().peekable();
    if components.peek().is_none() {
        bail!("Empty output path");
    }
    while let Some(component) = components.next() {
        let std::path::Component::Normal(name) = component else {
            bail!("Invalid relative output path: {}", relative.display());
        };
        path.push(name);
        let last = components.peek().is_none();
        match std::fs::symlink_metadata(&path) {
            Ok(metadata)
                if !metadata.file_type().is_symlink()
                    && (if last {
                        metadata.is_file()
                    } else {
                        metadata.is_dir()
                    }) => {}
            Ok(_) => bail!(
                "Refusing incompatible or symbolic output path: {}",
                path.display()
            ),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                if !last {
                    match std::fs::create_dir(&path) {
                        Ok(()) => {}
                        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                            let metadata = std::fs::symlink_metadata(&path)?;
                            if !metadata.is_dir() || metadata.file_type().is_symlink() {
                                bail!("Refusing incompatible output path: {}", path.display());
                            }
                        }
                        Err(error) => return Err(error.into()),
                    }
                }
            }
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path)
}

pub struct OutputLock(PathBuf);

impl OutputLock {
    pub fn acquire(root: &Path) -> Result<Self> {
        create_safe_output_root(root)?;
        let path = root.join(".mcvx.lock");
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .with_context(|| {
                format!(
                    "Cannot lock output directory {} (another conversion may be running)",
                    root.display()
                )
            })?;
        Ok(Self(path))
    }
}

impl Drop for OutputLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[cfg(test)]
pub fn write_fixture_archive(path: &Path, entries: &[(&str, &[u8])]) {
    use std::io::Write;
    let mut archive = zip::ZipWriter::new(std::fs::File::create(path).unwrap());
    for (name, contents) in entries {
        archive
            .start_file(*name, zip::write::SimpleFileOptions::default())
            .unwrap();
        archive.write_all(contents).unwrap();
    }
    archive.finish().unwrap();
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::safe_destination;
    use super::{OutputLock, validate_relative_path};
    #[cfg(unix)]
    use std::path::Path;
    use std::path::PathBuf;

    #[test]
    fn preserves_portable_nested_paths_and_rejects_invalid_components() {
        assert_eq!(
            validate_relative_path("config/deep/options file.txt").unwrap(),
            PathBuf::from("config/deep/options file.txt")
        );
        for invalid in [
            "",
            ".",
            "..",
            "/absolute",
            "config/../file",
            "a//b",
            "a/./b",
            "C:/file",
            "a\\b",
            "a/NUL.txt",
            ".mcpacker.lock",
            ".mcv-upgrade-a1/recovery.toml",
            ".MCV-UPGRADE-a1/backups/0",
            "a/trailing.",
        ] {
            assert!(validate_relative_path(invalid).is_err(), "{invalid}");
        }
    }

    #[test]
    fn prevents_two_conversions_to_the_same_output() {
        let dir = tempfile::tempdir().unwrap();
        let lock = OutputLock::acquire(dir.path()).unwrap();
        assert!(OutputLock::acquire(dir.path()).is_err());
        drop(lock);
        assert!(OutputLock::acquire(dir.path()).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn rejects_existing_symlinks_in_output_paths() {
        let dir = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink(outside.path(), dir.path().join("link")).unwrap();
        assert!(safe_destination(dir.path(), Path::new("link/child")).is_err());
        assert!(safe_destination(dir.path(), Path::new("link")).is_err());
        assert!(!outside.path().join("child").exists());
    }
}

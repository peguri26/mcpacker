use std::path::{Path, PathBuf};

use anyhow::Result;

use crate::core::instance::Instance;

/// Backup world saves and instance configuration to a zip archive
pub async fn run(output: Option<&str>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;

    // The name can come from a downloaded modpack, so it must not steer the write path
    let name = crate::util::safe_file_name(&inst.instance.name)
        .unwrap_or_else(|| "mcv-instance".to_string());
    let date = chrono_lite();

    let dest: PathBuf = match output {
        Some(o) => {
            let p = PathBuf::from(o);
            let is_file_target = p.extension().is_some() || (!p.is_dir() && !o.ends_with('/'));
            if is_file_target {
                if let Some(parent) = p.parent()
                    && !parent.as_os_str().is_empty()
                {
                    std::fs::create_dir_all(parent)?;
                }
                p
            } else {
                std::fs::create_dir_all(&p)?;
                p.join(format!("{name}-{date}.zip"))
            }
        }
        None => {
            let base = dirs::home_dir()
                .unwrap_or_else(|| PathBuf::from("."))
                .join("mcv-backups");
            std::fs::create_dir_all(&base)?;
            base.join(format!("{name}-{date}.zip"))
        }
    };

    let file = std::fs::File::create(&dest)?;
    let mut zip = zip::ZipWriter::new(file);
    let opts = zip::write::SimpleFileOptions::default();

    let saves = dir.join("saves");
    let has_saves = saves.is_dir() && std::fs::read_dir(&saves)?.next().is_some();

    if has_saves {
        zip.start_file("saves/", opts)?;
        zip_dir(&saves, "saves", &mut zip)?;
    } else {
        crate::util::warn(
            "instance has no worlds in 'saves/' yet; backing up instance configuration only",
        );
        zip.start_file("saves/", opts)?;
    }

    // Always back up configuration files as well
    let config = dir.join("config");
    if config.is_dir() {
        zip.start_file("config/", opts)?;
        zip_dir(&config, "config", &mut zip)?;
    }
    for file_name in &["mcv.toml", "mcv.lock", "options.txt"] {
        let f = dir.join(file_name);
        if f.is_file() {
            zip.start_file(*file_name, opts)?;
            let mut reader = std::fs::File::open(&f)?;
            std::io::copy(&mut reader, &mut zip)?;
        }
    }

    zip.finish()?;

    crate::util::info(format!("backup created: {}", dest.display()));
    Ok(())
}

fn zip_dir(dir: &Path, prefix: &str, zip: &mut zip::ZipWriter<std::fs::File>) -> Result<()> {
    let opts = zip::write::SimpleFileOptions::default();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let path = e.path();
        let rel = format!("{prefix}/{}", e.file_name().to_string_lossy());
        if path.is_dir() {
            zip.add_directory(format!("{rel}/"), opts)?;
            zip_dir(&path, &rel, zip)?;
        } else {
            zip.start_file(rel, opts)?;
            let mut f = std::fs::File::open(&path)?;
            std::io::copy(&mut f, zip)?;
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
}

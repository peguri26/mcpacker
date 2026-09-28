use anyhow::Result;

/// Backup world saves to zip archive
pub async fn run(output: Option<&str>) -> Result<()> {
    let dir = std::env::current_dir()?;
    let saves = dir.join("saves");
    if !saves.is_dir() {
        anyhow::bail!("instance does not contain a 'saves/' directory");
    }
    let name = dir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "mcv-instance".to_string());
    let date: String = chrono_lite();
    let out = output.map(std::path::PathBuf::from).unwrap_or_else(|| {
        dirs::home_dir()
            .unwrap_or_else(|| std::path::PathBuf::from("."))
            .join("mcv-backups")
    });
    std::fs::create_dir_all(&out)?;
    let dest = out.join(format!("{name}-{date}.zip"));

    let file = std::fs::File::create(&dest)?;
    let mut zip = zip::ZipWriter::new(file);
    zip.start_file("saves/", zip::write::SimpleFileOptions::default())?;
    zip_saves(&saves, &mut zip)?;
    zip.finish()?;

    crate::util::info(format!("backup created: {}", dest.display()));
    Ok(())
}

fn zip_saves(dir: &std::path::Path, zip: &mut zip::ZipWriter<std::fs::File>) -> Result<()> {
    let opts = zip::write::SimpleFileOptions::default();
    for e in std::fs::read_dir(dir)? {
        let e = e?;
        let path = e.path();
        let rel = format!("saves/{}", e.file_name().to_string_lossy());
        if path.is_dir() {
            zip.add_directory(format!("{rel}/"), opts)?;
            zip_saves(&path, zip)?;
        } else {
            zip.start_file(rel, opts)?;
            let mut f = std::fs::File::open(&path)?;
            std::io::copy(&mut f, zip)?;
        }
    }
    Ok(())
}

/// 当前日期 YYYYMMDD（不引 chrono，用 libc 不可行，直接读系统时间）
fn chrono_lite() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    // 粗略 UTC 日期（1970-01-01 起算，含闰年近似）
    let days = secs / 86400;
    let (y, m, d) = civil_from_days(days);
    format!("{y:04}{m:02}{d:02}")
}

/// Howard Hinnant 的 days→(y,m,d) 算法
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

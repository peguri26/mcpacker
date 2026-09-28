use std::collections::BTreeMap;
use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::Result;
use serde::Serialize;
use zip::ZipWriter;
use zip::write::SimpleFileOptions;

use crate::core::instance::Instance;
use crate::core::lock::Lock;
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
}

pub async fn run(output: Option<&str>, include_saves: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;
    let lock = Lock::load(&dir)?;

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

    // 1. Build dependencies map for index
    let mut dependencies = BTreeMap::new();
    dependencies.insert("minecraft".to_string(), inst.instance.minecraft.clone());
    match inst.instance.loader.as_str() {
        "fabric" => {
            let ver = inst
                .instance
                .loader_version
                .as_deref()
                .unwrap_or("0.16.9")
                .to_string();
            dependencies.insert("fabric-loader".to_string(), ver);
        }
        "neoforge" => {
            let ver = inst
                .instance
                .loader_version
                .as_deref()
                .unwrap_or("21.1.1")
                .to_string();
            dependencies.insert("neoforge".to_string(), ver);
        }
        _ => {}
    }

    // 2. Classify mods: online mods into index, local mods into overrides/mods
    let mut index_files = Vec::new();
    let mut local_override_mods = Vec::new();

    for m in &lock.mods {
        let local_file = dir.join(&m.path).join(&m.filename);
        if !local_file.exists() {
            crate::util::warn(format!(
                "mod file '{}' not found on disk, skipping",
                m.filename
            ));
            continue;
        }

        if !m.url.is_empty() {
            // Online mod: record in index
            let sha1 = util::sha1_file(&local_file)?;
            let sha512 = util::sha512_file(&local_file)?;
            let file_size = std::fs::metadata(&local_file)?.len();

            let mut hashes = BTreeMap::new();
            hashes.insert("sha1".to_string(), sha1);
            hashes.insert("sha512".to_string(), sha512);

            let rel_path = format!("{}/{}", m.path.trim_end_matches('/'), m.filename);

            index_files.push(MrpackFile {
                path: rel_path,
                hashes,
                file_size,
                downloads: vec![m.url.clone()],
            });
        } else {
            // Local mod without URL: pack into overrides/mods/
            local_override_mods.push((local_file, format!("mods/{}", m.filename)));
        }
    }

    let index = MrpackIndex {
        format_version: 1,
        game: "minecraft".to_string(),
        version_id: format!("1.0.0-{}", chrono_compact()),
        name: inst.instance.name.clone(),
        summary: format!("Exported by mcv for Minecraft {}", inst.instance.minecraft),
        files: index_files,
        dependencies,
    };

    // 3. Create zip archive
    if let Some(parent) = dest_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file = File::create(&dest_path)?;
    let mut zip = ZipWriter::new(file);
    let options = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Deflated);

    // 3a. Write modrinth.index.json
    zip.start_file("modrinth.index.json", options)?;
    let index_bytes = serde_json::to_vec_pretty(&index)?;
    zip.write_all(&index_bytes)?;

    // 3b. Write local override mods
    for (src, rel) in local_override_mods {
        let zip_path = format!("overrides/{rel}");
        zip.start_file(zip_path, options)?;
        let mut f = File::open(src)?;
        std::io::copy(&mut f, &mut zip)?;
    }

    // 3c. Write overrides directory (config, options.txt, resourcepacks, etc.)
    let mut override_count = 0usize;
    let override_dirs = ["config", "resourcepacks", "shaderpacks"];
    for od in &override_dirs {
        let full_dir = dir.join(od);
        if full_dir.is_dir() {
            override_count +=
                zip_directory_recursive(&full_dir, &format!("overrides/{od}"), &mut zip, options)?;
        }
    }

    // options.txt
    let options_file = dir.join("options.txt");
    if options_file.is_file() {
        zip.start_file("overrides/options.txt", options)?;
        let mut f = File::open(&options_file)?;
        std::io::copy(&mut f, &mut zip)?;
        override_count += 1;
    }

    // Optional saves
    if include_saves {
        let saves_dir = dir.join("saves");
        if saves_dir.is_dir() {
            override_count +=
                zip_directory_recursive(&saves_dir, "overrides/saves", &mut zip, options)?;
        }
    }

    zip.finish()?;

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

fn zip_directory_recursive(
    dir: &Path,
    prefix: &str,
    zip: &mut ZipWriter<File>,
    options: SimpleFileOptions,
) -> Result<usize> {
    let mut count = 0usize;
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_name = entry.file_name();
        let name_str = file_name.to_string_lossy();

        // Skip temporary / hidden / git files
        if name_str.starts_with('.') || name_str.ends_with(".tmp") || name_str.ends_with(".bak") {
            continue;
        }

        let zip_rel = format!("{prefix}/{name_str}");
        if path.is_dir() {
            zip.add_directory(format!("{zip_rel}/"), options)?;
            count += zip_directory_recursive(&path, &zip_rel, zip, options)?;
        } else if path.is_file() {
            zip.start_file(zip_rel, options)?;
            let mut f = File::open(&path)?;
            std::io::copy(&mut f, zip)?;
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

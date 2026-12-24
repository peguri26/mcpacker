use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::core::instance::Instance;

pub async fn run(
    name: Option<String>,
    mc: Option<String>,
    loader: Option<String>,
    loader_version: Option<String>,
) -> Result<()> {
    let dir = std::env::current_dir()?;
    // Presence, not parseability: a half-edited mcv.toml must not be silently replaced.
    let existing = crate::core::instance::instance_file(&dir);
    if existing.exists() {
        bail!(
            "{} already exists, will not overwrite (edit it, or remove it first)",
            existing.display()
        );
    }
    let loader = loader.unwrap_or_else(|| "none".to_string());
    let name = name.unwrap_or_else(|| {
        dir.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "mcv-instance".to_string())
    });
    let minecraft = mc.unwrap_or_else(|| "latest-release".to_string());
    if loader == "none" && loader_version.is_some() {
        bail!("Vanilla does not use a loader version");
    }
    if let Some(version) = loader_version.as_deref() {
        crate::mc::version::validate_version_id(version)?;
    }
    let mut inst = Instance::new(name, minecraft, loader);
    inst.instance.loader_version = loader_version;
    inst.save(&dir)?;
    let path: PathBuf = crate::core::instance::instance_file(&dir);
    crate::util::info(format!("initialized instance: {}", path.display()));
    Ok(())
}

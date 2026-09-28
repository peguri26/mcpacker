use std::path::PathBuf;

use anyhow::{Result, bail};

use crate::core::instance::Instance;

pub async fn run(name: Option<String>, mc: Option<String>, loader: Option<String>) -> Result<()> {
    let dir = std::env::current_dir()?;
    if Instance::load(&dir).is_ok() {
        bail!("current directory is already an mcv instance (mcv.toml exists), will not overwrite");
    }
    let loader = loader.unwrap_or_else(|| "none".to_string());
    let name = name.unwrap_or_else(|| {
        dir.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "mcv-instance".to_string())
    });
    let minecraft = mc.unwrap_or_else(|| "latest-release".to_string());
    let inst = Instance::new(name, minecraft, loader);
    inst.save(&dir)?;
    let path: PathBuf = crate::core::instance::instance_file(&dir);
    crate::util::info(format!("initialized instance: {}", path.display()));
    Ok(())
}

use std::path::PathBuf;

use anyhow::{bail, Result};

use crate::core::instance::Instance;

pub async fn run(name: Option<String>, mc: Option<String>, loader: Option<String>) -> Result<()> {
    let dir = std::env::current_dir()?;
    if Instance::load(&dir).is_ok() {
        bail!("当前目录已是 mcv 实例（已存在 mcv.toml），不覆盖");
    }
    let loader = loader.unwrap_or_else(|| "none".to_string());
    if mc.is_some() && loader != "none" {
        // M1 仅接受写入；加载器安装 M2 支持
    }
    let name = name.unwrap_or_else(|| {
        dir.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "mcv-instance".to_string())
    });
    let minecraft = mc.unwrap_or_else(|| "latest-release".to_string());
    let inst = Instance::new(name, minecraft, loader);
    inst.save(&dir)?;
    let path: PathBuf = crate::core::instance::instance_file(&dir);
    println!("已创建实例: {}", path.display());
    Ok(())
}

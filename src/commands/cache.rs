use anyhow::Result;

use crate::core::paths;

pub async fn dir() -> Result<()> {
    println!("{}", paths::cache_dir().display());
    Ok(())
}

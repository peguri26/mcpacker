use anyhow::Result;

use crate::net::download::Downloader;

pub use crate::mc::version::ensure_version;

pub async fn run(version: String, r#type: Option<&str>) -> Result<()> {
    // Modpack installation: local .mrpack/.zip file or URL
    let is_pack =
        version.ends_with(".mrpack") || version.ends_with(".zip") || version.starts_with("http");
    if is_pack {
        let cfg = crate::core::config::Config::load()?;
        let dl = Downloader::new(&cfg);
        let dir = std::env::current_dir()?;
        if version.starts_with("http") {
            // Unique per invocation: download_to() reuses an existing file when no hash is
            // given, so a fixed name would install whatever a previous run left there.
            let tmp =
                std::env::temp_dir().join(format!("mcv-pack-{}.download", crate::util::uuid_v4()));
            dl.download_to(&version, &tmp, None).await?;
            return crate::mc::modpack::install_zip(&dl, &dir, &tmp).await;
        }
        return crate::mc::modpack::install_zip(&dl, &dir, std::path::Path::new(&version)).await;
    }

    let cfg = crate::core::config::Config::load()?;
    let dl = Downloader::new(&cfg);
    crate::util::info("fetching version manifest...");
    let vj = ensure_version(&dl, &version, r#type).await?;
    crate::util::info(format!("done: {} is ready", vj.id));
    Ok(())
}

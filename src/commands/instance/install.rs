use anyhow::Result;

use crate::net::download::Downloader;

pub use crate::mc::version::ensure_version;

pub async fn run(
    version: String,
    r#type: Option<&str>,
    loader: Option<&str>,
    loader_version: Option<&str>,
    assets: bool,
) -> Result<()> {
    // Modpack installation: local .mrpack/.zip file or URL
    let is_pack =
        version.ends_with(".mrpack") || version.ends_with(".zip") || version.starts_with("http");
    if is_pack {
        if loader.is_some() || loader_version.is_some() || assets || r#type.is_some() {
            anyhow::bail!(
                "Modpack imports use their declared versions; install the desired client runtime separately"
            );
        }
        let cfg = crate::core::config::Config::load()?;
        let dl = Downloader::new(&cfg);
        let dir = std::env::current_dir()?;
        if version.starts_with("http") {
            // The archive has no caller-supplied digest, so never reuse an old
            // temporary download. Keep the staging directory until import finishes.
            let staging = tempfile::tempdir()?;
            let tmp = staging.path().join("pack.download");
            dl.download_to(&version, &tmp, None).await?;
            return crate::mc::modpack::install_zip(&dl, &dir, &tmp).await;
        }
        return crate::mc::modpack::install_zip(&dl, &dir, std::path::Path::new(&version)).await;
    }

    if loader.unwrap_or("none") == "none" && loader_version.is_some() {
        anyhow::bail!("Vanilla does not use a loader version");
    }
    if let Some(version) = loader_version {
        crate::mc::version::validate_version_id(version)?;
    }
    let cfg = crate::core::config::Config::load()?;
    let dl = Downloader::new(&cfg);
    crate::util::info("fetching version manifest...");
    let vj = ensure_version(&dl, &version, r#type).await?;
    let root =
        super::ensure_client_loader(&dl, &vj.id, loader.unwrap_or("none"), loader_version).await?;
    if assets {
        let chain = crate::launch::load_chain(&root)?;
        let merged = crate::launch::merge(&chain)?;
        super::prepare_assets(&dl, &merged).await?;
    }
    crate::util::info(format!("done: {root} is ready"));
    Ok(())
}

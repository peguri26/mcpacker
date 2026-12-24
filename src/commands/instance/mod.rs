pub mod backup;
pub mod export;
pub mod init;
pub mod install;
pub mod run;

/// Install the selected client loader, returning the root profile ID for the
/// inheritance chain. A loader profile ID is never a Minecraft version ID.
pub(crate) async fn ensure_client_loader(
    dl: &crate::net::download::Downloader,
    minecraft: &str,
    loader: &str,
    version: Option<&str>,
) -> anyhow::Result<String> {
    crate::mc::version::validate_version_id(minecraft)?;
    if let Some(version) = version {
        crate::mc::version::validate_version_id(version)?;
    }
    Ok(match loader {
        "none" if version.is_none() => minecraft.to_owned(),
        "none" => anyhow::bail!("Vanilla does not use a loader version"),
        "fabric" => {
            crate::mc::fabric::ensure_installed(dl, minecraft, version)
                .await?
                .id
        }
        "forge" => {
            crate::mc::forge::ensure_installed(dl, minecraft, version)
                .await?
                .id
        }
        "quilt" => {
            crate::mc::quilt::ensure_installed(dl, minecraft, version)
                .await?
                .id
        }
        "neoforge" => {
            crate::mc::neoforge::ensure_installed(dl, minecraft, version)
                .await?
                .id
        }
        other => anyhow::bail!("unknown loader: {other}"),
    })
}

pub(crate) async fn prepare_assets(
    dl: &crate::net::download::Downloader,
    merged: &crate::launch::Merged,
) -> anyhow::Result<()> {
    use crate::mc::assets;
    use anyhow::Context;
    let asset_index = merged
        .asset_index
        .as_ref()
        .context("version chain missing assetIndex")?;
    let index_path =
        crate::core::paths::assets_indexes_dir().join(format!("{}.json", asset_index.id));
    if !index_path.exists() {
        anyhow::bail!("asset index missing: {}", index_path.display());
    }
    assets::ensure_assets(dl, &index_path, &asset_index.id).await?;
    let count = assets::materialize_virtual_tree(&index_path, &asset_index.id)?;
    if count > 0 {
        crate::util::info(format!(
            "materialized {count} legacy asset entries for index '{}'",
            asset_index.id
        ));
    }
    Ok(())
}

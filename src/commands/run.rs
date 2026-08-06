use anyhow::{Context, Result, bail};

use crate::auth;
use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::core::paths;
use crate::launch::{self, AuthInfo};
use crate::mc::assets;
use crate::net::download::Downloader;
use crate::util;

pub async fn run(offline: bool, account: Option<&str>, username: Option<&str>) -> Result<()> {
    if !offline && username.is_some() {
        bail!("--username 仅在 --offline 模式下使用");
    }
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir)?;

    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // 1. 确保 vanilla 版本已安装（幂等），得到具体版本 id
    let vanilla =
        crate::commands::install::ensure_version(&dl, &inst.instance.minecraft, None).await?;

    // 1b. 加载器（M2）：fabric / neoforge，幂等；root id = 补丁版本 id
    let root_id = match inst.instance.loader.as_str() {
        "none" => vanilla.id.clone(),
        "fabric" => {
            crate::mc::fabric::ensure_installed(
                &dl,
                &vanilla.id,
                inst.instance.loader_version.as_deref(),
            )
            .await?
            .id
        }
        "neoforge" => {
            crate::mc::neoforge::ensure_installed(
                &dl,
                &vanilla.id,
                inst.instance.loader_version.as_deref(),
            )
            .await?
            .id
        }
        other => bail!("未知加载器: {other}"),
    };

    // 2. 写 lock（游戏版本 + client jar sha1）
    let client_sha1 = vanilla
        .downloads
        .client
        .as_ref()
        .map(|c| c.sha1.clone())
        .unwrap_or_default();
    Lock::new(&root_id, &client_sha1).save(&dir)?;

    // 3. 账号（离线 / 微软，过期自动刷新）
    let auth_info = if offline {
        AuthInfo {
            username: username.unwrap_or("Steve").to_string(),
            uuid: util::uuid_v4().replace('-', ""),
            access_token: "0".to_string(),
            user_type: "legacy".to_string(),
        }
    } else {
        let mut auth = auth::load_auth();
        let acc = auth::valid_account(&mut auth, account).await?;
        AuthInfo {
            username: acc.username,
            uuid: acc.uuid,
            access_token: acc.access_token,
            user_type: "msa".to_string(),
        }
    };

    // 4. 继承链合并 + 游戏资源补齐
    let chain = launch::load_chain(&root_id)?;
    let merged = launch::merge(&chain)?;
    let asset_index = merged
        .asset_index
        .clone()
        .context("版本链缺少 assetIndex")?;
    let index_path = paths::assets_indexes_dir().join(format!("{}.json", asset_index.id));
    if !index_path.exists() {
        bail!(
            "资源索引缺失: {}（运行 mcv install {}）",
            index_path.display(),
            asset_index.id
        );
    }
    assets::ensure_assets(&dl, &index_path, &asset_index.id).await?;

    // 5. 启动
    let code = launch::launch(&dl, &merged, &inst, &dir, &cfg, &auth_info).await?;
    if code != 0 {
        bail!("游戏退出（退出码 {code}）");
    }
    Ok(())
}

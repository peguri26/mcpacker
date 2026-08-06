use anyhow::{bail, Result};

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
    if inst.instance.loader != "none" {
        bail!(
            "加载器 {} 尚未支持（M2 实现）",
            inst.instance.loader
        );
    }

    let cfg = Config::load()?;
    let dl = Downloader::new(&cfg);

    // 1. 确保版本已安装（幂等，缺失自动下载）
    let vj = crate::commands::install::ensure_version(&dl, &inst.instance.minecraft, None).await?;

    // 2. 写 lock（M1 最小化：游戏版本 + client jar sha1）
    let client_sha1 = vj
        .downloads
        .client
        .as_ref()
        .map(|c| c.sha1.clone())
        .unwrap_or_default();
    Lock::new(&vj.id, &client_sha1).save(&dir)?;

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

    // 4. 游戏资源（按索引补齐缺失）
    if let Some(ai) = &vj.asset_index {
        let index_path = paths::assets_indexes_dir().join(format!("{}.json", ai.id));
        if !index_path.exists() {
            bail!(
                "资源索引缺失: {}（运行 mcv install {}）",
                index_path.display(),
                vj.id
            );
        }
        assets::ensure_assets(&dl, &index_path, &ai.id).await?;
    }

    // 5. 继承链合并 + 启动
    let chain = launch::load_chain(&vj.id)?;
    let merged = launch::merge(&chain)?;
    let code = launch::launch(&dl, &merged, &inst, &dir, &cfg, &auth_info).await?;
    if code != 0 {
        bail!("游戏退出（退出码 {code}）");
    }
    Ok(())
}

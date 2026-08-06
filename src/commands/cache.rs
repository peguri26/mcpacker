use anyhow::Result;

use crate::core::paths;

pub async fn dir() -> Result<()> {
    println!("{}", paths::cache_dir().display());
    Ok(())
}

/// 清理：installer 下载残留 + 空目录
pub async fn prune() -> Result<()> {
    let installers = paths::cache_dir().join("installers");
    let mut freed = 0u64;
    if installers.is_dir() {
        for e in std::fs::read_dir(&installers)? {
            let p = e?.path();
            if p.is_dir() {
                if let Ok(m) = std::fs::metadata(&p) {
                    freed += m.len();
                }
                let _ = std::fs::remove_dir_all(&p);
            }
        }
    }
    println!("已清理 installer 临时文件（{} MB）", freed / 1024 / 1024);
    println!("缓存目录: {}", paths::cache_dir().display());
    Ok(())
}

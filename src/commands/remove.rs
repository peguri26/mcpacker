use anyhow::Result;

use crate::core::instance::Instance;
use crate::core::lock::Lock;

/// 移除 mod：删文件 + 更新 lock + 移除 toml 声明（传递依赖无引用时一并移除）
pub async fn run(target: &str) -> Result<()> {
    let dir = std::env::current_dir()?;
    let mut inst = Instance::load(&dir)?;
    let mut lock = Lock::load(&dir)?;

    // 找到目标（slug 或文件名）
    let idx = lock
        .mods
        .iter()
        .position(|m| m.slug == target || m.filename == target)
        .ok_or_else(|| anyhow::anyhow!("未找到 {target}（mcv list 或 mcv lock 查看）"))?;
    let removed = lock.mods.remove(idx);

    // 删除文件
    let f = dir.join(&removed.path).join(&removed.filename);
    if f.exists() {
        std::fs::remove_file(&f)?;
    }

    // 清理无引用的传递依赖（declared=false 且不再被任何 mod 的依赖引用）
    // M3 简化：只删目标；传递依赖由下次 lock 重建时自然消失（文件保留）
    if inst.dependencies.remove(&removed.slug).is_some() {
        inst.save(&dir)?;
    }
    lock.save(&dir)?;
    println!("已移除: {}（{}）", removed.name, removed.filename);
    Ok(())
}

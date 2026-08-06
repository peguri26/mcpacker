use anyhow::Result;

use crate::core::instance::Instance;
use crate::core::paths;

fn cached_versions() -> Vec<String> {
    let dir = paths::versions_dir();
    let mut list = Vec::new();
    if let Ok(entries) = std::fs::read_dir(&dir) {
        for e in entries.flatten() {
            let id = e.file_name().to_string_lossy().to_string();
            if e.path().join(format!("{id}.json")).exists() {
                list.push(id);
            }
        }
    }
    list.sort();
    list
}

pub async fn versions(json: bool) -> Result<()> {
    let list = cached_versions();
    if json {
        println!("{}", serde_json::to_string_pretty(&list)?);
    } else if list.is_empty() {
        println!("缓存中没有已安装版本（运行 mcv install <版本>）");
    } else {
        for v in &list {
            println!("{v}");
        }
    }
    Ok(())
}

pub async fn instances(json: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    match Instance::load(&dir) {
        Ok(inst) => {
            if json {
                let v = serde_json::json!([{
                    "path": dir.display().to_string(),
                    "name": inst.instance.name,
                    "minecraft": inst.instance.minecraft,
                    "loader": inst.instance.loader,
                }]);
                println!("{}", serde_json::to_string_pretty(&v)?);
            } else {
                println!(
                    "{}（{}，mc={}，loader={}）",
                    inst.instance.name,
                    dir.display(),
                    inst.instance.minecraft,
                    inst.instance.loader
                );
            }
        }
        Err(_) => {
            if json {
                println!("[]");
            } else {
                println!("当前目录不是 mcv 实例（先运行 mcv init）");
            }
        }
    }
    Ok(())
}

pub async fn all(json: bool) -> Result<()> {
    if json {
        let versions = cached_versions();
        let dir = std::env::current_dir()?;
        let inst = Instance::load(&dir).ok().map(|i| {
            serde_json::json!({
                "path": dir.display().to_string(),
                "name": i.instance.name,
                "minecraft": i.instance.minecraft,
                "loader": i.instance.loader,
            })
        });
        let out = serde_json::json!({ "versions": versions, "instances": inst });
        println!("{}", serde_json::to_string_pretty(&out)?);
        return Ok(());
    }
    println!("== 缓存版本 ==");
    versions(false).await?;
    println!();
    println!("== 实例 ==");
    instances(false).await?;
    Ok(())
}

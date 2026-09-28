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
        crate::util::info("no installed versions in cache (run 'mcv install <version>')");
    } else {
        for v in &list {
            println!("{v}");
        }
    }
    Ok(())
}

pub async fn instances(json: bool) -> Result<()> {
    let mut reg = crate::core::registry::InstanceRegistry::load()?;
    let dirs = reg.active_dirs();

    let mut list = Vec::new();
    for d in &dirs {
        if let Ok(inst) = Instance::load(d) {
            list.push((d.clone(), inst));
        }
    }

    // Also check current directory if not already in list
    if let Ok(cur_dir) = std::env::current_dir()
        && let Ok(cur_inst) = Instance::load(&cur_dir)
        && !list.iter().any(|(d, _)| d == &cur_dir)
    {
        list.push((cur_dir, cur_inst));
    }

    if json {
        let items: Vec<serde_json::Value> = list
            .iter()
            .map(|(d, inst)| {
                serde_json::json!({
                    "path": d.display().to_string(),
                    "name": inst.instance.name,
                    "minecraft": inst.instance.minecraft,
                    "loader": inst.instance.loader,
                })
            })
            .collect();
        println!("{}", serde_json::to_string_pretty(&items)?);
        return Ok(());
    }

    if list.is_empty() {
        crate::util::info(
            "no registered mcv instances found (run 'mcv init' in a project directory)",
        );
        return Ok(());
    }

    crate::util::info(format!("registered instances ({}):", list.len()));
    for (d, inst) in &list {
        println!(
            "  {} ({}, mc={}, loader={})",
            inst.instance.name,
            d.display(),
            inst.instance.minecraft,
            inst.instance.loader
        );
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
    crate::util::info("== Cached Versions ==");
    versions(false).await?;
    println!();
    crate::util::info("== Instances ==");
    instances(false).await?;
    Ok(())
}

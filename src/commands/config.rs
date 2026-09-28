use anyhow::Result;

use crate::core::config::Config;

pub async fn get(key: &str) -> Result<()> {
    let cfg = Config::load()?;
    println!("{}", cfg.get_str(key)?);
    Ok(())
}

pub async fn set(key: &str, value: &str) -> Result<()> {
    let mut cfg = Config::load()?;
    let old = cfg.set_str(key, value)?;
    match old.is_empty() {
        true => crate::util::info(format!("{key} = {value}")),
        false => crate::util::info(format!("{key} = {value} (previous: {old})")),
    }
    Ok(())
}

pub async fn list(json: bool) -> Result<()> {
    let cfg = Config::load()?;
    if json {
        let v = serde_json::json!({
            "curseforge_key": cfg.curseforge_key,
            "mirror": cfg.mirror,
            "proxy": cfg.proxy,
            "concurrency": cfg.concurrency,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        println!("curseforge-key = {}", cfg.curseforge_key);
        println!("mirror = {}", cfg.mirror);
        println!("proxy = {}", cfg.proxy.join(","));
        println!("concurrency = {}", cfg.concurrency);
    }
    Ok(())
}

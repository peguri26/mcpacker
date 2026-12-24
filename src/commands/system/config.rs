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
    if key == "curseforge-key" {
        crate::util::info(if value.is_empty() {
            "curseforge-key cleared"
        } else {
            "curseforge-key set"
        });
        return Ok(());
    }
    match old.is_empty() {
        true => crate::util::info(format!("{key} = {value}")),
        false => crate::util::info(format!("{key} = {value} (previous: {old})")),
    }
    Ok(())
}

/// Show only that a secret is set, never the secret itself
fn mask(secret: &str) -> String {
    if secret.is_empty() {
        String::new()
    } else {
        "<set>".to_owned()
    }
}

pub async fn list(json: bool) -> Result<()> {
    let cfg = Config::load()?;
    // A public application ID is not secret, but a malformed manually edited
    // config might contain something else. Validate before printing.
    let microsoft_client_id = cfg.get_str("microsoft-client-id")?;
    if json {
        let v = serde_json::json!({
            "curseforge_key": mask(&cfg.curseforge_key),
            "microsoft_client_id": microsoft_client_id,
            "curseforge_source": cfg.curseforge_source,
            "mirror": cfg.mirror,
            "proxy": cfg.proxy,
            "concurrency": cfg.concurrency,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        println!("curseforge-key = {}", mask(&cfg.curseforge_key));
        println!("microsoft-client-id = {microsoft_client_id}");
        println!("curseforge-source = {}", cfg.curseforge_source);
        println!("mirror = {}", cfg.mirror);
        println!("proxy = {}", cfg.proxy.join(","));
        println!("concurrency = {}", cfg.concurrency);
    }
    Ok(())
}

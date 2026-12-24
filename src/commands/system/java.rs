use anyhow::Result;

use crate::java;

pub async fn install(major: &str) -> Result<()> {
    java::install(major).await
}

pub async fn list(json: bool) -> Result<()> {
    let installed = java::installed_list();
    let system = java::detect_system_java();
    if json {
        let sys =
            system.map(|(p, v)| serde_json::json!({ "path": p.display().to_string(), "major": v }));
        let v = serde_json::json!({
            "managed": installed.iter().map(|(m, v)| serde_json::json!({"major": m, "version": v})).collect::<Vec<_>>(),
            "system": sys,
        });
        println!("{}", serde_json::to_string_pretty(&v)?);
        return Ok(());
    }
    if installed.is_empty() {
        crate::util::info("managed Java: none (run 'mcv java install <major>')");
    } else {
        crate::util::info("managed Java:");
        for (major, ver) in &installed {
            println!("  {major} ({ver})");
        }
    }
    match system {
        Some((path, ver)) => crate::util::info(format!("system Java: {} ({ver})", path.display())),
        None => crate::util::info("system Java: not detected"),
    }
    Ok(())
}

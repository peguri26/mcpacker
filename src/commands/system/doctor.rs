use std::collections::HashMap;

use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;

/// Environment diagnosis: Java match / token validity / duplicate mods / config
pub async fn run(json: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let _inst = Instance::load(&dir)?;
    let cfg = Config::load()?;
    let lock = Lock::load(&dir)?;
    let mut items: Vec<serde_json::Value> = Vec::new();
    let mut issues: Vec<String> = Vec::new();
    let mut report = |status: &str, msg: String, issue: Option<String>| {
        if let Some(i) = issue {
            issues.push(i);
        }
        items.push(serde_json::json!({ "status": status, "message": msg }));
    };

    // 1. Java matching
    let major = match crate::launch::load_chain(&lock.minecraft.id) {
        Ok(chain) => crate::launch::merge(&chain)
            .ok()
            .and_then(|m| m.java_version.map(|j| j.major_version))
            .unwrap_or(8),
        Err(_) => 8,
    };
    match crate::java::resolve_java(major) {
        Ok(p) => report("ok", format!("Java {major}: {}", p.display()), None),
        Err(e) => report(
            "error",
            e.to_string(),
            Some(format!("Java {major} missing")),
        ),
    }

    // 2. Account tokens
    let auth = crate::auth::load_auth();
    if auth.accounts.is_empty() {
        report(
            "warn",
            "no accounts logged in (offline mode available)".to_string(),
            None,
        );
    } else {
        for (name, acc) in &auth.accounts {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::SystemTime::UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0);
            let expired = acc.expires_at > 0 && acc.expires_at <= now;
            if expired {
                report(
                    "warn",
                    format!("account '{name}' token is expired (will auto-refresh on launch)"),
                    None,
                );
            } else {
                report("ok", format!("account '{name}' token is valid"), None);
            }
        }
    }

    // 3. Duplicate mod detection
    let mut by_stem: HashMap<String, Vec<String>> = HashMap::new();
    if let Ok(entries) = std::fs::read_dir(dir.join("mods")) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if name.ends_with(".jar") {
                let stem = name
                    .trim_end_matches(".jar")
                    .split(|c: char| c.is_ascii_digit())
                    .next()
                    .unwrap_or(&name)
                    .to_string();
                by_stem.entry(stem).or_default().push(name);
            }
        }
    }
    let dupes: Vec<&Vec<String>> = by_stem.values().filter(|v| v.len() > 1).collect();
    if dupes.is_empty() {
        report("ok", "mods/ has no duplicates".to_string(), None);
    } else {
        for d in &dupes {
            let joined = d.join(" / ");
            report(
                "error",
                format!("suspected duplicate mods: {joined}"),
                Some(format!("duplicate mod: {joined}")),
            );
        }
    }

    // 4. Configuration
    report(
        "ok",
        format!("mirror={} concurrency={}", cfg.mirror, cfg.concurrency),
        None,
    );
    if cfg.curseforge_key.is_empty() {
        report(
            "warn",
            "curseforge-key is not configured (CurseForge modpacks fall back to public proxy)"
                .to_string(),
            None,
        );
    }
    report("ok", format!("lock: {} mods", lock.mods.len()), None);

    if json {
        let v = serde_json::json!({ "issues": issues, "ok": issues.is_empty(), "checks": items });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        for i in &items {
            let msg = i["message"].as_str().unwrap_or("");
            match i["status"].as_str().unwrap_or("") {
                "ok" => crate::util::info(msg),
                "error" => crate::util::error(msg),
                _ => crate::util::warn(msg),
            };
        }
        if !issues.is_empty() {
            crate::util::warn(format!("found {} issues", issues.len()));
        }
    }
    Ok(())
}

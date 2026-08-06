use std::collections::HashMap;

use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;

/// 环境诊断：Java 匹配 / 令牌 / 重复 mod / 配置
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

    // 1. Java 匹配（版本链要求的 major vs 可用）
    let major = match crate::launch::load_chain(&lock.minecraft.id) {
        Ok(chain) => crate::launch::merge(&chain)
            .ok()
            .and_then(|m| m.java_version.map(|j| j.major_version))
            .unwrap_or(8),
        Err(_) => 8,
    };
    match crate::java::resolve_java(major) {
        Ok(p) => report("ok", format!("Java {major}: {}", p.display()), None),
        Err(e) => report("error", e.to_string(), Some(format!("Java {major} 缺失"))),
    }

    // 2. 令牌
    let auth = crate::auth::load_auth();
    if auth.accounts.is_empty() {
        report("warn", "未登录账号（离线模式可用）".to_string(), None);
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
                    format!("账号 {name} 令牌已过期（运行时自动刷新）"),
                    None,
                );
            } else {
                report("ok", format!("账号 {name}"), None);
            }
        }
    }

    // 3. 重复 mod 检测（mods/ 下同名不同版本）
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
        report("ok", "mods/ 无重复".to_string(), None);
    } else {
        for d in &dupes {
            let joined = d.join(" / ");
            report(
                "error",
                format!("疑似重复: {joined}"),
                Some(format!("重复 mod: {joined}")),
            );
        }
    }

    // 4. 配置
    report(
        "ok",
        format!("mirror={} concurrency={}", cfg.mirror, cfg.concurrency),
        None,
    );
    if cfg.curseforge_key.is_empty() {
        report(
            "warn",
            "未配置 curseforge-key（CurseForge 整合包走公共代理）".to_string(),
            None,
        );
    }
    report("ok", format!("lock: {} 个 mod", lock.mods.len()), None);

    if json {
        let v = serde_json::json!({ "issues": issues, "ok": issues.is_empty(), "checks": items });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        for i in &items {
            let mark = match i["status"].as_str().unwrap_or("") {
                "ok" => "✓",
                "error" => "✗",
                _ => "△",
            };
            println!("{mark} {}", i["message"].as_str().unwrap_or(""));
        }
        if !issues.is_empty() {
            println!("发现 {} 个问题", issues.len());
        }
    }
    Ok(())
}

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
    let mut issues: Vec<String> = Vec::new();

    // 1. Java 匹配（版本链要求的 major vs 可用）
    let major = match crate::launch::load_chain(&lock.minecraft.id) {
        Ok(chain) => crate::launch::merge(&chain)
            .ok()
            .and_then(|m| m.java_version.map(|j| j.major_version))
            .unwrap_or(8),
        Err(_) => 8,
    };
    match crate::java::resolve_java(major) {
        Ok(p) => println!("✓ Java {major}: {}", p.display()),
        Err(e) => {
            println!("✗ {e}");
            issues.push(format!("Java {major} 缺失"));
        }
    }

    // 2. 令牌
    let auth = crate::auth::load_auth();
    if auth.accounts.is_empty() {
        println!("△ 未登录账号（离线模式可用）");
    } else {
        for (name, acc) in &auth.accounts {
            let expired = acc.expires_at > 0
                && acc.expires_at
                    <= std::time::SystemTime::now()
                        .duration_since(std::time::SystemTime::UNIX_EPOCH)
                        .map(|d| d.as_secs() as i64)
                        .unwrap_or(0);
            println!(
                "{} 账号 {name}{}",
                if expired { "✗" } else { "✓" },
                if expired {
                    "（令牌已过期，运行时自动刷新）"
                } else {
                    ""
                }
            );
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
        println!("✓ mods/ 无重复");
    } else {
        for d in &dupes {
            println!("✗ 疑似重复: {}", d.join(" / "));
            issues.push(format!("重复 mod: {}", d.join(", ")));
        }
    }

    // 4. 配置
    println!("✓ mirror={} concurrency={}", cfg.mirror, cfg.concurrency);
    if cfg.curseforge_key.is_empty() {
        println!("△ 未配置 curseforge-key（CurseForge 整合包走公共代理）");
    }
    println!("lock: {} 个 mod", lock.mods.len());

    if json {
        let v = serde_json::json!({ "issues": issues, "ok": issues.is_empty() });
        println!("{}", serde_json::to_string_pretty(&v)?);
    }
    Ok(())
}

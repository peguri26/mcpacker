use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;

/// Environment diagnosis: Java match / token validity / duplicate mods / config
pub async fn run(json: bool) -> Result<()> {
    let dir = std::env::current_dir()?;
    let inst = Instance::load(&dir).ok();
    let lock = Lock::load(&dir).ok();
    let cfg = Config::load()?;

    let mut items: Vec<serde_json::Value> = Vec::new();
    let mut issues: Vec<String> = Vec::new();
    let mut report = |status: &str, msg: String, issue: Option<String>| {
        if let Some(i) = issue {
            issues.push(i);
        }
        items.push(serde_json::json!({ "status": status, "message": msg }));
    };

    // 1. Instance context
    if let Some(i) = &inst {
        report(
            "ok",
            format!(
                "instance '{}' (mc={}, loader={})",
                i.instance.name, i.instance.minecraft, i.instance.loader
            ),
            None,
        );

        // Java matching for current instance
        let target_id = lock
            .as_ref()
            .map(|l| l.minecraft.id.as_str())
            .unwrap_or(i.instance.minecraft.as_str());

        let major = match crate::launch::load_chain(target_id) {
            Ok(chain) => crate::launch::merge(&chain)
                .ok()
                .and_then(|m| m.java_version.map(|j| j.major_version))
                .unwrap_or(21),
            Err(_) => 21,
        };
        match crate::java::resolve_java(major) {
            Ok(p) => report("ok", format!("Java {major}: {}", p.display()), None),
            Err(e) => report(
                "error",
                e.to_string(),
                Some(format!("Java {major} missing")),
            ),
        }

        // Mods: what the jars on disk actually declare about each other.
        //
        // The lock says what should be there; the bytes say what is. Jars the lock does not know
        // about (a local file, `add --no-save`) are read too, so nothing is invisible.
        let mods_dir = dir.join("mods");
        let mut entries: Vec<(String, String, String, Option<crate::mc::jarfacts::JarFacts>)> =
            Vec::new();
        if let Some(lock) = &lock {
            for m in lock.mods.iter().filter(|m| m.path == "mods") {
                let path = dir.join(&m.path).join(&m.filename);
                if !path.exists() {
                    continue;
                }
                let facts = crate::mc::jarfacts::read_cached(&m.sha1, &path).ok();
                entries.push((m.slug.clone(), m.filename.clone(), m.side.clone(), facts));
            }
        }
        if let Ok(dir_entries) = std::fs::read_dir(&mods_dir) {
            for entry in dir_entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if !name.ends_with(".jar") || entries.iter().any(|(_, f, _, _)| f == &name) {
                    continue;
                }
                let facts = crate::mc::jarfacts::read(&entry.path()).ok();
                entries.push((name.clone(), name, "both".to_string(), facts));
            }
        }
        let installed: Vec<crate::mc::jarfacts::Installed> = entries
            .iter()
            .map(|(slug, filename, side, facts)| crate::mc::jarfacts::Installed {
                slug,
                filename,
                side,
                facts: facts.as_ref(),
            })
            .collect();
        let loader = i.instance.loader.clone();
        let findings = crate::mc::jarfacts::check(
            &installed,
            &loader,
            crate::commands::mods::lock::instance_side(&dir),
        );
        if installed.is_empty() {
            report("ok", "mods/ is empty".to_string(), None);
        } else if findings.is_empty() {
            report(
                "ok",
                format!(
                    "mods/: {} jars checked, no dependency or loader problems",
                    installed.len()
                ),
                None,
            );
        } else {
            for finding in &findings {
                let mut message = format!("{}: {}", finding.project, finding.message);
                if let Some(fix) = &finding.fix {
                    message.push_str(&format!(" ({fix})"));
                }
                let issue = match finding.severity {
                    crate::mc::resolve::Severity::Blocker => {
                        Some(format!("{}: {}", finding.project, finding.message))
                    }
                    _ => None,
                };
                let status = match finding.severity {
                    crate::mc::resolve::Severity::Blocker => "error",
                    crate::mc::resolve::Severity::Warning => "warn",
                    crate::mc::resolve::Severity::Note => "info",
                };
                report(status, message, issue);
            }
        }

        if let Some(l) = &lock {
            report("ok", format!("lock: {} mods pinned", l.mods.len()), None);
        }
    } else {
        report(
            "info",
            "current directory is not an mcv instance (run 'mcv init' to create one)".to_string(),
            None,
        );

        // Probe system Java when outside an instance
        match crate::java::resolve_java(21) {
            Ok(p) => report("ok", format!("default Java (21): {}", p.display()), None),
            Err(_) => {
                if let Some((p, v)) = crate::java::detect_system_java() {
                    report("ok", format!("system Java ({v}): {}", p.display()), None);
                } else {
                    report(
                        "warn",
                        "no compatible Java found (run 'mcv java install 21')".to_string(),
                        None,
                    );
                }
            }
        }
    }

    // 2. Account tokens
    let auth = crate::auth::load_auth();
    if auth.accounts.is_empty() {
        report(
            "warn",
            "no accounts logged in (run 'mcv login' or use --offline)".to_string(),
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

    // 3. Global configuration
    report(
        "ok",
        format!("mirror={} concurrency={}", cfg.mirror, cfg.concurrency),
        None,
    );
    if cfg.curseforge_key.is_empty() {
        report(
            "info",
            "curseforge-key is not configured (CurseForge modpacks fall back to public proxy)"
                .to_string(),
            None,
        );
    }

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

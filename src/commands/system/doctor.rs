use anyhow::Result;

use crate::core::config::Config;
use crate::core::instance::Instance;
use crate::core::lock::Lock;
use crate::mc::source::{Route, SourceId};
use crate::net::download::CurseForgeAccess;

/// Which registry routes this install can use, and what each of them can answer.
///
/// Printed because it explains refusals: a `cf:` key is read through whichever route is
/// configured, and the routes differ in what they can look up — the community mirror needs no key
/// but has no fingerprint endpoint, so a jar can only be identified by hand-supplied file ids
/// there. One line, and the user knows which of their expectations is wrong.
fn sources_line(cfg: &Config) -> String {
    let mut parts = Vec::new();
    for source in [SourceId::Modrinth, SourceId::CurseForge] {
        let route = match source {
            // Modrinth is read from its own API; the configured download mirror (bmclapi and
            // friends) rewrites artifacts, not metadata.
            SourceId::Modrinth => Route::Official,
            // Which route CurseForge is read through is decided in one place, and this is asking
            // that place rather than re-deriving it: a report that guesses how the client works is
            // worse than no report.
            SourceId::CurseForge => CurseForgeAccess::from_config(cfg).route,
        };
        let caps = source.capabilities(route);
        let mut notes = Vec::new();
        if caps.needs_key {
            notes.push("key configured".to_string());
        }
        if !caps.hash_lookup {
            notes.push("no hash lookup".to_string());
        }
        // Asked of the route, not of the key again: the mirror *is* the fallback, so saying it in
        // the same breath as the route keeps the two from being derived differently.
        if route == Route::Mirror {
            notes.push("modpacks fall back to the mirror".to_string());
        }
        parts.push(match notes.is_empty() {
            true => format!("{} via {}", source.as_str(), route.as_str()),
            false => format!(
                "{} via {} ({})",
                source.as_str(),
                route.as_str(),
                notes.join(", ")
            ),
        });
    }
    format!("sources: {}", parts.join("; "))
}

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
    report("info", sources_line(&cfg), None);

    if json {
        let v = serde_json::json!({ "issues": issues, "ok": issues.is_empty(), "checks": items });
        println!("{}", serde_json::to_string_pretty(&v)?);
    } else {
        for i in &items {
            let msg = i["message"].as_str().unwrap_or("");
            match i["status"].as_str().unwrap_or("") {
                "ok" => crate::util::info(msg),
                "error" => crate::util::error(msg),
                // A fact about the environment, not a problem with it: an info line that prints as
                // a warning trains people to ignore warnings.
                "info" => crate::util::info(msg),
                _ => crate::util::warn(msg),
            };
        }
        if !issues.is_empty() {
            crate::util::warn(format!("found {} issues", issues.len()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_sources_line_says_what_each_route_can_answer() {
        let mut cfg = Config::default();

        let no_key = sources_line(&cfg);
        assert!(no_key.contains("modrinth via official"), "{no_key}");
        assert!(
            no_key.contains("curseforge via mirror"),
            "with no key the mirror is the only route: {no_key}"
        );
        assert!(
            no_key.contains("no hash lookup"),
            "the honest cost of using the mirror: {no_key}"
        );

        cfg.curseforge_key = "secret".to_string();
        let with_key = sources_line(&cfg);
        assert!(with_key.contains("curseforge via official"), "{with_key}");
        assert!(with_key.contains("key configured"), "{with_key}");
        assert!(
            !with_key.contains("no hash lookup"),
            "a key buys the fingerprint lookup back, so the caveat is gone: {with_key}"
        );
    }
}

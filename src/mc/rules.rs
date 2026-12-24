use crate::mc::manifest::{OsRule, Rule};
use crate::util;

/// 判断 library/argument 的 rules 是否匹配当前平台。
/// 语义与官方 launcher 一致：空列表 = 允许；非空时初始拒绝，最后一条匹配的规则决定。
pub fn rules_match(rules: &[Rule]) -> bool {
    if rules.is_empty() {
        return true;
    }
    let mut result = false;
    for rule in rules {
        if rule_applies(rule) {
            result = rule.action == "allow";
        }
    }
    result
}

fn rule_applies(rule: &Rule) -> bool {
    if let Some(features) = &rule.features {
        // 特性匹配：声明的特性值全为 false 时规则适用（我们非 demo 用户、无自定义分辨率）
        return features
            .as_object()
            .is_some_and(|m| m.values().all(|v| v.as_bool() == Some(false)));
    }
    if let Some(os) = &rule.os {
        return os_applies(os);
    }
    true
}

fn os_applies(os: &OsRule) -> bool {
    if let Some(name) = &os.name {
        let cur = util::mojang_os();
        let cur_new = util::mojang_os_new();
        if name != cur && name != cur_new {
            return false;
        }
    }
    if let Some(arch) = &os.arch
        && arch != util::mojang_arch()
    {
        return false;
    }
    if let Some(pattern) = &os.version
        && !os_version_matches(pattern)
    {
        return false;
    }
    true
}

/// `os.version` is a regex tested against `System.getProperty("os.version")`. Only a handful of
/// release JSONs use it, all of them Windows guards (`^10\.`), so a prefix/anchored matcher is
/// enough — and on a non-Windows host the `name` check has already rejected the rule.
fn os_version_matches(pattern: &str) -> bool {
    match platform_version() {
        Some(actual) => version_pattern_matches(pattern, actual),
        // Unknown version: keep the rule applicable rather than dropping its arguments
        None => true,
    }
}

/// The regex subset actually present in version JSONs: an optional `^` anchor, escaped dots and
/// an optional `$`. Matching is a prefix test about 100% of the time (`^10\.`).
fn version_pattern_matches(pattern: &str, actual: &str) -> bool {
    let anchored_end = pattern.ends_with('$');
    let body = pattern
        .trim_start_matches('^')
        .trim_end_matches('$')
        .replace("\\.", ".");
    if body.is_empty() {
        return true;
    }
    if anchored_end {
        actual == body
    } else {
        actual.starts_with(&body)
    }
}

/// Reported OS version, cached: the only consumer is the Windows guard above.
fn platform_version() -> Option<&'static str> {
    use std::sync::OnceLock;
    static VERSION: OnceLock<Option<String>> = OnceLock::new();
    VERSION
        .get_or_init(|| {
            let (cmd, args): (&str, &[&str]) = if cfg!(target_os = "macos") {
                ("sw_vers", &["-productVersion"])
            } else if cfg!(windows) {
                ("cmd", &["/C", "ver"])
            } else {
                ("uname", &["-r"])
            };
            let out = std::process::Command::new(cmd).args(args).output().ok()?;
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.lines().next()?.trim();
            if cfg!(windows) {
                // "Microsoft Windows [Version 10.0.19045.3693]"
                let start = line.find('[').map(|i| i + 1).unwrap_or(0);
                let end = line.rfind(']').unwrap_or(line.len());
                let inner = line.get(start..end)?;
                inner
                    .split_whitespace()
                    .last()
                    .map(|v| v.to_string())
                    .or(Some(inner.to_string()))
            } else {
                Some(line.to_string())
            }
        })
        .as_deref()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(j: serde_json::Value) -> Rule {
        serde_json::from_value(j).unwrap()
    }

    #[test]
    fn os_version_guard_matches_windows_10_prefix() {
        // Real rule from 1.13-1.18.2: {"os": {"name": "windows", "version": "^10\\."}}
        let win10 = "10.0.19045.3693";
        assert!(version_pattern_matches("^10\\.", win10));
        assert!(version_pattern_matches("^10\\.0", win10));
        assert!(!version_pattern_matches("^99\\.", win10));
        assert!(version_pattern_matches("^10\\.0\\.19045\\.3693$", win10));
        assert!(!version_pattern_matches("^10\\.0\\.1$", win10));
        // Unanchored patterns behave as prefixes too
        assert!(version_pattern_matches("10\\.", win10));
    }

    #[test]
    fn no_rules_means_allow() {
        assert!(rules_match(&[]));
    }

    #[test]
    fn allow_matching_os() {
        let os = if std::env::consts::OS == "macos" {
            "osx"
        } else {
            std::env::consts::OS
        };
        let r = rule(json!({"action": "allow", "os": {"name": os}}));
        assert!(rules_match(&[r]));
    }

    #[test]
    fn disallow_matching_os() {
        let os = if std::env::consts::OS == "macos" {
            "osx"
        } else {
            std::env::consts::OS
        };
        let r = rule(json!({"action": "disallow", "os": {"name": os}}));
        assert!(!rules_match(&[r]));
    }

    #[test]
    fn disallow_then_allow_wins_last() {
        let os = if std::env::consts::OS == "macos" {
            "osx"
        } else {
            std::env::consts::OS
        };
        let r1 = rule(json!({"action": "disallow", "os": {"name": os}}));
        let r2 = rule(json!({"action": "allow", "os": {"name": os}}));
        assert!(rules_match(&[r1, r2]));
    }

    #[test]
    fn unmatched_rules_disallow() {
        // 非空 rules 但都不匹配：默认不适用（官方语义）
        let r = rule(json!({"action": "disallow", "os": {"name": "haiku"}}));
        assert!(!rules_match(&[r]));
        let r2 = rule(json!({"action": "allow", "os": {"name": "haiku"}}));
        assert!(!rules_match(&[r2]));
    }

    #[test]
    fn feature_rule_only_for_demo_users() {
        // is_demo_user: true 的规则：我们不是 demo 用户 → 不应用
        let r = rule(json!({"action": "allow", "features": {"is_demo_user": true}}));
        assert!(!rules_match(&[r]));
    }

    #[test]
    fn feature_rule_false_matches() {
        // is_demo_user: false 的规则：我们不是 demo 用户 → 应用
        let r = rule(json!({"action": "allow", "features": {"is_demo_user": false}}));
        assert!(rules_match(&[r]));
    }

    #[test]
    fn macos_dual_name() {
        if std::env::consts::OS != "macos" {
            return;
        }
        let r_old = rule(json!({"action": "allow", "os": {"name": "osx"}}));
        let r_new = rule(json!({"action": "allow", "os": {"name": "macos"}}));
        assert!(rules_match(&[r_old]));
        assert!(rules_match(&[r_new]));
    }
}

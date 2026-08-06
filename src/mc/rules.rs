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
    // os.version 不匹配：忽略（极少使用，官方 launcher 用 JVM 属性匹配）
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn rule(j: serde_json::Value) -> Rule {
        serde_json::from_value(j).unwrap()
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

use serde::{Deserialize, Serialize};

use crate::config::PermissionConfig;
use crate::store::SavedApproval;

/// Permission effect lattice with strict precedence: `Deny > Ask > Allow`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Effect {
    Allow,
    Ask,
    Deny,
}

impl Effect {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "allow" => Self::Allow,
            "deny" => Self::Deny,
            _ => Self::Ask,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Rule {
    pub action: String,
    pub resource: String,
    pub effect: Effect,
}

/// Composable permission policy (clean-room specification inspired by OpenCode):
/// - `Override`: ordered last-match-wins layers (defaults -> agent -> session)
/// - `Fallback`: settles `Ask` via saved approvals without overriding explicit `Deny` or `Allow`
#[derive(Debug, Clone)]
pub enum Policy {
    Rules(Vec<Rule>),
    Override {
        base: Box<Policy>,
        next: Vec<Rule>,
    },
    Fallback {
        base: Box<Policy>,
        secondary: Box<Policy>,
    },
}

/// Actions that require an explicit rule naming the action rather than a wildcard `*` allow.
const EXPLICIT_ACTIONS: &[&str] = &["artifact_publish", "snapshot_rollback", "swarm_merge", "cli_worker"];

const PATH_ACTIONS: &[&str] = &["read", "edit", "write", "external_directory"];

impl Policy {
    pub fn from_config(cfg: &PermissionConfig, saved: &[SavedApproval]) -> Self {
        let defaults = Policy::Rules(vec![Rule {
            action: "*".into(),
            resource: "*".into(),
            effect: Effect::parse(&cfg.default),
        }]);
        let custom_rules: Vec<Rule> = cfg
            .rules
            .iter()
            .map(|r| Rule {
                action: r.action.clone(),
                resource: r.resource.clone(),
                effect: Effect::parse(&r.effect),
            })
            .collect();
        let base = defaults.with_override(custom_rules);
        if saved.is_empty() {
            return base;
        }
        let saved_rules: Vec<Rule> = saved
            .iter()
            .map(|a| Rule {
                action: a.action.clone(),
                resource: a.resource.clone(),
                effect: Effect::parse(&a.effect),
            })
            .collect();
        Policy::Fallback {
            base: Box::new(base),
            secondary: Box::new(Policy::Rules(saved_rules)),
        }
    }

    pub fn with_override(self, next: Vec<Rule>) -> Self {
        if next.is_empty() {
            return self;
        }
        Policy::Override {
            base: Box::new(self),
            next,
        }
    }

    pub fn evaluate(&self, action: &str, resource: &str) -> Effect {
        self.evaluate_rule(action, resource)
            .map(|r| r.effect)
            .unwrap_or(Effect::Ask)
    }

    #[cfg(test)]
    /// Combines multiple resources under the strict lattice `Deny > Ask > Allow`.
    pub fn evaluate_all(&self, action: &str, resources: &[&str]) -> Effect {
        if resources.is_empty() {
            return self.evaluate(action, "*");
        }
        let mut saw_ask = false;
        for res in resources {
            match self.evaluate(action, res) {
                Effect::Deny => return Effect::Deny,
                Effect::Ask => saw_ask = true,
                Effect::Allow => {}
            }
        }
        if saw_ask {
            Effect::Ask
        } else {
            Effect::Allow
        }
    }

    fn evaluate_rule(&self, action: &str, resource: &str) -> Option<Rule> {
        match self {
            Policy::Rules(rules) => match_last(rules, action, resource),
            Policy::Override { base, next } => {
                match_last(next, action, resource).or_else(|| base.evaluate_rule(action, resource))
            }
            Policy::Fallback { base, secondary } => {
                let primary = base.evaluate_rule(action, resource);
                if let Some(ref p) = primary {
                    if p.effect != Effect::Ask {
                        return primary;
                    }
                }
                secondary.evaluate_rule(action, resource).or(primary)
            }
        }
    }
}

fn is_windows_path_like(resource: &str) -> bool {
    let bytes = resource.as_bytes();
    (bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/'))
        || resource.starts_with("\\\\")
        || resource.starts_with("//")
}

fn ignores_case(action: &str, resource: &str) -> bool {
    if !PATH_ACTIONS.contains(&action) {
        return cfg!(windows);
    }
    if is_windows_path_like(resource) {
        return true;
    }
    cfg!(any(windows, target_os = "macos"))
}

fn matches_action(rule: &Rule, action: &str) -> bool {
    if rule.effect == Effect::Allow
        && rule.action != action
        && EXPLICIT_ACTIONS.contains(&action)
    {
        return false;
    }
    wildcard_match(action, &rule.action, false)
}

fn match_last(rules: &[Rule], action: &str, resource: &str) -> Option<Rule> {
    let norm_res = resource.replace('\\', "/");
    let ignore_case = ignores_case(action, resource);
    rules
        .iter()
        .rev()
        .find(|rule| {
            let norm_pat = rule.resource.replace('\\', "/");
            matches_action(rule, action)
                && (wildcard_match(&norm_res, &norm_pat, ignore_case)
                    || wildcard_match(resource, &rule.resource, ignore_case))
        })
        .cloned()
}

/// Glob-style `*` and `?` wildcard matcher without regex compilation overhead.
pub fn wildcard_match(text: &str, pattern: &str, ignore_case: bool) -> bool {
    let t: Vec<char> = if ignore_case {
        text.to_lowercase().chars().collect()
    } else {
        text.chars().collect()
    };
    let p: Vec<char> = if ignore_case {
        pattern.to_lowercase().chars().collect()
    } else {
        pattern.chars().collect()
    };

    let (mut ti, mut pi) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);

    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            ti += 1;
            pi += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            star_t = ti;
            pi += 1;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::PermissionRuleConfig;

    #[test]
    fn fallback_never_overrides_deny() {
        let cfg = PermissionConfig {
            default: "ask".into(),
            sandbox_mode: "off".into(),
            rules: vec![PermissionRuleConfig {
                action: "shell".into(),
                resource: "rm -rf *".into(),
                effect: "deny".into(),
            }],
        };
        let saved = vec![
            SavedApproval {
                action: "shell".into(),
                resource: "rm -rf *".into(),
                effect: "allow".into(),
                created_at_ms: 1,
            },
            SavedApproval {
                action: "edit".into(),
                resource: "src/*".into(),
                effect: "allow".into(),
                created_at_ms: 2,
            },
        ];
        let policy = Policy::from_config(&cfg, &saved);
        assert_eq!(policy.evaluate("shell", "rm -rf /tmp/x"), Effect::Deny);
        assert_eq!(policy.evaluate("edit", "src/main.rs"), Effect::Allow);
        assert_eq!(policy.evaluate("edit", "docs/readme.md"), Effect::Ask);
    }

    #[test]
    fn explicit_actions_ignore_blanket_allow() {
        let cfg = PermissionConfig {
            default: "allow".into(),
            sandbox_mode: "off".into(),
            rules: vec![],
        };
        let policy = Policy::from_config(&cfg, &[]);
        assert_eq!(policy.evaluate("read", "Cargo.toml"), Effect::Allow);
        assert_eq!(policy.evaluate("snapshot_rollback", "snap_1"), Effect::Ask);
    }

    #[test]
    fn windows_path_case_insensitivity() {
        let cfg = PermissionConfig {
            default: "ask".into(),
            sandbox_mode: "off".into(),
            rules: vec![PermissionRuleConfig {
                action: "edit".into(),
                resource: "C:/Repo/.SWEAT/*".into(),
                effect: "deny".into(),
            }],
        };
        let policy = Policy::from_config(&cfg, &[]);
        assert_eq!(policy.evaluate("edit", "c:\\repo\\.sweat\\secret.yaml"), Effect::Deny);
    }

    #[test]
    fn lattice_precedence_deny_over_ask_over_allow() {
        let cfg = PermissionConfig {
            default: "ask".into(),
            sandbox_mode: "off".into(),
            rules: vec![
                PermissionRuleConfig {
                    action: "edit".into(),
                    resource: "src/*".into(),
                    effect: "allow".into(),
                },
                PermissionRuleConfig {
                    action: "edit".into(),
                    resource: ".env*".into(),
                    effect: "deny".into(),
                },
            ],
        };
        let policy = Policy::from_config(&cfg, &[]);
        assert_eq!(
            policy.evaluate_all("edit", &["src/a.rs", "README.md"]),
            Effect::Ask
        );
        assert_eq!(
            policy.evaluate_all("edit", &["src/a.rs", ".env.local"]),
            Effect::Deny
        );
    }

    #[test]
    fn override_layer_takes_precedence_over_base() {
        let cfg = PermissionConfig {
            default: "ask".into(),
            sandbox_mode: "off".into(),
            rules: vec![PermissionRuleConfig {
                action: "edit".into(),
                resource: "src/*".into(),
                effect: "ask".into(),
            }],
        };
        let policy = Policy::from_config(&cfg, &[]).with_override(vec![Rule {
            action: "edit".into(),
            resource: "src/*".into(),
            effect: Effect::Allow,
        }]);
        assert_eq!(policy.evaluate("edit", "src/lib.rs"), Effect::Allow);
        assert_eq!(policy.evaluate("edit", "Cargo.toml"), Effect::Ask);
    }
}

//! Mojang version-manifest `rules` evaluation.
//!
//! A rule list is a small, order-sensitive condition system used both for `libraries` entries and
//! for `arguments` entries (JVM/game arguments) in a Minecraft `version.json`:
//!
//! * `None` (no `rules` field) means **allow**.
//! * `Some(list)` starts **disallowed**; every matching rule overrides the current decision, so
//!   the **last matching rule wins** (an empty list therefore denies).
//! * A rule matches when *every* condition it specifies matches:
//!   * [`OsRule::name`] (Windows / macOS (`osx`) / Linux),
//!   * [`OsRule::arch`] (x86, x86_64, arm64, ...),
//!   * [`OsRule::version`] (regular expression over the OS version),
//!   * [`OsRule::version_range`] (`[min, max)`, left-closed / right-open),
//!   * [`Rule::features`] (launcher feature flags; an unspecified feature is `false`).
//!
//! The evaluator takes a [`RuleContext`] so launchers can inject their actual platform and feature
//! switches (demo mode, custom resolution, quick-play, ...). [`evaluate_rules`] uses the detected
//! host environment with all features off.

use std::cmp::Ordering;
use std::collections::HashMap;
use std::sync::OnceLock;

use regex::Regex;
use serde::{Deserialize, Serialize};

/// A single Mojang rule.
#[derive(Deserialize, Serialize, Debug, Clone, PartialEq, Eq)]
pub struct Rule {
    /// `"allow"` or `"disallow"`.
    pub action: String,
    /// Optional operating-system restriction. All present fields must match.
    #[serde(default)]
    pub os: Option<OsRule>,
    /// Optional launcher feature switches. All listed features must match; unspecified features
    /// are treated as `false`.
    #[serde(default)]
    pub features: Option<HashMap<String, bool>>,
}

/// Operating-system restrictions of a [`Rule`].
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct OsRule {
    /// `"windows"`, `"osx"` (macOS) or `"linux"`.
    #[serde(default)]
    pub name: Option<String>,
    /// CPU architecture, e.g. `"x86"`, `"x86_64"`, `"arm64"`.
    #[serde(default)]
    pub arch: Option<String>,
    /// Regular expression matched against the OS version string, e.g. `"^10\\."`.
    #[serde(default)]
    pub version: Option<String>,
    /// Numeric OS version interval `[min, max)`.
    #[serde(default, rename = "versionRange", alias = "version_range")]
    pub version_range: Option<OsVersionRange>,
}

/// An OS version interval `[min, max)`: `min` is inclusive, `max` is exclusive.
#[derive(Deserialize, Serialize, Debug, Clone, Default, PartialEq, Eq)]
pub struct OsVersionRange {
    /// Minimum version (inclusive).
    #[serde(default)]
    pub min: Option<String>,
    /// Maximum version (exclusive).
    #[serde(default)]
    pub max: Option<String>,
}

/// The environment a rule list is evaluated against.
///
/// Construct one with [`RuleContext::current`] and adjust it with the builder methods (for example
/// [`RuleContext::with_feature`] to enable `is_demo_user`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuleContext {
    /// Operating-system name in `std::env::consts::OS` form (`windows`, `macos`, `linux`, ...).
    pub os_name: String,
    /// CPU architecture in `std::env::consts::ARCH` form (`x86`, `x86_64`, `aarch64`, ...).
    pub os_arch: String,
    /// Detected or overridden OS version string (e.g. `10.0.22631`, `14.5`, `22.04`).
    pub os_version: Option<String>,
    /// Launcher feature switches (e.g. `is_demo_user`, `has_custom_resolution`).
    pub features: HashMap<String, bool>,
}

impl Default for RuleContext {
    fn default() -> Self {
        Self::current()
    }
}

impl RuleContext {
    /// Build a context from explicit OS fields (handy in tests and for launchers that know the
    /// target runtime). Features start empty (all off).
    #[must_use]
    pub fn new(
        os_name: impl Into<String>,
        os_arch: impl Into<String>,
        os_version: Option<String>,
    ) -> Self {
        Self {
            os_name: os_name.into(),
            os_arch: os_arch.into(),
            os_version,
            features: HashMap::new(),
        }
    }

    /// Detect the host OS name, architecture and best-effort OS version. All features are off.
    #[must_use]
    pub fn current() -> Self {
        Self {
            os_name: std::env::consts::OS.to_string(),
            os_arch: std::env::consts::ARCH.to_string(),
            os_version: detected_os_version(),
            features: HashMap::new(),
        }
    }

    /// Replace the OS name in this context.
    #[must_use]
    pub fn with_os_name(mut self, os_name: impl Into<String>) -> Self {
        self.os_name = os_name.into();
        self
    }

    /// Replace the CPU architecture in this context.
    #[must_use]
    pub fn with_os_arch(mut self, os_arch: impl Into<String>) -> Self {
        self.os_arch = os_arch.into();
        self
    }

    /// Replace the OS version string in this context.
    #[must_use]
    pub fn with_os_version(mut self, os_version: impl Into<String>) -> Self {
        self.os_version = Some(os_version.into());
        self
    }

    /// Merge feature flags into this context.
    #[must_use]
    pub fn with_features(mut self, features: HashMap<String, bool>) -> Self {
        self.features.extend(features);
        self
    }

    /// Set a single launcher feature flag.
    #[must_use]
    pub fn with_feature(mut self, name: impl Into<String>, enabled: bool) -> Self {
        self.features.insert(name.into(), enabled);
        self
    }
}

impl Rule {
    /// Whether this rule's `os` and `features` conditions all match `context`.
    #[must_use]
    pub fn matches(&self, context: &RuleContext) -> bool {
        let os_matches = self.os.as_ref().is_none_or(|os| os.matches(context));
        let features_match = self
            .features
            .as_ref()
            .is_none_or(|features| features_match(features, context));
        os_matches && features_match
    }

    /// The boolean decision this rule applies when it matches: `Some(true)` for `allow`,
    /// `Some(false)` for `disallow`, and `None` for an unrecognised action.
    #[must_use]
    pub fn action_effect(&self) -> Option<bool> {
        match self.action.as_str() {
            "allow" => Some(true),
            "disallow" => Some(false),
            _ => None,
        }
    }
}

impl OsRule {
    /// Whether every condition specified by this `os` object matches `context`.
    #[must_use]
    pub fn matches(&self, context: &RuleContext) -> bool {
        if let Some(name) = &self.name {
            if !os_name_matches(name, &context.os_name) {
                return false;
            }
        }
        if let Some(arch) = &self.arch {
            if !os_arch_matches(arch, &context.os_arch) {
                return false;
            }
        }
        if let Some(pattern) = &self.version {
            if !os_version_matches_regex(pattern, context.os_version.as_deref()) {
                return false;
            }
        }
        if let Some(range) = &self.version_range {
            if !os_version_in_range(range, context.os_version.as_deref()) {
                return false;
            }
        }
        true
    }
}

/// Evaluate a Mojang rule list against the host environment (all launcher features off).
///
/// `None` allows; `Some([])` denies. Matching rules override the current decision in order, so the
/// last matching rule wins.
#[must_use]
pub fn evaluate_rules(rules: &Option<Vec<Rule>>) -> bool {
    evaluate_rules_with_context(rules, &RuleContext::current())
}

/// Evaluate a Mojang rule list against an explicit environment/feature context.
#[must_use]
pub fn evaluate_rules_with_context(rules: &Option<Vec<Rule>>, context: &RuleContext) -> bool {
    let Some(rules) = rules else {
        // No `rules` field -> the entry applies by default.
        return true;
    };
    // A present list starts denied; an empty list stays denied.
    let mut allowed = false;
    for rule in rules {
        if !rule.matches(context) {
            continue;
        }
        if let Some(effect) = rule.action_effect() {
            allowed = effect;
        }
    }
    allowed
}

/// Alias for [`evaluate_rules_with_context`].
#[must_use]
pub fn evaluate_rules_for(rules: &Option<Vec<Rule>>, context: &RuleContext) -> bool {
    evaluate_rules_with_context(rules, context)
}

/// Evaluate a rule list against the host OS with the supplied launcher feature flags.
#[must_use]
pub fn evaluate_rules_with_features(
    rules: &Option<Vec<Rule>>,
    features: &HashMap<String, bool>,
) -> bool {
    let context = RuleContext::current().with_features(features.clone());
    evaluate_rules_with_context(rules, &context)
}

fn features_match(required: &HashMap<String, bool>, context: &RuleContext) -> bool {
    required.iter().all(|(name, expected)| {
        let actual = context.features.get(name).copied().unwrap_or(false);
        actual == *expected
    })
}

fn os_name_matches(rule_name: &str, actual_os: &str) -> bool {
    match rule_name.to_ascii_lowercase().as_str() {
        "windows" => actual_os.eq_ignore_ascii_case("windows"),
        // Mojang calls macOS "osx"; accept "macos" as a convenience alias.
        "osx" | "macos" => actual_os.eq_ignore_ascii_case("macos"),
        "linux" => actual_os.eq_ignore_ascii_case("linux"),
        _ => false,
    }
}

fn os_arch_matches(rule_arch: &str, actual_arch: &str) -> bool {
    match rule_arch.to_ascii_lowercase().as_str() {
        "x86" => actual_arch.eq_ignore_ascii_case("x86"),
        "x86_64" => actual_arch.eq_ignore_ascii_case("x86_64"),
        "arm64" | "aarch64" => actual_arch.eq_ignore_ascii_case("aarch64"),
        "arm32" | "arm" => actual_arch.eq_ignore_ascii_case("arm"),
        other => other.eq_ignore_ascii_case(actual_arch),
    }
}

fn os_version_matches_regex(pattern: &str, version: Option<&str>) -> bool {
    let Some(version) = version.filter(|v| !v.is_empty()) else {
        // Without a known OS version a version-restricted rule cannot be proven to match.
        return false;
    };
    Regex::new(pattern)
        .map(|regex| regex.is_match(version))
        .unwrap_or(false)
}

fn os_version_in_range(range: &OsVersionRange, version: Option<&str>) -> bool {
    let min = range.min.as_deref().filter(|s| !s.is_empty());
    let max = range.max.as_deref().filter(|s| !s.is_empty());
    if min.is_none() && max.is_none() {
        return true;
    }
    let Some(version) = version.filter(|v| !v.is_empty()) else {
        return false;
    };
    if let Some(min) = min {
        if compare_versions(version, min) == Ordering::Less {
            return false;
        }
    }
    if let Some(max) = max {
        // `[min, max)`: anything greater than or equal to `max` is out of range.
        if compare_versions(version, max) != Ordering::Less {
            return false;
        }
    }
    true
}

/// Compare dotted version strings numerically (`10.0.19045` > `10.0.1904`, `10.0` == `10.0.0`).
fn compare_versions(left: &str, right: &str) -> Ordering {
    let left_parts: Vec<&str> = split_version(left);
    let right_parts: Vec<&str> = split_version(right);
    let len = left_parts.len().max(right_parts.len());
    for index in 0..len {
        let l = left_parts.get(index).copied().unwrap_or("0");
        let r = right_parts.get(index).copied().unwrap_or("0");
        let ordering = match (leading_number(l), leading_number(r)) {
            (Some(l_num), Some(r_num)) => l_num.cmp(&r_num),
            _ => l.cmp(r),
        };
        if ordering != Ordering::Equal {
            return ordering;
        }
    }
    Ordering::Equal
}

fn split_version(version: &str) -> Vec<&str> {
    version
        .split(|c: char| c == '.' || c == '-' || c == '_' || c == '+' || c.is_whitespace())
        .collect()
}

fn leading_number(part: &str) -> Option<u64> {
    let digits: String = part.chars().take_while(char::is_ascii_digit).collect();
    if digits.is_empty() {
        None
    } else {
        digits.parse().ok()
    }
}

fn detected_os_version() -> Option<String> {
    // Explicit override (useful for tests or launchers that want to emulate a platform). Checked
    // before the cache so changing the environment takes effect immediately.
    if let Ok(version) = std::env::var("MDT_OS_VERSION") {
        let version = version.trim().to_string();
        if !version.is_empty() {
            return Some(version);
        }
    }
    static DETECTED: OnceLock<Option<String>> = OnceLock::new();
    DETECTED.get_or_init(detect_os_version).clone()
}

fn detect_os_version() -> Option<String> {
    #[cfg(target_os = "windows")]
    {
        // `ver` prints e.g. "Microsoft Windows [Version 10.0.22631.4890]" (localized prefix, same
        // numeric version). Extract the first dotted numeric sequence instead of matching prose.
        let output = std::process::Command::new("cmd")
            .args(["/C", "ver"])
            .output()
            .ok()?;
        if output.status.success() {
            let text = String::from_utf8_lossy(&output.stdout);
            if let Some(version) = extract_dotted_version(&text) {
                return Some(version);
            }
        }
        None
    }

    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("sw_vers")
            .arg("-productVersion")
            .output()
            .ok()?;
        if output.status.success() {
            let version = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if !version.is_empty() {
                return Some(version);
            }
        }
        None
    }

    #[cfg(target_os = "linux")]
    {
        if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
            for line in content.lines() {
                if let Some(rest) = line.strip_prefix("VERSION_ID=") {
                    let version = rest.trim().trim_matches(['"', '\'']).to_string();
                    if !version.is_empty() {
                        return Some(version);
                    }
                }
            }
        }
        if let Ok(content) = std::fs::read_to_string("/proc/sys/kernel/osrelease") {
            let version = content.trim().to_string();
            if !version.is_empty() {
                return Some(version);
            }
        }
        None
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        None
    }
}

/// Extract the first dotted numeric version (`10.0.22631.4890`) from a string.
#[cfg(any(target_os = "windows", test))]
fn extract_dotted_version(text: &str) -> Option<String> {
    let bytes = text.as_bytes();
    let mut start = None;
    let mut end = 0;
    let mut dots = 0usize;
    for (index, byte) in bytes.iter().enumerate() {
        match byte {
            b'0'..=b'9' => {
                if start.is_none() {
                    start = Some(index);
                }
                end = index + 1;
            }
            b'.' => {
                if start.is_some() {
                    dots += 1;
                    end = index + 1;
                }
            }
            _ => {
                if start.is_some() && dots > 0 {
                    break;
                }
                start = None;
                dots = 0;
            }
        }
    }
    if start.is_some() && dots > 0 {
        let version = text[..end]
            .get(start.unwrap()..end)?
            .trim_end_matches('.')
            .to_string();
        if version.matches('.').count() >= 1 {
            return Some(version);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(action: &str, os: Option<OsRule>, features: Option<HashMap<String, bool>>) -> Rule {
        Rule {
            action: action.to_string(),
            os,
            features,
        }
    }

    fn os(name: Option<&str>, arch: Option<&str>) -> OsRule {
        OsRule {
            name: name.map(str::to_string),
            arch: arch.map(str::to_string),
            version: None,
            version_range: None,
        }
    }

    fn ctx(os_name: &str, os_arch: &str, os_version: Option<&str>) -> RuleContext {
        RuleContext::new(os_name, os_arch, os_version.map(str::to_string))
    }

    #[test]
    fn no_rules_means_allow_and_empty_list_denies() {
        assert!(evaluate_rules_with_context(
            &None,
            &ctx("windows", "x86_64", None)
        ));
        assert!(!evaluate_rules_with_context(
            &Some(Vec::new()),
            &ctx("windows", "x86_64", None)
        ));
    }

    #[test]
    fn allow_without_conditions_allows() {
        let rules = Some(vec![rule("allow", None, None)]);
        assert!(evaluate_rules_with_context(
            &rules,
            &ctx("linux", "x86_64", None)
        ));
    }

    #[test]
    fn disallow_by_default_and_last_matching_rule_wins() {
        let disallow = rule("disallow", None, None);
        let allow = rule("allow", None, None);
        assert!(!evaluate_rules_with_context(
            &Some(vec![disallow.clone()]),
            &ctx("linux", "x86_64", None)
        ));
        assert!(!evaluate_rules_with_context(
            &Some(vec![allow.clone(), disallow.clone()]),
            &ctx("linux", "x86_64", None)
        ));
        assert!(evaluate_rules_with_context(
            &Some(vec![disallow.clone(), allow.clone()]),
            &ctx("linux", "x86_64", None)
        ));
        // Non-matching rules do not affect the current decision.
        let os_only = rule("disallow", Some(os(Some("windows"), None)), None);
        assert!(evaluate_rules_with_context(
            &Some(vec![allow, os_only]),
            &ctx("linux", "x86_64", None)
        ));
    }

    #[test]
    fn unknown_action_is_ignored() {
        let rules = Some(vec![rule("allow", None, None), rule("maybe", None, None)]);
        assert!(evaluate_rules_with_context(
            &rules,
            &ctx("linux", "x86_64", None)
        ));
    }

    #[test]
    fn os_name_matches_reference_platform_names() {
        for (rule_name, host_name, expected) in [
            ("windows", "windows", true),
            ("windows", "linux", false),
            ("osx", "macos", true),
            ("osx", "windows", false),
            ("linux", "linux", true),
            ("solaris", "linux", false),
        ] {
            let rules = Some(vec![rule("allow", Some(os(Some(rule_name), None)), None)]);
            assert_eq!(
                evaluate_rules_with_context(&rules, &ctx(host_name, "x86_64", None)),
                expected,
                "rule os={rule_name} host={host_name}"
            );
        }
    }

    #[test]
    fn os_arch_matches_aliases() {
        for (rule_arch, host_arch, expected) in [
            ("x86", "x86", true),
            ("x86", "x86_64", false),
            ("x86_64", "x86_64", true),
            ("arm64", "aarch64", true),
            ("aarch64", "aarch64", true),
            ("arm32", "arm", true),
            ("arm64", "x86_64", false),
        ] {
            let rules = Some(vec![rule("allow", Some(os(None, Some(rule_arch))), None)]);
            assert_eq!(
                evaluate_rules_with_context(&rules, &ctx("linux", host_arch, None)),
                expected,
                "rule arch={rule_arch} host={host_arch}"
            );
        }
    }

    #[test]
    fn os_version_regex_matches_and_invalid_regex_never_matches() {
        let matching = Some(vec![rule(
            "allow",
            Some(OsRule {
                version: Some(r"^10\.".to_string()),
                ..OsRule::default()
            }),
            None,
        )]);
        assert!(evaluate_rules_with_context(
            &matching,
            &ctx("windows", "x86_64", Some("10.0.19045"))
        ));
        assert!(!evaluate_rules_with_context(
            &matching,
            &ctx("windows", "x86_64", Some("11.0.22000"))
        ));
        // Version condition cannot be proven when the OS version is unknown.
        assert!(!evaluate_rules_with_context(
            &matching,
            &ctx("windows", "x86_64", None)
        ));

        let invalid = Some(vec![rule(
            "allow",
            Some(OsRule {
                version: Some("(".to_string()),
                ..OsRule::default()
            }),
            None,
        )]);
        assert!(!evaluate_rules_with_context(
            &invalid,
            &ctx("linux", "x86_64", Some("6.8.0"))
        ));
    }

    #[test]
    fn os_version_range_is_left_closed_right_open() {
        let range = Some(vec![rule(
            "allow",
            Some(OsRule {
                version_range: Some(OsVersionRange {
                    min: Some("10.0".to_string()),
                    max: Some("11.0".to_string()),
                }),
                ..OsRule::default()
            }),
            None,
        )]);

        for (version, expected) in [
            ("9.9.9", false),
            ("10.0", true),
            ("10.0.19045", true),
            ("10.9.9", true),
            ("11.0", false),
            ("11.0.0", false),
            ("11.1", false),
        ] {
            assert_eq!(
                evaluate_rules_with_context(&range, &ctx("windows", "x86_64", Some(version))),
                expected,
                "version {version}"
            );
        }
        assert!(!evaluate_rules_with_context(
            &range,
            &ctx("windows", "x86_64", None)
        ));
    }

    #[test]
    fn os_conditions_must_all_match() {
        let rules = Some(vec![rule(
            "allow",
            Some(OsRule {
                name: Some("windows".to_string()),
                arch: Some("x86_64".to_string()),
                version: Some(r"^10\.".to_string()),
                version_range: Some(OsVersionRange {
                    min: Some("10.0".to_string()),
                    max: Some("10.1".to_string()),
                }),
            }),
            None,
        )]);
        assert!(evaluate_rules_with_context(
            &rules,
            &ctx("windows", "x86_64", Some("10.0.19045"))
        ));
        assert!(!evaluate_rules_with_context(
            &rules,
            &ctx("windows", "x86", Some("10.0.19045"))
        ));
        assert!(!evaluate_rules_with_context(
            &rules,
            &ctx("windows", "x86_64", Some("10.2.0"))
        ));
    }

    #[test]
    fn features_match_context_and_default_to_false() {
        let mut required = HashMap::new();
        required.insert("is_demo_user".to_string(), true);
        let demo_only = Some(vec![rule("allow", None, Some(required.clone()))]);

        assert!(!evaluate_rules_with_context(
            &demo_only,
            &ctx("linux", "x86_64", None)
        ));
        assert!(!evaluate_rules_with_context(
            &demo_only,
            &ctx("linux", "x86_64", None).with_feature("is_demo_user", false)
        ));
        assert!(evaluate_rules_with_context(
            &demo_only,
            &ctx("linux", "x86_64", None).with_feature("is_demo_user", true)
        ));

        // A feature required to be `false` matches when unset as well as explicitly false.
        let mut off = HashMap::new();
        off.insert("has_custom_resolution".to_string(), false);
        let not_custom = Some(vec![rule("allow", None, Some(off))]);
        assert!(evaluate_rules_with_context(
            &not_custom,
            &ctx("linux", "x86_64", None)
        ));
        assert!(!evaluate_rules_with_context(
            &not_custom,
            &ctx("linux", "x86_64", None).with_feature("has_custom_resolution", true)
        ));

        // Multiple features are ANDed.
        required.insert("has_custom_resolution".to_string(), true);
        let both = Some(vec![rule("allow", None, Some(required))]);
        assert!(!evaluate_rules_with_context(
            &both,
            &ctx("linux", "x86_64", None).with_feature("is_demo_user", true)
        ));
        assert!(evaluate_rules_with_context(
            &both,
            &ctx("linux", "x86_64", None)
                .with_feature("is_demo_user", true)
                .with_feature("has_custom_resolution", true)
        ));
    }

    #[test]
    fn empty_features_map_is_vacuously_true() {
        let rules = Some(vec![rule("allow", None, Some(HashMap::new()))]);
        assert!(evaluate_rules_with_context(
            &rules,
            &ctx("linux", "x86_64", None)
        ));
    }

    #[test]
    fn deserializes_rules_from_version_json_shape() {
        let json = r#"[
            {
                "action": "allow",
                "os": {
                    "name": "windows",
                    "arch": "x86_64",
                    "version": "^10\\.",
                    "versionRange": { "min": "10.0", "max": "11.0" }
                },
                "features": { "is_demo_user": true }
            },
            { "action": "disallow", "os": { "name": "osx" } }
        ]"#;
        let rules: Vec<Rule> = serde_json::from_str(json).unwrap();
        assert_eq!(rules.len(), 2);
        assert_eq!(rules[0].action, "allow");
        let os_rule = rules[0].os.as_ref().unwrap();
        assert_eq!(os_rule.name.as_deref(), Some("windows"));
        assert_eq!(os_rule.arch.as_deref(), Some("x86_64"));
        assert_eq!(os_rule.version.as_deref(), Some(r"^10\."));
        assert_eq!(
            os_rule.version_range,
            Some(OsVersionRange {
                min: Some("10.0".to_string()),
                max: Some("11.0".to_string())
            })
        );
        assert_eq!(
            rules[0].features.as_ref().unwrap().get("is_demo_user"),
            Some(&true)
        );
        assert!(rules[1].os.as_ref().unwrap().version_range.is_none());
    }

    #[test]
    fn compare_versions_is_numeric_and_pads_missing_segments() {
        assert_eq!(
            compare_versions("10.0.19045", "10.0.19045"),
            Ordering::Equal
        );
        assert_eq!(compare_versions("10.0", "10.0.0"), Ordering::Equal);
        assert_eq!(
            compare_versions("10.0.19045", "10.0.999"),
            Ordering::Greater
        );
        assert_eq!(compare_versions("2.10", "2.9"), Ordering::Greater);
        assert_eq!(compare_versions("10.0", "11.0"), Ordering::Less);
    }

    #[test]
    fn extract_dotted_version_ignores_prose_and_localization() {
        assert_eq!(
            extract_dotted_version("Microsoft Windows [Version 10.0.22631.4890]"),
            Some("10.0.22631.4890".to_string())
        );
        assert_eq!(
            extract_dotted_version("Microsoft Windows [版本 10.0.19045.1]"),
            Some("10.0.19045.1".to_string())
        );
        assert_eq!(extract_dotted_version("no version here"), None);
    }
}

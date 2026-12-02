//! Repository write policy and authenticated caller scope.

use serde::{Deserialize, Serialize};
use std::fmt;

/// Repository-wide rules for staged writes.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RepoPolicy {
    pub protected_paths: Vec<String>,
    pub deny_delete_symbol_kinds: Vec<String>,
    pub deny_test_weakening: bool,
    #[serde(alias = "forbid_import")]
    pub forbid_imports: Vec<ForbidImportRule>,
    #[serde(alias = "forbid_pattern")]
    pub forbid_patterns: Vec<ForbidPatternRule>,
}

/// Prohibits dependency prefixes in matching repository-relative paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidImportRule {
    pub id: String,
    pub from: Vec<String>,
    pub to: Vec<String>,
}

/// Prohibits literal substrings in symbol bodies at matching paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ForbidPatternRule {
    pub id: String,
    pub paths: Vec<String>,
    #[serde(default)]
    pub exclude: Vec<String>,
    pub patterns: Vec<String>,
}

/// Trusted, server-supplied scope of the caller for one write request.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallerPolicyScope {
    pub agent_id: String,
    pub is_admin: bool,
    pub allow_protected: bool,
    pub allow_paths: Vec<String>,
    pub deny_paths: Vec<String>,
}

impl CallerPolicyScope {
    /// Scope for trusted embedders without an authentication layer.
    #[must_use]
    pub fn unrestricted_admin() -> Self {
        Self {
            is_admin: true,
            allow_protected: true,
            ..Self::default()
        }
    }
}

/// Machine-readable denial with a remediation hint for the caller.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyViolation {
    pub rule_id: String,
    pub code: String,
    pub path: String,
    pub symbol_id: Option<String>,
    pub reason: String,
    pub fix_hint: String,
}

impl fmt::Display for PolicyViolation {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "policy_denied [{}] {}: {}. {}",
            self.rule_id, self.path, self.reason, self.fix_hint
        )
    }
}

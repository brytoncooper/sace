//! MCP tool profiles (issue #72): shrink the `tools/list` payload every MCP client pays for
//! (as cached context tokens) once per session.
//!
//! [`ToolProfile::Sgp`] (the default) advertises only the `sgp` pipeline tool;
//! [`ToolProfile::Full`] every tool; [`ToolProfile::Core`] only the daily coding loop
//! ([`CORE_PROFILE_TOOLS`]); [`ToolProfile::Graph`] only tools for graph-native coding
//! ([`GRAPH_PROFILE_TOOLS`]). `full`, `core` and `graph` filter `tools/list` only: hidden tools
//! stay callable by name. Under `sgp`, external MCP boundaries (the `sace-mcp` binary and
//! `sace-server`'s `/v1/repos/{repo}/mcp`) also refuse every `tools/call` but `sgp`; explicit
//! `full` / `core` / `graph` remain the escape hatch for diagnostics, load tests and benchmarks.
//! Every role / tx-ownership check is unchanged.

use serde_json::Value;
use std::fmt;
use std::str::FromStr;

/// Environment variable naming the default profile (`sgp`, `full`, `core` or `graph`) when no
/// `--tool-profile` flag (or `?profile=` query parameter) is given.
pub const TOOL_PROFILE_ENV: &str = "SACE_TOOL_PROFILE";

/// Daily coding-loop tools advertised by [`ToolProfile::Core`]: navigate and read, stage edits in
/// one transaction, validate, test, commit and export PRs. Admin and rare operations (branches,
/// merges, direct Git import / export, GC, container moves) are left out.
pub const CORE_PROFILE_TOOLS: &[&str] = &[
    "list_containers",
    "search_symbols",
    "grep_graph",
    "read_container",
    "read_symbol",
    "read_symbols",
    "callers",
    "begin_tx",
    "stage_batch",
    "apply_edits",
    "write_file",
    "replace_in_symbol",
    "rename_symbol",
    "preview_tx",
    "diff_tx",
    "diff_refs",
    "commit",
    "rebase_tx",
    "abort",
    "run_tests",
    "export_pr",
];

/// Symbol-graph tools advertised by [`ToolProfile::Graph`], including editing and testing.
pub const GRAPH_PROFILE_TOOLS: &[&str] = &[
    "search_symbols",
    "grep_graph",
    "callers",
    "read_symbol",
    "read_symbols",
    "read_neighborhood",
    "diff_refs",
    "run_tests",
    "begin_tx",
    "commit",
    "abort",
];

/// Which tools `tools/list` advertises.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ToolProfile {
    /// Every standalone tool.
    Full,
    /// [`CORE_PROFILE_TOOLS`] only.
    Core,
    /// [`GRAPH_PROFILE_TOOLS`] only (graph-native coding).
    Graph,
    /// The Symbol Graph Protocol pipeline only (the default): external boundaries refuse every
    /// other `tools/call`.
    #[default]
    Sgp,
}

impl ToolProfile {
    /// Every profile, in declaration order.
    pub const ALL: [Self; 4] = [Self::Full, Self::Core, Self::Graph, Self::Sgp];

    /// Stable lowercase name (`full`, `core`, `graph`, `sgp`), the inverse of [`FromStr`].
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::Core => "core",
            Self::Graph => "graph",
            Self::Sgp => "sgp",
        }
    }

    /// The tool allowlist of this profile, `None` meaning every tool.
    #[must_use]
    pub const fn allowlist(self) -> Option<&'static [&'static str]> {
        match self {
            Self::Full => None,
            Self::Core => Some(CORE_PROFILE_TOOLS),
            Self::Graph => Some(GRAPH_PROFILE_TOOLS),
            Self::Sgp => Some(&["sgp"]),
        }
    }

    /// Whether `tool` is advertised under this profile.
    #[must_use]
    pub fn allows(self, tool: &str) -> bool {
        self.allowlist().is_none_or(|list| list.contains(&tool))
    }

    /// The effective profile: `explicit` (a `--tool-profile` flag or `?profile=` query
    /// parameter) wins, else a non-blank `env` value ([`TOOL_PROFILE_ENV`]), else
    /// [`ToolProfile::Sgp`].
    ///
    /// # Errors
    ///
    /// [`ParseToolProfileError`] when the chosen value is not `full`, `core`, `graph` or `sgp`
    /// (fail loudly rather than silently advertising a different tool set).
    pub fn resolve(
        explicit: Option<&str>,
        env: Option<&str>,
    ) -> Result<Self, ParseToolProfileError> {
        match (explicit, env) {
            (Some(value), _) => value.parse(),
            (None, Some(value)) if !value.trim().is_empty() => value.parse(),
            _ => Ok(Self::default()),
        }
    }
}

impl fmt::Display for ToolProfile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An unrecognised tool-profile name (expected `full`, `core`, `graph` or `sgp`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseToolProfileError(pub String);

impl fmt::Display for ParseToolProfileError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "unknown tool profile `{}` (expected one of: full, core, graph, sgp)",
            self.0
        )
    }
}

impl std::error::Error for ParseToolProfileError {}

impl FromStr for ToolProfile {
    type Err = ParseToolProfileError;

    /// Case-insensitive, surrounding whitespace ignored.
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let name = s.trim();
        Self::ALL
            .into_iter()
            .find(|p| p.as_str().eq_ignore_ascii_case(name))
            .ok_or_else(|| ParseToolProfileError(name.to_string()))
    }
}

/// Keep the `tools/list` entries `profile` advertises, in their original order. Entries without a
/// string `name` survive only under [`ToolProfile::Full`] (which returns `tools` unchanged).
#[must_use]
pub fn filter_tools(tools: Vec<Value>, profile: ToolProfile) -> Vec<Value> {
    if profile.allowlist().is_none() {
        return tools;
    }
    tools
        .into_iter()
        .filter(|tool| {
            tool.get("name")
                .and_then(Value::as_str)
                .is_some_and(|name| profile.allows(name))
        })
        .collect()
}

impl crate::McpServer {
    /// [`Self::tool_schemas`] narrowed to `profile` (the identity for [`ToolProfile::Full`]).
    #[must_use]
    pub fn tool_schemas_for(profile: ToolProfile) -> Value {
        if profile == ToolProfile::Sgp {
            return serde_json::json!([crate::sgp_tool_schema()]);
        }
        match Self::tool_schemas() {
            Value::Array(tools) => Value::Array(filter_tools(tools, profile)),
            other => other,
        }
    }

    /// Advertise only `profile`'s tools in `tools/list` (default [`ToolProfile::Sgp`]). Changes
    /// which tools `tools/call` accepts only with [`Self::with_enforce_tool_profile`].
    #[must_use]
    pub fn with_tool_profile(mut self, profile: ToolProfile) -> Self {
        self.tool_profile = profile;
        self
    }

    /// The profile `tools/list` advertises.
    #[must_use]
    pub fn tool_profile(&self) -> ToolProfile {
        self.tool_profile
    }

    /// This server's MCP `tools/list` result: `{"tools": [...]}` under [`Self::tool_profile`].
    #[must_use]
    pub fn tools_list(&self) -> Value {
        serde_json::json!({ "tools": Self::tool_schemas_for(self.tool_profile) })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CORE_PROFILE_TOOLS, GRAPH_PROFILE_TOOLS, ParseToolProfileError, ToolProfile, filter_tools,
    };
    use crate::McpServer;
    use serde_json::{Value, json};
    use std::hash::{DefaultHasher, Hash, Hasher};

    fn names(tools: &Value) -> Vec<String> {
        tools
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|t| t.get("name").and_then(Value::as_str).map(str::to_string))
            .collect()
    }

    /// Remove every string-valued `description` (prose only), leaving names, types, `required`,
    /// `enum`, `items` and nesting: equal stripped forms = identical call contracts.
    fn strip_prose(value: &mut Value) {
        match value {
            Value::Object(map) => {
                if map.get("description").is_some_and(Value::is_string) {
                    map.remove("description");
                }
                map.values_mut().for_each(strip_prose);
            }
            Value::Array(list) => list.iter_mut().for_each(strip_prose),
            _ => {}
        }
    }

    #[test]
    fn profile_names_round_trip() {
        for p in ToolProfile::ALL {
            assert_eq!(p.as_str().parse::<ToolProfile>(), Ok(p));
            assert_eq!(p.to_string(), p.as_str());
        }
        assert_eq!(" CORE ".parse::<ToolProfile>(), Ok(ToolProfile::Core));
        assert_eq!(
            "tiny".parse::<ToolProfile>(),
            Err(ParseToolProfileError("tiny".into()))
        );
        assert_eq!(ToolProfile::default(), ToolProfile::Sgp);
    }

    #[test]
    fn resolve_prefers_explicit_then_env_then_sgp_and_rejects_typos() {
        assert_eq!(ToolProfile::resolve(None, None), Ok(ToolProfile::Sgp));
        assert_eq!(ToolProfile::resolve(None, Some("  ")), Ok(ToolProfile::Sgp));
        assert_eq!(
            ToolProfile::resolve(None, Some("core")),
            Ok(ToolProfile::Core)
        );
        assert_eq!(
            ToolProfile::resolve(None, Some("full")),
            Ok(ToolProfile::Full)
        );
        assert_eq!(
            ToolProfile::resolve(Some("full"), Some("core")),
            Ok(ToolProfile::Full)
        );
        assert_eq!(
            ToolProfile::resolve(Some("graph"), None),
            Ok(ToolProfile::Graph)
        );
        assert!(ToolProfile::resolve(Some(""), None).is_err());
        assert!(ToolProfile::resolve(Some("cor"), Some("core")).is_err());
        assert!(ToolProfile::resolve(None, Some("lean")).is_err());
    }

    #[test]
    fn allowlists_name_real_tools_and_filtering_keeps_order() {
        let all = McpServer::tool_schemas();
        let all_names = names(&all);
        for tool in CORE_PROFILE_TOOLS.iter().chain(GRAPH_PROFILE_TOOLS) {
            assert!(
                all_names.iter().any(|n| n == tool),
                "unknown tool in allowlist: {tool}"
            );
        }
        assert_eq!(CORE_PROFILE_TOOLS.len(), 21);
        assert!(CORE_PROFILE_TOOLS.contains(&"export_pr"));
        assert_eq!(McpServer::tool_schemas_for(ToolProfile::Full), all);
        for profile in [ToolProfile::Core, ToolProfile::Graph] {
            let listed = names(&McpServer::tool_schemas_for(profile));
            let expected: Vec<String> = all_names
                .iter()
                .filter(|n| profile.allows(n))
                .cloned()
                .collect();
            assert_eq!(listed, expected, "{profile}");
            assert_eq!(listed.len(), profile.allowlist().map_or(0, <[&str]>::len));
        }
        // Nameless entries only survive the identity profile.
        let odd = vec![
            json!({ "description": "no name" }),
            json!({ "name": "commit" }),
        ];
        assert_eq!(filter_tools(odd.clone(), ToolProfile::Full), odd);
        assert_eq!(
            filter_tools(odd, ToolProfile::Core),
            vec![json!({ "name": "commit" })]
        );
    }

    #[test]
    fn server_tools_list_follows_its_profile() {
        let full = McpServer::new(2, 10).with_tool_profile(ToolProfile::Full);
        assert_eq!(full.tool_profile(), ToolProfile::Full);
        assert_eq!(
            full.tools_list(),
            json!({ "tools": McpServer::tool_schemas() })
        );
        let default = McpServer::new(2, 10);
        assert_eq!(default.tool_profile(), ToolProfile::Sgp);
        assert_eq!(
            names(&default.tools_list()["tools"]),
            vec!["sgp".to_string()]
        );
        let core = McpServer::new(2, 10).with_tool_profile(ToolProfile::Core);
        assert_eq!(core.tool_profile(), ToolProfile::Core);
        let listed = names(&core.tools_list()["tools"]);
        assert_eq!(listed.len(), CORE_PROFILE_TOOLS.len());
        assert!(
            !listed
                .iter()
                .any(|n| n == "gc_sweep" || n == "merge_branches")
        );
    }

    /// Compact-JSON bytes of the `{"tools": [...]}` `tools/list` result before #72 (43 tools).
    const BASELINE_FULL_BYTES: usize = 31_440;
    /// Same, `core` allowlist over the pre-#72 schemas (17 tools).
    const BASELINE_CORE_BYTES: usize = 14_403;

    /// Hard per-profile byte budgets of the `{"tools": [...]}` result (#72). Raising one is a
    /// deliberate, reviewed decision: every byte is paid by every MCP session.
    /// Wave 1 adds `apply_edits`, `read_neighborhood`, `diff_refs` and `export_pr`; #160 adds
    /// `install_packages` (`full` only, ~820 bytes); #240 adds `write_file` (core + full, ~390
    /// bytes).
    fn byte_budget(profile: ToolProfile) -> usize {
        match profile {
            ToolProfile::Full => 28_700,
            ToolProfile::Core => 13_400,
            ToolProfile::Graph => 7_700,
            ToolProfile::Sgp => 2_000,
        }
    }

    #[test]
    fn tools_list_stays_under_byte_budgets() {
        for profile in ToolProfile::ALL {
            let list = json!({ "tools": McpServer::tool_schemas_for(profile) });
            let bytes = list.to_string().len();
            let mut stripped = list.clone();
            strip_prose(&mut stripped);
            let stripped = stripped.to_string();
            let mut hasher = DefaultHasher::new();
            stripped.hash(&mut hasher);
            // Token counts are an estimate (~4 bytes / token), not a tokenizer measurement.
            println!(
                "tools/list[{profile}]: {} tools, {bytes} bytes (~{} tokens), {} bytes / ~{} tokens \
                 below the pre-#72 full list ({BASELINE_FULL_BYTES} bytes); structure {} bytes, \
                 hash {:016x}",
                names(&list["tools"]).len(),
                bytes / 4,
                BASELINE_FULL_BYTES.saturating_sub(bytes),
                BASELINE_FULL_BYTES.saturating_sub(bytes) / 4,
                stripped.len(),
                hasher.finish()
            );
            let budget = byte_budget(profile);
            assert!(
                bytes < budget,
                "tools/list[{profile}] is {bytes} bytes, budget {budget}: tighten descriptions \
                 or raise the budget deliberately"
            );
        }
        let core = json!({ "tools": McpServer::tool_schemas_for(ToolProfile::Core) });
        let core_bytes = core.to_string().len();
        println!(
            "tools/list[core]: {core_bytes} bytes vs {BASELINE_CORE_BYTES} for the core profile \
             before #72 (-{} bytes, ~-{} tokens)",
            BASELINE_CORE_BYTES.saturating_sub(core_bytes),
            BASELINE_CORE_BYTES.saturating_sub(core_bytes) / 4
        );
        assert!(core_bytes < BASELINE_CORE_BYTES);
        assert!(byte_budget(ToolProfile::Core) < BASELINE_CORE_BYTES);
        assert!(byte_budget(ToolProfile::Full) < BASELINE_FULL_BYTES);
    }
}

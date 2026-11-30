//! External dependency symbols over MCP: `search_symbols(include_deps: true)` and
//! `read_dependency` (also `read_symbol` with a `dep:` id), served from the read-only,
//! lockfile-keyed `sace_store_sqlite::dep_index` cache next to (never inside) the repo store.
//!
//! Dependency hits are tagged `"source": "dependency"`, `"package"` and `"read_only": true`.
//! With `include_deps` absent or `false`, `search_symbols` results are unchanged. No write tool
//! accepts a `dep:` id, and `commit`, `export_git`, `gc_sweep` and snapshots never see the
//! dependency cache.

use crate::{McpServer, str_param, usize_param};
use sace_engine::ObjectStore;
use sace_store_sqlite::dep_index::{
    DepFilter, DepHit, DepIndex, DepLimits, DepSearchMode, DepSymbol, is_dep_symbol_id,
    lockfile_key,
};
use serde_json::{Value, json};
use std::path::PathBuf;

/// Per-server dependency-index state: the cache directory and the last opened index (reused
/// while the lockfile key is unchanged).
#[derive(Debug, Default)]
pub(crate) struct DepState {
    cache_dir: Option<PathBuf>,
    open: Option<DepIndex>,
}

/// Write tools refuse `dep:` symbol ids: dependency symbols are read-only.
pub(crate) fn is_dep_write(tool: &str, params: &Value) -> bool {
    matches!(
        tool,
        "write_symbol" | "replace_in_symbol" | "rename_symbol" | "move_symbol" | "delete_symbol"
    ) && str_param(params, "symbol_id").is_some_and(is_dep_symbol_id)
}

/// Whether a `read_symbol` call targets a dependency symbol (`dep:` id).
pub(crate) fn is_dep_read(params: &Value) -> bool {
    str_param(params, "symbol_id").is_some_and(is_dep_symbol_id)
}

/// Error of a write tool called on a dependency symbol.
pub(crate) fn read_only_error(params: &Value) -> String {
    format!(
        "dependency symbol `{}` is read-only (external dependencies are indexed from vendor/ / \
         node_modules/ / .venv/ and can never be staged or committed)",
        str_param(params, "symbol_id").unwrap_or_default()
    )
}

/// `search_symbols` hit of one dependency symbol.
fn dep_hit(hit: &DepHit) -> Value {
    let s = &hit.symbol;
    let mut v = json!({
        "symbol_id": s.symbol_id,
        "name": s.display_name,
        "namespace": s.namespace,
        "kind": s.kind,
        "container_id": Value::Null,
        "path": s.path,
        "member_index": Value::Null,
        "source_line": Value::Null,
        "doc": s.doc,
        "contract": s.contract,
        "language": s.language,
        "source": "dependency",
        "package": s.package,
        "read_only": true,
    });
    if let (Some(score), Value::Object(o)) = (hit.score, &mut v) {
        o.insert("score".into(), json!(score));
    }
    v
}

/// Full `read_dependency` payload of one symbol.
fn dep_symbol_json(s: &DepSymbol) -> Value {
    json!({
        "symbol_id": s.symbol_id,
        "display_name": s.display_name,
        "namespace": s.namespace,
        "kind": s.kind,
        "language": s.language,
        "package": s.package,
        "path": s.path,
        "contract": s.contract,
        "doc": s.doc,
        "body": s.body,
    })
}

/// Add `include_deps` to `search_symbols`, a `dep:` note to `read_symbol`, and the
/// `read_dependency` tool to the `tools/list` schemas.
pub(crate) fn extend_tool_schemas(tools: &mut Value) {
    let Value::Array(all) = tools else {
        return;
    };
    for tool in all.iter_mut() {
        let name = tool
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string();
        if name == "search_symbols"
            && let Some(props) = tool
                .pointer_mut("/inputSchema/properties")
                .and_then(Value::as_object_mut)
        {
            props.insert(
                "include_deps".into(),
                json!({
                    "type": "boolean",
                    "description": "Also search the read-only, lockfile-keyed external dependency \
                        index (vendor/, node_modules/*.d.ts, .venv/) after the repo hits; \
                        dependency hits carry source=dependency, package and read_only=true \
                        (default false: results unchanged)",
                }),
            );
        } else if name == "read_symbol"
            && let Some(Value::String(desc)) = tool.get_mut("description")
        {
            desc.push_str(
                ". A `dep:` symbol_id (from search_symbols include_deps) reads the read-only \
                 dependency symbol instead (same as read_dependency)",
            );
        }
    }
    all.push(json!({
        "name": "read_dependency",
        "description": "Read one external dependency symbol (a `dep:` id from search_symbols \
            include_deps=true): exact signature (contract), doc and body from the read-only, \
            lockfile-keyed dependency index; never stageable or committable",
        "inputSchema": {
            "type": "object",
            "required": ["symbol_id"],
            "properties": { "symbol_id": { "type": "string" } }
        }
    }));
}

impl McpServer {
    /// Directory of the lockfile-keyed dependency caches (default: `$TMPDIR/sace-deps`). Never
    /// point it inside the repo tree.
    pub fn with_dep_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.deps.cache_dir = Some(dir.into());
        self.deps.open = None;
        self
    }

    /// The effective dependency cache directory.
    pub fn dep_cache_dir(&self) -> PathBuf {
        self.deps
            .cache_dir
            .clone()
            .unwrap_or_else(|| std::env::temp_dir().join("sace-deps"))
    }

    /// The dependency index of the repo root's CURRENT lockfiles: the open handle while the key
    /// is unchanged, else a cache-hit open or a fresh build. `Ok((None, _))` when the server
    /// has no repo root or the repo has no lockfile; the flag reports "no re-indexing".
    pub(crate) fn dep_index(
        &mut self,
        store: &dyn ObjectStore,
    ) -> Result<(Option<&DepIndex>, bool), String> {
        let Some(root) = self.repo_root.clone() else {
            return Ok((None, false));
        };
        let Some(key) = lockfile_key(&root).map_err(|e| e.to_string())? else {
            self.deps.open = None;
            return Ok((None, false));
        };
        if self.deps.open.as_ref().is_some_and(|idx| idx.key() == &key) {
            return Ok((self.deps.open.as_ref(), true));
        }
        let seq = Self::resolve_commit(store, "main").map_or(0, |c| c.seq);
        let cache_dir = self.dep_cache_dir();
        let idx = DepIndex::open_or_build_keyed(&root, &cache_dir, key, &DepLimits::default(), seq)
            .map_err(|e| e.to_string())?;
        let hit = idx.cache_hit();
        self.deps.open = Some(idx);
        Ok((self.deps.open.as_ref(), hit))
    }

    /// `search_symbols` post-step: with `include_deps: true`, append the dependency hits (same
    /// query, mode, limit and filters) after the repo hits and add a `deps` summary. Otherwise
    /// `result` is returned untouched.
    pub(crate) fn attach_dep_hits(
        &mut self,
        store: &dyn ObjectStore,
        params: &Value,
        mut result: Value,
    ) -> Result<Value, String> {
        if !params
            .get("include_deps")
            .and_then(Value::as_bool)
            .unwrap_or(false)
        {
            return Ok(result);
        }
        let query = str_param(params, "query").unwrap_or_default();
        let mode_name = str_param(params, "mode").unwrap_or("exact");
        let mode = match mode_name {
            "semantic" => DepSearchMode::Semantic,
            "hybrid" => DepSearchMode::Hybrid,
            _ => DepSearchMode::Exact,
        };
        let default_limit = if mode == DepSearchMode::Exact {
            200
        } else {
            20
        };
        let filter = DepFilter {
            path_prefix: str_param(params, "path_prefix").map(ToString::to_string),
            kind: str_param(params, "kind").map(ToString::to_string),
            limit: usize_param(
                params
                    .get("limit")
                    .and_then(Value::as_u64)
                    .unwrap_or(default_limit),
            ),
        };
        let (idx, cache_hit) = self.dep_index(store)?;
        let summary = match idx {
            None => json!({
                "available": false,
                "reason": "no repo root or no known lockfile (composer.lock, package-lock.json, \
                    pnpm-lock.yaml, yarn.lock, Cargo.lock, poetry.lock, uv.lock, requirements.txt)",
                "match_count": 0,
            }),
            Some(idx) => {
                let hits = idx
                    .search(query, mode, &filter)
                    .map_err(|e| e.to_string())?;
                let summary = json!({
                    "available": true,
                    "read_only": true,
                    "lockfile_hash": idx.key().hash,
                    "lockfiles": idx.key().lockfiles,
                    "db_path": idx.path().to_string_lossy(),
                    "cache_hit": cache_hit,
                    "symbol_count": idx.symbol_count().map_err(|e| e.to_string())?,
                    "match_count": hits.len(),
                });
                if let Some(Value::Array(matches)) = result.get_mut("matches") {
                    matches.extend(hits.iter().map(dep_hit));
                }
                summary
            }
        };
        if let Value::Object(o) = &mut result {
            o.insert("deps".into(), summary);
        }
        Ok(result)
    }

    /// `read_dependency` (and `read_symbol` with a `dep:` id): the exact signature, doc and body
    /// of one dependency symbol.
    pub(crate) fn read_dependency(
        &mut self,
        store: &dyn ObjectStore,
        params: &Value,
    ) -> Result<Value, String> {
        let sid = str_param(params, "symbol_id").ok_or("symbol_id is required")?;
        if !is_dep_symbol_id(sid) {
            return Err(format!(
                "`{sid}` is not a dependency symbol id (expected the `dep:` prefix returned by \
                 search_symbols include_deps=true); use read_symbol for repo symbols"
            ));
        }
        let (idx, cache_hit) = self.dep_index(store)?;
        let idx = idx.ok_or("no dependency index: no repo root or no known lockfile")?;
        let sym = idx
            .get(sid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("dependency symbol not found: {sid}"))?;
        Ok(json!({
            "symbol": dep_symbol_json(&sym),
            "path": sym.path,
            "package": sym.package,
            "source": "dependency",
            "read_only": true,
            "lockfile_hash": idx.key().hash,
            "cache_hit": cache_hit,
        }))
    }
}

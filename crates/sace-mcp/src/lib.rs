//! Full MCP JSON-RPC 2.0 server & tool dispatcher for SACE v3 (§4).
//!
//! Exposes the language-agnostic symbol DAG over standard MCP (`initialize`, `tools/list`,
//! `tools/call`) with automatic piggybacked stale-contract warnings on EVERY call.

pub mod branches;
pub mod graph_audit;
mod move_containers;
mod read_symbols;
pub mod runtime_trace;
pub mod stage_batch;
pub mod test_runner;
pub mod tx_diff;
pub mod tx_preview;

use sace_engine::search::{SearchFilter, reciprocal_rank_fusion};
use sace_engine::{
    CommitEngine, CommitError, LanguageAdapter, MergeEngine, MergeOutcome, ObjectStore, TxHandle,
    WarningCursor, WarningDelivery,
};
use sace_model::{Container, ContainerId, Contract, Diagnostic, EdgeKind, SymbolId, SymbolVersion};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use test_runner::{Materialization, ProjectionMode};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRequest {
    pub session_id: String,
    pub tool: String,
    pub params: Value,
}

fn warning_delivery_is_empty(w: &WarningDelivery) -> bool {
    w.shown.is_empty() && w.overflow_count == 0
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolResponse {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "warning_delivery_is_empty")]
    pub warnings: WarningDelivery,
    pub result: Value,
}

/// Stateful MCP server bridging agents to any `ObjectStore` (`SqliteStore` in prod, `MemoryStore`
/// in DST), any `LanguageAdapter` (`StdioAdapter` with `tsgo`, Go, Python, etc.), `CommitEngine`,
/// `MergeEngine`, and bounded per-session [`WarningCursor`]s.
#[derive(Debug)]
pub struct McpServer {
    commit_engine: CommitEngine,
    sessions: BTreeMap<String, WarningCursor>,
    max_warnings: usize,
    max_sessions: usize,
    /// Source repository on disk: scaffolding (manifests, configs, `node_modules`, ...) for
    /// `run_tests` scratch workspaces. Never mutated.
    repo_root: Option<PathBuf>,
    /// Commit author forced by the operator (`--agent-id` / `SACE_AGENT_ID`): wins over
    /// everything except a per-tx `begin_tx(agent_id)`.
    forced_agent: Option<String>,
    /// Per-session MCP `initialize` `clientInfo.name` (default author of that session's commits).
    client_agents: BTreeMap<String, String>,
    /// Source of `Commit::timestamp_ms` ([`SystemClock`] unless a test injects one).
    clock: ClockHandle,
    /// Read-only, lockfile-keyed external dependency index (`include_deps`, `read_dependency`):
    /// private by default, or one cache shared by many servers ([`Self::with_shared_dep_cache`]).
    deps: SharedDepCache,
    /// Soft tx-size advisory threshold (`--tx-warn-threshold`, `0` = off): staging calls on a tx
    /// holding at least this many staged items attach a non-blocking `result.warnings` advisory.
    tx_warn_threshold: usize,
    /// Export receipts (#56) of the last `export_git` / `slice_pr` export whose store refused to
    /// record them (the server's read-only pooled export path): the host drains them with
    /// [`Self::take_pending_export_receipts`] and records them on its writer.
    pending_export_receipts: Vec<ExportReceipt>,
}

/// One export receipt (#56): `(symbol_id, version_hash, provenance)`.
pub type ExportReceipt = (
    SymbolId,
    sace_model::VersionHash,
    sace_engine::ExportProvenance,
);

/// Record `receipts` on `store`; when the store refuses (read-only view), keep them in `pending`
/// (replacing older ones, so it never grows past one export) for the host to record. Returns
/// the `export_receipts` summary of the tool result.
fn record_export_receipts(
    store: &mut dyn ObjectStore,
    pending: &mut Vec<ExportReceipt>,
    receipts: Vec<ExportReceipt>,
) -> Value {
    let n = receipts.len();
    if n == 0 {
        return json!({ "recorded": 0 });
    }
    match store.record_export_provenance(&receipts) {
        Ok(()) => json!({ "recorded": n }),
        Err(e) => {
            *pending = receipts;
            json!({ "recorded": 0, "deferred": n, "store": e.to_string() })
        }
    }
}

/// `(container path, Some((member_index, approximate source_line)))` of one hit.
type HitLocation = (String, Option<(usize, usize)>);

/// Serialize a tool result; a failure becomes a tool error instead of aborting the server.
fn to_json<T: Serialize>(value: T) -> Result<Value, String> {
    serde_json::to_value(value).map_err(|e| format!("response serialization failed: {e}"))
}

/// Saturating `u64` (JSON integer) to `usize` conversion for caller-supplied limits.
fn usize_param(n: u64) -> usize {
    usize::try_from(n).unwrap_or(usize::MAX)
}

fn str_param<'a>(params: &'a Value, key: &str) -> Option<&'a str> {
    params.get(key).and_then(Value::as_str)
}

fn tx_param(params: &Value) -> u64 {
    params.get("tx_id").and_then(Value::as_u64).unwrap_or(0)
}

/// An optional array-of-strings parameter (`Err` when present but not an array of strings).
fn string_list(params: &Value, key: &str) -> Result<Option<Vec<String>>, String> {
    match params.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(items)) => items
            .iter()
            .map(|v| {
                v.as_str()
                    .map(ToString::to_string)
                    .ok_or_else(|| format!("`{key}` must be an array of strings"))
            })
            .collect::<Result<Vec<_>, _>>()
            .map(Some),
        Some(_) => Err(format!("`{key}` must be an array of strings")),
    }
}

/// `[A-Za-z0-9_]` slug of `text` (everything else becomes `_`).
fn slug(text: &str) -> String {
    text.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect()
}

impl McpServer {
    pub fn new(max_retries: u32, max_warnings: usize) -> Self {
        Self::with_limits(max_retries, max_warnings, 256, 512)
    }

    pub fn with_limits(
        max_retries: u32,
        max_warnings: usize,
        max_sessions: usize,
        max_staged_per_tx: usize,
    ) -> Self {
        Self {
            commit_engine: CommitEngine::with_limits(max_retries, max_staged_per_tx)
                // Pin keys must be unique across sace-mcp processes sharing one SQLite DB.
                .with_pin_namespace(std::process::id().to_string())
                .with_unresolved_ratchet(graph_audit::ratchet_from_env()),
            sessions: BTreeMap::new(),
            max_warnings,
            max_sessions: max_sessions.max(1),
            repo_root: None,
            forced_agent: None,
            client_agents: BTreeMap::new(),
            clock: ClockHandle(std::sync::Arc::new(SystemClock)),
            deps: SharedDepCache::new(),
            tx_warn_threshold: stage_batch::DEFAULT_TX_WARN_THRESHOLD,
            pending_export_receipts: Vec::new(),
        }
    }

    /// Drain the export receipts (#56) the last export could not record on its (read-only)
    /// store; the host records them on its writer with `ObjectStore::record_export_provenance`.
    pub fn take_pending_export_receipts(&mut self) -> Vec<ExportReceipt> {
        std::mem::take(&mut self.pending_export_receipts)
    }

    /// Inject the clock stamping `Commit::timestamp_ms` (e.g. a deterministic `SimClock`).
    #[must_use]
    pub fn with_clock(mut self, clock: std::sync::Arc<dyn sace_engine::Clock>) -> Self {
        self.clock = ClockHandle(clock);
        self
    }

    /// Force the commit author of every session (`--agent-id` / `SACE_AGENT_ID`). A per-tx
    /// `begin_tx(agent_id)` still overrides it for that tx.
    pub fn with_agent_id(mut self, agent_id: impl Into<String>) -> Self {
        let id = agent_id.into();
        self.forced_agent = (!id.trim().is_empty()).then_some(id);
        self
    }

    /// Commit author for `session_id`: forced agent id > the session's MCP `clientInfo.name` >
    /// the session id itself. Independent of the warning-cursor session key.
    pub fn author_for(&self, session_id: &str) -> String {
        self.forced_agent
            .clone()
            .or_else(|| self.client_agents.get(session_id).cloned())
            .unwrap_or_else(|| session_id.to_string())
    }

    /// Source repo root used as `run_tests` scaffolding (the `sace-mcp` binary passes
    /// `--repo-root`, or `--import`).
    pub fn with_repo_root(mut self, repo_root: impl Into<PathBuf>) -> Self {
        self.repo_root = Some(repo_root.into());
        self
    }

    pub fn repo_root(&self) -> Option<&Path> {
        self.repo_root.as_deref()
    }

    /// Read-only view of the commit engine (open txs' base snapshot + staged overlay), e.g. for
    /// `sace-server`'s VM delta bundles of an open MCP transaction.
    pub fn commit_engine(&self) -> &CommitEngine {
        &self.commit_engine
    }

    /// Deterministic fallback container id for a new path (`ctr_<path slug>`), used only when
    /// the adapter cannot import a scratch file (see [`Self::importer_ids`]).
    fn default_container_id(path: &str) -> String {
        format!("ctr_{}", slug(path))
    }

    /// The ids the adapter's OWN importer assigns to a file at `path` (and to the single
    /// declaration `body` in it): `body` (or an empty file) is written to `path` in a scratch dir
    /// and imported with `import_files`. Authored containers / symbols therefore get exactly the
    /// ids a later re-import (`sync_from_git` of the exported file) produces, so untouched
    /// callers keep resolving. `None` when the adapter cannot import (callers fall back).
    fn importer_ids(
        adapter: &dyn LanguageAdapter,
        path: &str,
        body: Option<(&str, &str, &str)>,
    ) -> Option<(String, Option<SymbolId>)> {
        sace_engine::validate_container_path(path).ok()?;
        let scratch = test_runner::ScratchDir::create().ok()?;
        let file = scratch.path().join(path);
        fs::create_dir_all(file.parent()?).ok()?;
        fs::write(&file, body.map_or("", |(text, _, _)| text)).ok()?;
        let snap = adapter
            .import_files(&scratch.path().to_string_lossy(), &[path.to_string()])
            .ok()?;
        let cid = snap
            .containers
            .values()
            .find(|c| c.path_meta == path)?
            .container_id
            .clone();
        let sid = body.and_then(|(_, name, namespace)| {
            let live: Vec<&SymbolVersion> = snap
                .live_symbols()
                .map(|(_, sv)| sv)
                .filter(|sv| sv.container_id == cid)
                .collect();
            live.iter()
                .find(|sv| sv.display_name == name && sv.namespace == namespace)
                .or_else(|| live.iter().find(|sv| sv.display_name == name))
                .or_else(|| if live.len() == 1 { live.first() } else { None })
                .map(|sv| sv.symbol_id.clone())
        });
        Some((cid, sid))
    }

    /// Container `cid` at `tx.base + staged` (`None` when absent or deleted in the tx).
    fn staged_container(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        cid: &str,
    ) -> Result<Option<Container>, String> {
        if tx.deleted_containers.contains(cid) {
            return Ok(None);
        }
        if let Some(c) = tx.container_writes.get(cid) {
            return Ok(Some(c.clone()));
        }
        let mut ids = BTreeSet::new();
        ids.insert(cid.to_string());
        Ok(store
            .get_containers_in_snapshot(&tx.base_snapshot_id, &ids)
            .map_err(|e| e.to_string())?
            .remove(cid))
    }

    /// Resolve a `container_id` (or `path`) parameter to a container id at `tx.base + staged`.
    fn resolve_container_param(
        store: &dyn ObjectStore,
        tx: &TxHandle,
        params: &Value,
    ) -> Result<String, String> {
        if let Some(cid) = str_param(params, "container_id") {
            return Ok(cid.to_string());
        }
        let Some(path) = str_param(params, "path") else {
            return Err("container_id (or path) is required".into());
        };
        let path = path.trim_start_matches("./");
        if let Some(c) = tx.container_writes.values().find(|c| c.path_meta == path) {
            return Ok(c.container_id.clone());
        }
        store
            .find_container_by_path_in_snapshot(&tx.base_snapshot_id, path)
            .map_err(|e| e.to_string())?
            .filter(|cid| !tx.deleted_containers.contains(cid))
            .ok_or_else(|| format!("no container owns path `{path}`"))
    }

    /// Plan the workspace of a staged `run_tests`: every container (`full`), or ONLY the
    /// containers changed since the imported root + the tx's touched containers + their
    /// callers, from an `O(k)` closure overlay (`delta`).
    fn plan_staged_run(
        &self,
        store: &dyn ObjectStore,
        tx_id: u64,
        mode: ProjectionMode,
    ) -> Result<Materialization, String> {
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let delta =
            test_runner::use_delta(store, &tx.base_snapshot_id, mode, self.repo_root.is_some())?;
        if delta && let Some(disk) = test_runner::root_snapshot_of(store, &tx.base_commit) {
            let mut extra = self
                .commit_engine
                .tx_touched_containers(store, tx_id)
                .map_err(|e| e.to_string())?;
            let mut callers: BTreeSet<SymbolId> = BTreeSet::new();
            for sid in tx.writes.keys() {
                callers.extend(
                    store
                        .reverse_callers_in_snapshot(&tx.base_snapshot_id, sid)
                        .map_err(|e| e.to_string())?,
                );
            }
            for sv in store
                .get_symbols_in_snapshot(&tx.base_snapshot_id, &callers)
                .map_err(|e| e.to_string())?
                .values()
            {
                extra.insert(sv.container_id.clone());
            }
            let engine = &self.commit_engine;
            if let Some(plan) =
                test_runner::plan_delta(store, &disk, &tx.base_snapshot_id, extra, &|seeds| {
                    engine
                        .tx_overlay_closure(store, tx_id, seeds)
                        .map_err(|e| e.to_string())
                })?
            {
                return Ok(plan);
            }
        }
        let snapshot = self
            .commit_engine
            .tx_overlay_snapshot(store, tx_id)
            .map_err(|e| e.to_string())?;
        let reference_paths: BTreeSet<String> = store
            .list_containers_in_snapshot(&tx.base_snapshot_id, "")
            .map_err(|e| e.to_string())?
            .into_iter()
            .map(|c| c.path_meta)
            .collect();
        let mut plan = Materialization::full(snapshot, &reference_paths);
        if delta {
            plan.note = Some(test_runner::DELTA_FALLBACK_NOTE.to_string());
        }
        Ok(plan)
    }

    /// Refactoring `rename_symbol` (`update_references: true`): all-or-nothing. On any failure
    /// the tx is restored to its exact pre-call state.
    fn rename_refactor(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        sid: &str,
        new_name: &str,
    ) -> Result<Value, String> {
        let checkpoint = self
            .commit_engine
            .checkpoint_tx(tx_id)
            .map_err(|e| e.to_string())?;
        let result = self.rename_refactor_inner(store, adapter, tx_id, sid, new_name);
        if result.is_err() {
            let _ = self.commit_engine.restore_tx(checkpoint);
        }
        result
    }

    fn rename_refactor_inner(
        &mut self,
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        tx_id: u64,
        sid: &str,
        new_name: &str,
    ) -> Result<Value, String> {
        use sace_engine::rename::{is_identifier, rename_identifier_in_import_line};
        let tx = self
            .commit_engine
            .active_tx(tx_id)
            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
        let load = |id: &str| -> Result<Option<SymbolVersion>, String> {
            match tx.writes.get(id) {
                Some(staged) => Ok(Some(staged.clone())),
                None => store
                    .get_symbol_in_snapshot(&tx.base_snapshot_id, id)
                    .map_err(|e| e.to_string()),
            }
        };
        let def = load(sid)?
            .filter(|sv| sv.alive)
            .ok_or_else(|| format!("symbol not found: {sid}"))?;
        let old_name = def.display_name.clone();
        if !is_identifier(&def.language, new_name) {
            return Err(format!(
                "rename_symbol: `{new_name}` is not a valid {} identifier (pass update_references: false for a metadata-only rename)",
                def.language
            ));
        }
        if old_name == new_name {
            return Err(format!(
                "rename_symbol: `{sid}` is already named `{new_name}`"
            ));
        }

        // Every live dependent at tx.base + staged: indexed reverse callers of the base, minus
        // staged versions that no longer reference it, plus staged symbols that now do.
        let mut caller_ids = store
            .reverse_callers_in_snapshot(&tx.base_snapshot_id, sid)
            .map_err(|e| e.to_string())?;
        for (id, sv) in &tx.writes {
            if sv.alive && Self::references(sv, sid) {
                caller_ids.insert(id.clone());
            } else {
                caller_ids.remove(id);
            }
        }
        caller_ids.remove(sid);
        let mut callers: Vec<SymbolVersion> = Vec::new();
        for id in &caller_ids {
            if let Some(sv) = load(id)?.filter(|sv| sv.alive && Self::references(sv, sid)) {
                callers.push(sv);
            }
        }
        let new_writes = callers
            .iter()
            .map(|c| c.symbol_id.as_str())
            .chain(std::iter::once(sid))
            .filter(|id| !tx.writes.contains_key(*id))
            .count();
        let limit = self.commit_engine.max_staged_per_tx();
        if tx.staged_len() + new_writes > limit {
            return Err(format!(
                "rename_symbol would stage {new_writes} more symbols ({} callers) and exceed the per-tx limit of {limit}",
                callers.len()
            ));
        }

        // 1. The definition: name AND its own body.
        let (def_body, def_occurrences) =
            adapter.rename_symbol_body(&def.language, &def.body, &old_name, new_name, true)?;
        let mut renamed = def.renamed(new_name);
        renamed.body = def_body;
        renamed.rehash();
        let mut diags = self
            .commit_engine
            .stage_write(store, adapter, tx_id, renamed, BTreeSet::new())
            .map_err(|e| e.to_string())?;

        // 2. Every caller body (refs + contract re-extracted by stage_write).
        let mut updated_callers = Vec::new();
        let mut unchanged_callers = Vec::new();
        let mut caller_ctrs: BTreeSet<ContainerId> = BTreeSet::new();
        for caller in callers {
            caller_ctrs.insert(caller.container_id.clone());
            let (body, n) = adapter.rename_symbol_body(
                &caller.language,
                &caller.body,
                &old_name,
                new_name,
                false,
            )?;
            if n == 0 {
                unchanged_callers.push(json!({
                    "symbol_id": caller.symbol_id,
                    "name": caller.display_name,
                    "reason": "no textual occurrence of the old name (aliased import or cross-language contract)",
                }));
                continue;
            }
            let mut next = caller.clone();
            next.body = body;
            next.rehash();
            diags.extend(
                self.commit_engine
                    .stage_write(store, adapter, tx_id, next, BTreeSet::new())
                    .map_err(|e| e.to_string())?,
            );
            updated_callers.push(json!({
                "symbol_id": caller.symbol_id,
                "name": caller.display_name,
                "container_id": caller.container_id,
                "occurrences": n,
            }));
        }

        // 3. Verbatim import lines of the callers' containers (`use crate::m::Old;`,
        //    `import { old } from "./m.js"`, `from .m import old`).
        let mut updated_imports = Vec::new();
        for cid in caller_ctrs {
            let ctr = {
                let tx = self
                    .commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                Self::staged_container(store, tx, &cid)?
            };
            let Some(ctr) = ctr else { continue };
            let mut n_total = 0;
            let imports: Vec<String> = ctr
                .external_imports
                .iter()
                .map(|line| {
                    let (l, n) =
                        rename_identifier_in_import_line(&ctr.language, line, &old_name, new_name);
                    n_total += n;
                    l
                })
                .collect();
            if n_total == 0 {
                continue;
            }
            diags.extend(
                self.commit_engine
                    .stage_update_container_imports(
                        store,
                        adapter,
                        tx_id,
                        cid.clone(),
                        imports.clone(),
                    )
                    .map_err(|e| e.to_string())?,
            );
            updated_imports.push(json!({
                "container_id": cid,
                "path": ctr.path_meta,
                "external_imports": imports,
            }));
        }
        // Per-step diagnostics saw half-applied edits (e.g. the renamed definition before its
        // callers): report a validation of the tx as a whole instead.
        let step_diagnostics = diags.len();
        let diags = self
            .commit_engine
            .validate_staged(store, adapter, tx_id)
            .map_err(|e| e.to_string())?;
        Ok(json!({
            "staged": true,
            "renamed_symbol": sid,
            "old_name": old_name,
            "new_name": new_name,
            "update_references": true,
            "definition_occurrences": def_occurrences,
            "updated_callers": updated_callers,
            "unchanged_callers": unchanged_callers,
            "updated_imports": updated_imports,
            "intermediate_step_diagnostics": step_diagnostics,
            "advisory_diagnostics": diags,
        }))
    }

    fn session_cursor(&mut self, session_id: &str) -> &mut WarningCursor {
        if !self.sessions.contains_key(session_id)
            && self.sessions.len() >= self.max_sessions
            && let Some(oldest) = self.sessions.keys().next().cloned()
        {
            self.sessions.remove(&oldest);
        }
        let max_w = self.max_warnings;
        self.sessions
            .entry(session_id.to_string())
            .or_insert_with(|| WarningCursor::new(max_w))
    }

    /// Snapshot of `ref_or_commit`: a ref name (`main`) OR a pinned SACE commit id, so every
    /// read tool accepts either.
    fn head_snapshot_id(store: &dyn ObjectStore, ref_or_commit: &str) -> Result<String, String> {
        Self::resolve_commit(store, ref_or_commit).map(|c| c.snapshot_id)
    }

    /// Containers `cids` of `snap_id` (for `path` / `external_imports` on hits).
    fn containers_of(
        store: &dyn ObjectStore,
        snap_id: &str,
        cids: impl IntoIterator<Item = ContainerId>,
    ) -> Result<BTreeMap<ContainerId, Container>, String> {
        let ids: BTreeSet<ContainerId> = cids.into_iter().collect();
        store
            .get_containers_in_snapshot(snap_id, &ids)
            .map_err(|e| e.to_string())
    }

    /// Exact 1-based starting lines of projected symbols from an adapter's symbol map.
    pub(crate) fn projected_lines(
        proj: &sace_model::ProjectedContainer,
    ) -> BTreeMap<SymbolId, usize> {
        let mut out = BTreeMap::new();
        for (path, entries) in &proj.maps {
            let Some(text) = proj.files.get(path) else {
                continue;
            };
            let bytes = text.as_bytes();
            for entry in entries {
                let Some(sid) = &entry.symbol_id else {
                    continue;
                };
                let start = entry.start_byte.min(bytes.len());
                let line = bytes[..start]
                    .iter()
                    .fold(1usize, |n, &b| n + usize::from(b == b'\n'));
                out.entry(sid.clone()).or_insert(line);
            }
        }
        out
    }

    /// `(member_index, source_line)` of each of `sids` inside container `ctr` at `snap_id`:
    /// 0-based position in projection order and the exact 1-based Git declaration line while the
    /// container is still exactly as imported (`SymbolVersion::source_line`), else the exact line
    /// from the adapter's projected symbol map (falling back to a body-line estimate if
    /// projection fails).
    ///
    /// Fast path (issue #75): when every one of `sids` already has its exact Git line on a
    /// container untouched since import, neither the closure load nor the adapter projection (an
    /// IPC round trip for out-of-process adapters) can change the answer, so both are skipped.
    fn member_positions(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        ctr: &Container,
        sids: &BTreeSet<&str>,
    ) -> Result<BTreeMap<SymbolId, (usize, usize)>, String> {
        let mut members = store
            .container_members_in_snapshot(snap_id, &ctr.container_id)
            .map_err(|e| e.to_string())?;
        members.sort_by(|a, b| (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id)));
        let all_imported = tx_reads::imported_lines(ctr, &members)
            .is_some_and(|git| sids.iter().all(|sid| git.contains_key(*sid)));
        let exact = if all_imported {
            None
        } else {
            let mut seeds = BTreeSet::new();
            seeds.insert(ctr.container_id.clone());
            store
                .get_closure_snapshot(snap_id, &seeds)
                .ok()
                .and_then(|slice| {
                    sace_engine::MemberIndex::new(&slice)
                        .project(adapter, &ctr.container_id)
                        .ok()
                })
                .map(|proj| Self::projected_lines(&proj))
        };
        let exact = tx_reads::location_lines(ctr, &members, exact, false);
        let mut fallback_line = 1usize;
        if !ctr.external_imports.is_empty() {
            fallback_line += ctr.external_imports.len() + 1;
        }
        let mut out = BTreeMap::new();
        for (i, sv) in members.iter().enumerate() {
            if sids.contains(sv.symbol_id.as_str()) {
                let line = exact.get(&sv.symbol_id).copied().unwrap_or(fallback_line);
                out.insert(sv.symbol_id.clone(), (i, line));
            }
            fallback_line += sv.body.lines().count().max(1) + 1;
        }
        Ok(out)
    }

    /// Location fields (`path`, `member_index`, `source_line`) for hits in `snap_id`.
    fn hit_locations(
        store: &dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        snap_id: &str,
        hits: &[&SymbolVersion],
    ) -> Result<BTreeMap<SymbolId, HitLocation>, String> {
        let ctrs = Self::containers_of(
            store,
            snap_id,
            hits.iter().map(|sv| sv.container_id.clone()),
        )?;
        let mut by_ctr: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
        for sv in hits {
            by_ctr
                .entry(sv.container_id.as_str())
                .or_default()
                .insert(sv.symbol_id.as_str());
        }
        let mut out = BTreeMap::new();
        for (cid, sids) in by_ctr {
            let Some(ctr) = ctrs.get(cid) else { continue };
            let pos = Self::member_positions(store, adapter, snap_id, ctr, &sids)?;
            for sid in sids {
                out.insert(
                    sid.to_string(),
                    (ctr.path_meta.clone(), pos.get(sid).copied()),
                );
            }
        }
        Ok(out)
    }

    /// One `search_symbols` hit.
    fn search_hit(sv: &SymbolVersion, loc: Option<&HitLocation>, score: Option<f64>) -> Value {
        let mut hit = json!({
            "symbol_id": sv.symbol_id,
            "name": sv.display_name,
            "namespace": sv.namespace,
            "kind": sv.kind,
            "container_id": sv.container_id,
            "path": loc.map(|l| l.0.clone()),
            "member_index": loc.and_then(|l| l.1).map(|p| p.0),
            "source_line": loc.and_then(|l| l.1).map(|p| p.1),
            "doc": sv.doc,
            "contract": sv.contract.surface,
        });
        if let (Some(score), Value::Object(o)) = (score, &mut hit) {
            o.insert("score".into(), json!(score));
        }
        hit
    }

    /// The exact edge kinds by which `caller` depends on `target` (`ChildOf` for `parent_id`).
    fn edge_kinds(caller: &SymbolVersion, target: &str) -> Vec<Value> {
        let mut kinds: BTreeSet<&EdgeKind> = caller
            .refs
            .iter()
            .filter(|e| e.to == target && e.kind != EdgeKind::Unresolved)
            .map(|e| &e.kind)
            .collect();
        if caller.parent_id.as_deref() == Some(target) {
            kinds.insert(&EdgeKind::ChildOf);
        }
        kinds.into_iter().map(|k| json!(k)).collect()
    }

    /// Whether `sv` depends on `target` (resolved edge or structural parent).
    fn references(sv: &SymbolVersion, target: &str) -> bool {
        sv.parent_id.as_deref() == Some(target)
            || sv
                .refs
                .iter()
                .any(|e| e.to == target && e.kind != EdgeKind::Unresolved)
    }

    /// Resolve a SACE commit id, a ref name, or a Git commit SHA (full or an unambiguous prefix
    /// of >= 7 hex chars, recorded by `--import` / `sync_from_git`) to its commit.
    fn resolve_commit(
        store: &dyn ObjectStore,
        commit_or_ref: &str,
    ) -> Result<sace_model::Commit, String> {
        if let Ok(c) = store.get_commit(commit_or_ref) {
            return Ok(c);
        }
        let ref_err = match store.get_ref(commit_or_ref) {
            Ok(cid) => return store.get_commit(&cid).map_err(|e| e.to_string()),
            Err(e) => e.to_string(),
        };
        let sha = commit_or_ref.trim();
        if (7..=64).contains(&sha.len())
            && sha.bytes().all(|b| b.is_ascii_hexdigit())
            && let Some(cid) = store.resolve_git_sha(sha).map_err(|e| e.to_string())?
        {
            return store.get_commit(&cid).map_err(|e| e.to_string());
        }
        Err(ref_err)
    }

    /// Resolve every `merge_branches` / `preview_merge` `commits` entry (a SACE commit id, a ref
    /// name, or a recorded Git SHA / >= 7-char prefix) to its SACE commit id, in order. The first
    /// unresolvable entry is an error naming it.
    fn resolve_commit_ids(
        store: &dyn ObjectStore,
        entries: &[String],
    ) -> Result<Vec<String>, String> {
        entries
            .iter()
            .map(|entry| {
                Self::resolve_commit(store, entry)
                    .map(|c| c.commit_id)
                    .map_err(|e| {
                        format!(
                            "cannot resolve commit `{entry}` (expected a SACE commit id, a ref \
                             name, or a recorded Git SHA / >= 7-char prefix): {e}"
                        )
                    })
            })
            .collect()
    }

    /// One `log_commits` / `commit_info` entry.
    fn commit_summary(c: &sace_model::Commit) -> Value {
        json!({
            "commit_id": c.commit_id,
            "parents": c.parents,
            "seq": c.seq,
            "agent_id": c.agent_id,
            "message": c.message,
            "timestamp_ms": c.timestamp_ms,
            "snapshot_id": c.snapshot_id,
            "written_symbols": c.written_symbols.len(),
        })
    }

    /// `log_commits`: the ancestry of `head` newest first (highest `seq`, ties by commit id),
    /// following EVERY parent of merge commits, at most `limit` entries.
    fn log_commits(
        store: &dyn ObjectStore,
        head: sace_model::Commit,
        limit: usize,
    ) -> Result<Value, String> {
        let mut seen: BTreeSet<String> = BTreeSet::new();
        seen.insert(head.commit_id.clone());
        let mut frontier: BTreeMap<(u64, String), sace_model::Commit> = BTreeMap::new();
        frontier.insert((head.seq, head.commit_id.clone()), head);
        let mut out = Vec::new();
        while out.len() < limit {
            let Some((_, c)) = frontier.pop_last() else {
                break;
            };
            for p in &c.parents {
                if seen.insert(p.clone()) {
                    let pc = store.get_commit(p).map_err(|e| e.to_string())?;
                    frontier.insert((pc.seq, pc.commit_id.clone()), pc);
                }
            }
            out.push(Self::commit_summary(&c));
        }
        Ok(json!({ "commits": out, "truncated": !frontier.is_empty() }))
    }

    /// `commit_info`: full metadata of `c` plus what it changed versus its FIRST parent:
    /// symbols and containers added / modified / deleted (each list capped at `limit`, with
    /// exact counts). `O(k)`: only the written symbols and the delta-chain candidate containers
    /// are read, never a full snapshot.
    fn commit_info(
        store: &dyn ObjectStore,
        c: &sace_model::Commit,
        limit: usize,
    ) -> Result<Value, String> {
        fn capped(ids: &[&String], limit: usize) -> Value {
            json!({ "count": ids.len(), "ids": ids.iter().take(limit).collect::<Vec<_>>() })
        }
        let mut info = Self::commit_summary(c);
        info["written_symbols"] = json!(c.written_symbols.iter().take(limit).collect::<Vec<_>>());
        info["written_symbols_count"] = json!(c.written_symbols.len());
        let Some(parent_id) = c.parents.first() else {
            let containers = store
                .container_count_in_snapshot(&c.snapshot_id)
                .map_err(|e| e.to_string())?;
            info["diff"] =
                json!({ "base": Value::Null, "root": true, "containers_added": containers });
            return Ok(info);
        };
        let parent = store.get_commit(parent_id).map_err(|e| e.to_string())?;
        let ids = &c.written_symbols;
        let before = store
            .get_symbols_in_snapshot(&parent.snapshot_id, ids)
            .map_err(|e| e.to_string())?;
        let after = store
            .get_symbols_in_snapshot(&c.snapshot_id, ids)
            .map_err(|e| e.to_string())?;
        let (mut s_add, mut s_mod, mut s_del) = (Vec::new(), Vec::new(), Vec::new());
        for sid in ids {
            match (
                before.get(sid).filter(|s| s.alive),
                after.get(sid).filter(|s| s.alive),
            ) {
                (None, Some(_)) => s_add.push(sid),
                (Some(_), None) => s_del.push(sid),
                (Some(b), Some(a)) if b.version_hash != a.version_hash => s_mod.push(sid),
                _ => {}
            }
        }
        let mut cands: BTreeSet<ContainerId> = store
            .changed_containers_between(&parent.snapshot_id, &c.snapshot_id)
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        cands.extend(
            before
                .values()
                .chain(after.values())
                .map(|sv| sv.container_id.clone()),
        );
        let c_before = store
            .get_containers_in_snapshot(&parent.snapshot_id, &cands)
            .map_err(|e| e.to_string())?;
        let c_after = store
            .get_containers_in_snapshot(&c.snapshot_id, &cands)
            .map_err(|e| e.to_string())?;
        let (mut c_add, mut c_mod, mut c_del) = (Vec::new(), Vec::new(), Vec::new());
        for cid in &cands {
            match (c_before.get(cid), c_after.get(cid)) {
                (None, Some(_)) => c_add.push(cid),
                (Some(_), None) => c_del.push(cid),
                (Some(b), Some(a)) if b.container_hash != a.container_hash => c_mod.push(cid),
                _ => {}
            }
        }
        info["diff"] = json!({
            "base": parent.commit_id,
            "root": false,
            "symbols": {
                "added": capped(&s_add, limit),
                "modified": capped(&s_mod, limit),
                "deleted": capped(&s_del, limit),
            },
            "containers": {
                "added": capped(&c_add, limit),
                "modified": capped(&c_mod, limit),
                "deleted": capped(&c_del, limit),
            },
        });
        Ok(info)
    }

    /// `write_symbol` / `replace_in_symbol` reply: advisory diagnostics plus the re-extracted
    /// `refs` and `contract` that were actually staged.
    fn staged_result(engine: &CommitEngine, tx_id: u64, sid: &str, diags: &[Diagnostic]) -> Value {
        let staged = engine.active_tx(tx_id).and_then(|tx| tx.writes.get(sid));
        json!({
            "staged": true,
            "advisory_diagnostics": diags,
            "refs": staged.map_or(Value::Null, |sv| json!(sv.refs)),
            "contract": staged.map_or(Value::Null, |sv| json!(sv.contract.surface)),
        })
    }

    /// Standard MCP JSON-RPC 2.0 protocol envelope handler (`initialize`, `tools/list`, `tools/call`).
    pub fn handle_jsonrpc(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        session_id: &str,
        msg: &Value,
    ) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(json!({}));

        // JSON-RPC notifications (no `id`) get no reply.
        let id = id?;

        let result = match method {
            "initialize" => {
                // The client's name becomes this session's default commit author.
                if let Some(name) = params
                    .get("clientInfo")
                    .and_then(|c| c.get("name"))
                    .and_then(Value::as_str)
                    .filter(|n| !n.trim().is_empty())
                {
                    if !self.client_agents.contains_key(session_id)
                        && self.client_agents.len() >= self.max_sessions
                        && let Some(oldest) = self.client_agents.keys().next().cloned()
                    {
                        self.client_agents.remove(&oldest);
                    }
                    self.client_agents
                        .insert(session_id.to_string(), name.to_string());
                }
                json!({
                "protocolVersion": "2024-11-05",
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "sace-mcp", "version": "0.1.0" },
                "instructions": SACE_MCP_AGENT_INSTRUCTIONS
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": Self::tool_schemas() }),
            "tools/call" => {
                let tool = params
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                let args = params.get("arguments").cloned().unwrap_or(json!({}));
                let resp = self.handle(
                    store,
                    adapter,
                    &ToolRequest {
                        session_id: session_id.to_string(),
                        tool,
                        params: args,
                    },
                );
                let text = serde_json::to_string(&resp).unwrap_or_default();
                json!({
                    "isError": !resp.ok,
                    "content": [{ "type": "text", "text": text }]
                })
            }
            other => {
                return Some(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": { "code": -32601, "message": format!("method not found: {other}") }
                }));
            }
        };

        Some(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
    }

    /// MCP tool schema list for `tools/list`.
    /// `pull_from_git` (#55): one-step fetch + tracking-ref sync + symbol merge.
    fn pull_from_git_tool_schema() -> Value {
        json!({ "name": "pull_from_git", "description": "One-step multi-dev pull: git fetch <remote>, incrementally sync <remote>/<remote_branch> onto tracking_ref from its recorded Git cursor, then symbol-merge tracking_ref into target_ref (CAS-retried). Teammates' edits to other symbols of the same files merge cleanly; a same-symbol edit returns merged:false + conflicts with tracking_ref updated and target_ref untouched", "inputSchema": { "type": "object", "required": ["repo"], "properties": { "repo": { "type": "string" }, "remote": { "type": "string", "description": "Git remote (default origin)" }, "remote_branch": { "type": "string", "description": "Remote branch (default main)" }, "tracking_ref": { "type": "string", "description": "SACE ref mirroring remote/remote_branch (default origin-main)" }, "target_ref": { "type": "string", "description": "SACE ref to merge into (default main)" }, "from": { "type": "string", "description": "Git baseline (default: the cursor recorded for tracking_ref)" }, "fetch": { "type": "boolean", "description": "Run git fetch first (default true)" }, "max_cas_retries": { "type": "integer", "description": "Merge retries after losing a CAS race on target_ref (default 8)" } } } })
    }

    pub fn tool_schemas() -> Value {
        let mut tools = json!([
            { "name": "head", "description": "Get commit_id and snapshot_id of a ref name or a pinned SACE commit id", "inputSchema": { "type": "object", "properties": { "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "list_containers", "description": "List containers (modules/packages) in the snapshot; compact=true returns \"path (container_id, N)\" strings, paths_only=true returns paths only", "inputSchema": { "type": "object", "properties": { "prefix": { "type": "string" }, "compact": { "type": "boolean", "description": "Return concise \"path (container_id, N)\" lines (default false)" }, "paths_only": { "type": "boolean", "description": "Return only container path strings (default false)" }, "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "search_symbols", "description": "Search live symbols. mode=exact (default): case-insensitive display-name substring. mode=semantic: offline BM25 natural-language search over identifier-split names (ScaleTicketDialog -> scale ticket dialog), container paths, contracts and docs (e.g. \"scale ticket\"). mode=hybrid: exact + semantic fused by Reciprocal Rank Fusion. Hits carry path, member_index, approximate source_line, doc and (semantic/hybrid) score", "inputSchema": { "type": "object", "required": ["query"], "properties": { "query": { "type": "string" }, "mode": { "type": "string", "enum": ["exact", "semantic", "hybrid"] }, "limit": { "type": "integer", "description": "Max hits (default 200 exact, 20 semantic/hybrid)" }, "path_prefix": { "type": "string", "description": "Only symbols whose container path starts with this" }, "kind": { "type": "string", "description": "Only symbols of this kind (function, class, struct, interface, ...)" }, "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "grep_graph", "description": "Search symbol bodies for a substring pattern; hits carry container_id, path, source_line and per-line file_line (approximate). Use path_prefix to scope to a directory or package", "inputSchema": { "type": "object", "required": ["pattern"], "properties": { "pattern": { "type": "string" }, "path_prefix": { "type": "string", "description": "Only symbols whose container path starts with this prefix" }, "limit": { "type": "integer" }, "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "read_symbol", "description": "Read a slim symbol projection (body, contract, path, source_line). Pass include_outline=true, include_deps=true, include_imports=true, or include_metadata=true only when needed; use read_symbols to batch multiple symbols in one call", "inputSchema": { "type": "object", "required": ["symbol_id"], "properties": { "tx_id": { "type": "integer", "description": "Read YOUR open tx (tx.base + staged writes / creates / deletes / import edits) instead of a ref; mutually exclusive with ref. Adds staged (symbol written in the tx) and container_staged" }, "symbol_id": { "type": "string" }, "include_outline": { "type": "boolean", "description": "Include sibling container_outline (default false)" }, "include_deps": { "type": "boolean", "description": "Include 1-hop dependency_contracts (default false)" }, "include_imports": { "type": "boolean", "description": "Include container_imports (default false)" }, "include_metadata": { "type": "boolean", "description": "Include full internal SymbolVersion hashes and refs (default false)" }, "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "read_container", "description": "Read container outline (default) or projected full source (bodies=true); both include path and external_imports", "inputSchema": { "type": "object", "properties": { "tx_id": { "type": "integer", "description": "Read the STAGED container of YOUR open tx (staged external_imports, created / modified members, members deleted in the tx omitted; not found when the container is deleted in the tx); mutually exclusive with ref" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "bodies": { "type": "boolean" }, "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "callers", "description": "Find live dependents referencing a symbol over RESOLVED (indexed + bridged) edges: each with path, source_line, exact edge_kinds (Calls, TypeRef, ...), hop, via, call_path and call_site. coverage.status is honest: static_complete (static language, no unresolved edge names the target), partial_dynamic (dynamic / indirect dispatch the index cannot observe: Python, JS/TS, PHP, Ruby, DynamicPartial adapters), incomplete (an unresolved edge names the target) or unknown; coverage.scope / note explain what is not observed", "inputSchema": { "type": "object", "required": ["symbol_id"], "properties": { "tx_id": { "type": "integer", "description": "Callers at YOUR open tx (tx.base + staged); mutually exclusive with ref" }, "symbol_id": { "type": "string" }, "depth": { "type": "integer", "description": "Transitive caller hops (default 1 = direct callers, max 5); breadth-first and cycle-safe, each caller reports its hop and call_path to the target" }, "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" } } } },
            { "name": "begin_tx", "description": "Start a handle-only MVCC transaction pinned to HEAD of a ref (not a commit id). Commits are authored by agent_id, else the server --agent-id / SACE_AGENT_ID, else the MCP clientInfo.name, else the session", "inputSchema": { "type": "object", "properties": { "ref": { "type": "string" }, "agent_id": { "type": "string", "description": "Commit author for this tx" } } } },
            { "name": "write_symbol", "description": "Stage a replacement body for one symbol; refs and contract are re-extracted from the new body (contract_surface overrides the contract). Returns advisory diagnostics", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "body"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "body": { "type": "string" }, "contract_surface": { "type": "string" } } } },
            { "name": "replace_in_symbol", "description": "Exact unique string replacement scoped to one symbol; refs and contract are re-extracted from the edited body", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "old", "new"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "old": { "type": "string" }, "new": { "type": "string" } } } },
            { "name": "rename_symbol", "description": "Refactoring rename in ONE call (update_references=true, default): renames the symbol, rewrites the old identifier in its own body, in every live caller body and in the callers' verbatim import lines (comments and string literals untouched), re-extracts refs + contracts, and stages everything in tx_id (all-or-nothing). update_references=false: legacy metadata-only rename (body_hash unchanged)", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "new_name"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "new_name": { "type": "string" }, "update_references": { "type": "boolean", "description": "Default true; false = rename metadata only" } } } },
            { "name": "move_symbol", "description": "Move symbol to another container without altering body_hash", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id", "container_id"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" }, "container_id": { "type": "string" } } } },
            { "name": "delete_symbol", "description": "Stage tombstone deletion of a symbol", "inputSchema": { "type": "object", "required": ["tx_id", "symbol_id"], "properties": { "tx_id": { "type": "integer" }, "symbol_id": { "type": "string" } } } },
            { "name": "rebase_tx", "description": "Advance an open transaction base to HEAD without losing staged writes", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" } } } },
            { "name": "commit", "description": "Atomically validate and commit a staged transaction (refused, HEAD unchanged, when nothing is staged). Records agent_id, message and timestamp_ms. A rejected commit keeps the tx open with every staged write (error carries tx_alive and tx_id): fix the failing symbol or rebase_tx, then retry commit; only success or abort closes it", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" }, "message": { "type": "string", "description": "Commit message (stored in the commit and its id)" } } } },
            { "name": "abort", "description": "Discard a transaction and release its GC pin", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" } } } },
            { "name": "merge_branches", "description": "N-way causal DAG merge of commits onto target_ref (default main). target_ref's current HEAD is always included as a parent automatically, so one branch commit suffices. Every commits entry is resolved first; an unresolvable entry is an error and target_ref is left unchanged", "inputSchema": { "type": "object", "required": ["commits"], "properties": { "commits": { "type": "array", "items": { "type": "string" }, "description": "Commits to merge: each a SACE commit id, a ref name (e.g. origin-main, proto/foo), or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" }, "target_ref": { "type": "string", "description": "Ref to merge into and advance (default main); its HEAD is included automatically" }, "resolutions": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional map of conflicting symbol_id -> resolved symbol body to resolve SymbolConflict entries atomically (validated before commit; fails closed on unused keys or invalid bodies)" } } } },
            { "name": "preview_merge", "description": "Dry-run an N-way causal merge of exactly the given commits without mutating any ref (returns the resolved SACE commit ids)", "inputSchema": { "type": "object", "required": ["commits"], "properties": { "commits": { "type": "array", "items": { "type": "string" }, "description": "Commits to merge: each a SACE commit id, a ref name (e.g. origin-main, proto/foo), or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" }, "resolutions": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Optional map of conflicting symbol_id -> resolved symbol body to resolve SymbolConflict entries atomically (validated before commit; fails closed on unused keys or invalid bodies)" } } } },
            { "name": "export_git", "description": "Project a ref (or commit id) to a directory on disk. With surgical=true, writes ONLY files whose containers changed vs base_ref, splicing modified declarations into the human-authored base files (no banner, minimal git diff); on SQLite it loads only the changed containers (O(k)) when ref descends from base_ref", "inputSchema": { "type": "object", "required": ["out_dir"], "properties": { "out_dir": { "type": "string" }, "ref": { "type": "string" }, "surgical": { "type": "boolean" }, "base_ref": { "type": "string", "description": "SACE ref or commit id whose snapshot matches the files in base_dir" }, "base_dir": { "type": "string", "description": "Directory holding the base files (defaults to out_dir)" } } } },
            { "name": "slice_pr", "description": "Split base_commit..target_commit into ordered, dependency-closed, validated stacked PR slices; optionally store them as SACE refs and materialize them as stacked Git branches or directories", "inputSchema": { "type": "object", "required": ["base_commit", "target_commit"], "properties": { "base_commit": { "type": "string", "description": "SACE commit id or ref" }, "target_commit": { "type": "string", "description": "SACE commit id or ref" }, "groups": { "type": "array", "items": { "type": "array", "items": { "type": "string" } }, "description": "Ordered groups of symbol ids, symbol names, container ids or paths (default: automatic container clustering)" }, "store_refs": { "type": "string", "description": "Ref prefix to store slice commits under (<prefix>/<n>)" }, "materialize": { "type": "object", "properties": { "mode": { "type": "string", "enum": ["git", "dir"] }, "repo": { "type": "string" }, "base_rev": { "type": "string" }, "branch_prefix": { "type": "string" }, "message": { "type": "string" }, "base_dir": { "type": "string" }, "out_root": { "type": "string" } } } } } },
            { "name": "sync_from_git", "description": "Incrementally import ONLY the files changed in git (from..to, or from..working tree) into a new SACE commit on target_ref. Refused (clobber guard) when target_ref has local SACE commits beyond the Git baseline `from`: sync onto a tracking ref (origin-main) and merge, or use pull_from_git", "inputSchema": { "type": "object", "required": ["repo"], "properties": { "repo": { "type": "string" }, "from": { "type": "string", "description": "Git baseline revision (default: the Git cursor recorded for target_ref by a previous sync / pull / --import)" }, "to": { "type": "string", "description": "Git revision (omit for the working tree)" }, "target_ref": { "type": "string" }, "parent_ref": { "type": "string", "description": "SACE ref to fork target_ref from if it does not exist" }, "allow_clobber": { "type": "boolean", "description": "Sync even onto a target_ref with local SACE commits, overwriting their same-file edits (default false)" } } } },
            { "name": "gc_sweep", "description": "Run offline mark-and-sweep GC reclaiming unreachable snapshots & blobs", "inputSchema": { "type": "object", "properties": {} } },
            { "name": "create_container", "description": "Stage a new container (source file / module) at a safe relative path. Phase 2 rejects a concurrent create of the same path or id (ContainerConflict)", "inputSchema": { "type": "object", "required": ["tx_id", "path"], "properties": { "tx_id": { "type": "integer" }, "path": { "type": "string", "description": "Relative path (no absolute paths, `..` or NUL)" }, "language": { "type": "string", "description": "Defaults to the server adapter's language" }, "kind": { "type": "string", "description": "Default: module" }, "ordering_sensitive": { "type": "boolean" }, "external_imports": { "type": "array", "items": { "type": "string" }, "description": "Verbatim header lines (imports, directives) the adapter projects first" }, "container_id": { "type": "string", "description": "Default: ctr_<path slug>" } } } },
            { "name": "delete_container", "description": "Stage deletion of a container (file). Fails with ContainerNotEmpty while live symbols remain unless cascade_symbols=true (which tombstones them and reports advisory diagnostics for their callers)", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "cascade_symbols": { "type": "boolean" } } } },
            { "name": "update_container_imports", "description": "Edit a container's external import / header lines. PREFER add / remove (remove first, then add); external_imports REPLACES the whole list, and replacing a non-empty list with [] is refused unless confirm_clear=true. Re-analyses and validates every live member; Phase 2 re-checks concurrently staged users of a removed import", "inputSchema": { "type": "object", "required": ["tx_id"], "properties": { "tx_id": { "type": "integer" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "add": { "type": "array", "items": { "type": "string" }, "description": "Lines to add (kept if already present)" }, "remove": { "type": "array", "items": { "type": "string" }, "description": "Lines to remove" }, "external_imports": { "type": "array", "items": { "type": "string" }, "description": "Full replacement list" }, "confirm_clear": { "type": "boolean", "description": "Required to replace a non-empty list with []" } } } },
            { "name": "create_symbol", "description": "Stage a brand-new symbol (one declaration) in a live container. kind/namespace/display_name/visibility default to the adapter's parse_symbol; refs and contract are auto-extracted. Same-scope creates are rejected (ScopeCollision). Appends at the end of the container unless before_symbol_id / after_symbol_id names a live sibling to sit next to (InvalidPlacement when both are set or the anchor is not live there)", "inputSchema": { "type": "object", "required": ["tx_id", "body"], "properties": { "tx_id": { "type": "integer" }, "container_id": { "type": "string" }, "path": { "type": "string", "description": "Alternative to container_id" }, "body": { "type": "string" }, "display_name": { "type": "string" }, "kind": { "type": "string" }, "namespace": { "type": "string" }, "visibility": { "type": "string" }, "symbol_id": { "type": "string" }, "contract_surface": { "type": "string" }, "before_symbol_id": { "type": "string", "description": "Place the new symbol immediately before this live symbol of the target container (e.g. before `#[cfg(test)] mod tests` or a Python `if __name__ == \"__main__\":` block); later siblings are re-ranked. Exclusive with after_symbol_id" }, "after_symbol_id": { "type": "string", "description": "Place the new symbol immediately after this live symbol of the target container. Exclusive with before_symbol_id. Default (neither): append at the end" } } } },
            { "name": "run_tests", "description": "Run a real test command (no shell: command + args) in an isolated scratch workspace projected from an OPEN STAGED tx (tx_id) or a committed ref / commit id. Sparse overlay of repo_root (never written by SACE): untouched directories are single symlinks, untouched files in touched directories are copied as independent files (copy-on-write clones where the filesystem supports it; only huge files past a per-run budget are hard-linked), so a test overwriting them never mutates repo_root; projected files are brand-new files; works on 61k-file monorepos. projection=auto (default) projects every container up to 2048 containers, else only changed ones (delta). Hard timeout (timeout_ms, 1000..300000, default 60000; operators may raise the ceiling up to 3600000 with SACE_RUN_TESTS_MAX_TIMEOUT_MS and the default with SACE_RUN_TESTS_DEFAULT_TIMEOUT_MS) kills the whole process group; the command never inherits SACE_* or host credential env vars (SACE_TOKEN, GITHUB_TOKEN, ...); output capped at max_output_bytes (1024..262144, default 65536)", "inputSchema": { "type": "object", "required": ["command"], "properties": { "command": { "type": "string", "description": "Executable name or path (e.g. node, cargo, python3)" }, "args": { "type": "array", "items": { "type": "string" } }, "tx_id": { "type": "integer" }, "ref": { "type": "string", "description": "Ref or commit id when no tx_id (default main)" }, "projection": { "type": "string", "enum": ["auto", "full", "delta"] }, "timeout_ms": { "type": "integer" }, "max_output_bytes": { "type": "integer" }, "impacted_only": { "type": "boolean", "description": "With tx_id: run ONLY the tests find_impacted_tests selects for the tx (appends cargo test / pytest / node --test / phpunit filters; with repo_root also narrows vitest (direct, npx / pnpm exec, -C <pkg>, package.json scripts ending in vitest) to the impacted test files, nx affected / run-many / run <p>:<t> to the impacted projects / files, xcodebuild test to -only-testing:<Target>/<Class>, and a gradle test task to <project>:test --tests <fqcn>); runs the full command, explained in impact_note, when selection falls back or the command is not a recognized test runner. Default false" } } } }
        ]);
        // Commit-history tools: a second literal (one `json!` this size hits the macro
        // recursion limit).
        let history = json!([
            { "name": "log_commits", "description": "Commit history newest first from ref (default main), following every merge parent: commit_id, parents, seq, agent_id, message, timestamp_ms, snapshot_id", "inputSchema": { "type": "object", "properties": { "ref": { "type": "string", "description": "Ref name (default main), a SACE commit id, or a Git commit SHA / >= 7-char prefix recorded by --import or sync_from_git" }, "limit": { "type": "integer", "description": "Max commits (default 20)" } } } },
            { "name": "commit_info", "description": "Full metadata of one commit plus its diff versus its first parent: symbols added / modified / deleted, and containers added / deleted / modified (a container is modified when its metadata, imports or membership change; body edits appear under symbols)", "inputSchema": { "type": "object", "properties": { "commit_id": { "type": "string", "description": "SACE commit id, ref name or Git SHA (default: ref, else main)" }, "ref": { "type": "string" }, "limit": { "type": "integer", "description": "Max ids per diff list (default 200)" } } } }
        ]);
        if let (Value::Array(all), Value::Array(more)) = (&mut tools, history) {
            all.extend(more);
        }
        if let (Value::Array(all), Value::Array(more)) = (&mut tools, Self::move_tool_schemas()) {
            all.extend(more);
            all.push(Self::impact_tool_schema());
            all.push(Self::diff_tx_tool_schema());
            all.push(Self::preview_tx_tool_schema());
        }
        // Prototype branch tools (`branches.rs`).
        if let (Value::Array(all), Value::Array(more)) = (&mut tools, Self::branch_tool_schemas()) {
            all.extend(more);
        }
        dep_index::extend_tool_schemas(&mut tools);
        // All-or-nothing multi-op staging (`stage_batch.rs`, issue #40) & batch read (#71).
        if let Value::Array(all) = &mut tools {
            all.push(read_symbols::read_symbols_tool_schema());
            all.push(Self::stage_batch_tool_schema());
            all.push(Self::pull_from_git_tool_schema());
        }
        // Graph completeness audit + `run_tests(record_runtime_edges)` (`graph_audit.rs`, #39).
        Self::extend_graph_audit_schemas(&mut tools);
        tools
    }

    pub fn handle(
        &mut self,
        store: &mut dyn ObjectStore,
        adapter: &dyn LanguageAdapter,
        req: &ToolRequest,
    ) -> ToolResponse {
        if req.tool == "stage_batch" {
            return self.stage_batch(store, adapter, req);
        }
        let mut returned_reads: BTreeSet<SymbolId> = BTreeSet::new();
        // Extra structured fields merged into an error `result` (e.g. commit diagnostics).
        let mut failure_detail: Option<Value> = None;
        let ref_name = req
            .params
            .get("ref")
            .and_then(Value::as_str)
            .unwrap_or("main");

        let outcome: Result<Value, String> = match req.tool.as_str() {
            "head" => Self::resolve_commit(store, ref_name).map(|c| {
                let resolved_from = if store.get_ref(ref_name).is_ok() {
                    "ref"
                } else if c.commit_id == ref_name {
                    "commit"
                } else {
                    "git_sha"
                };
                json!({
                    "ref": ref_name,
                    "resolved_from": resolved_from,
                    "commit_id": c.commit_id,
                    "snapshot_id": c.snapshot_id,
                    "agent_id": c.agent_id,
                    "parents": c.parents,
                })
            }),

            "list_containers" => Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                let prefix = req
                    .params
                    .get("prefix")
                    .and_then(Value::as_str)
                    .unwrap_or("");
                let paths_only = req
                    .params
                    .get("paths_only")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let compact = req
                    .params
                    .get("compact")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let ctrs = store
                    .list_containers_in_snapshot(&snap_id, prefix)
                    .map_err(|e| e.to_string())?;
                if paths_only {
                    let paths: Vec<String> = ctrs.into_iter().map(|c| c.path_meta).collect();
                    Ok(json!({ "containers": paths }))
                } else if compact {
                    let lines: Vec<String> = ctrs
                        .into_iter()
                        .map(|c| {
                            format!("{} ({}, {})", c.path_meta, c.container_id, c.members.len())
                        })
                        .collect();
                    Ok(json!({ "containers": lines }))
                } else {
                    let items: Vec<Value> = ctrs
                        .into_iter()
                        .map(|c| {
                            json!({
                                "container_id": c.container_id,
                                "path": c.path_meta,
                                "language": c.language,
                                "member_count": c.members.len(),
                            })
                        })
                        .collect();
                    Ok(json!({ "containers": items }))
                }
            }),

            "search_symbols" => {
                let q = str_param(&req.params, "query").unwrap_or_default();
                let mode = str_param(&req.params, "mode").unwrap_or("exact");
                let default_limit = if mode == "exact" { 200 } else { 20 };
                let filter = SearchFilter {
                    path_prefix: str_param(&req.params, "path_prefix").map(ToString::to_string),
                    kind: str_param(&req.params, "kind").map(ToString::to_string),
                    limit: usize_param(
                        req.params
                            .get("limit")
                            .and_then(Value::as_u64)
                            .unwrap_or(default_limit),
                    ),
                };
                Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                    // (symbol, score) in final rank order.
                    let ranked: Vec<(SymbolVersion, Option<f64>)> = match mode {
                        "exact" => store
                            .search_symbols_filtered_in_snapshot(&snap_id, q, &filter)
                            .map_err(|e| e.to_string())?
                            .into_iter()
                            .map(|sv| (sv, None))
                            .collect(),
                        "semantic" => store
                            .search_symbols_bm25_in_snapshot(&snap_id, q, &filter)
                            .map_err(|e| e.to_string())?
                            .into_iter()
                            .map(|h| (h.symbol, Some(h.score)))
                            .collect(),
                        "hybrid" => {
                            // The exact half hides `__stmt_N` pseudo-symbols too, unless asked.
                            let hide_stmt = !sace_engine::search::query_wants_stmt_symbols(q);
                            let exact: Vec<SymbolVersion> = store
                                .search_symbols_filtered_in_snapshot(&snap_id, q, &filter)
                                .map_err(|e| e.to_string())?
                                .into_iter()
                                .filter(|sv| {
                                    !(hide_stmt && sace_engine::search::is_stmt_pseudo_symbol(sv))
                                })
                                .collect();
                            let semantic = store
                                .search_symbols_bm25_in_snapshot(&snap_id, q, &filter)
                                .map_err(|e| e.to_string())?;
                            let mut pool: BTreeMap<SymbolId, SymbolVersion> = BTreeMap::new();
                            let exact_ids: Vec<SymbolId> =
                                exact.iter().map(|sv| sv.symbol_id.clone()).collect();
                            let sem_ids: Vec<SymbolId> = semantic
                                .iter()
                                .map(|h| h.symbol.symbol_id.clone())
                                .collect();
                            pool.extend(exact.into_iter().map(|sv| (sv.symbol_id.clone(), sv)));
                            pool.extend(
                                semantic
                                    .into_iter()
                                    .map(|h| (h.symbol.symbol_id.clone(), h.symbol)),
                            );
                            reciprocal_rank_fusion(&[exact_ids, sem_ids])
                                .into_iter()
                                .take(filter.limit)
                                .filter_map(|(id, score)| {
                                    pool.remove(&id).map(|sv| (sv, Some(score)))
                                })
                                .collect()
                        }
                        other => {
                            return Err(format!(
                                "unknown search mode `{other}` (expected exact | semantic | hybrid)"
                            ));
                        }
                    };
                    let refs: Vec<&SymbolVersion> = ranked.iter().map(|(sv, _)| sv).collect();
                    let locs = Self::hit_locations(store, adapter, &snap_id, &refs)?;
                    let hits: Vec<Value> = ranked
                        .iter()
                        .map(|(sv, score)| Self::search_hit(sv, locs.get(&sv.symbol_id), *score))
                        .collect();
                    self.attach_dep_hits(
                        &*store,
                        &req.params,
                        json!({ "mode": mode, "matches": hits }),
                    )
                })
            }

            // External dependency symbols: read-only, never stageable (see `dep_index`).
            "read_dependency" => self.read_dependency(&*store, &req.params),
            "read_symbol" if dep_index::is_dep_read(&req.params) => {
                self.read_dependency(&*store, &req.params)
            }
            tool if dep_index::is_dep_write(tool, &req.params) => {
                Err(dep_index::read_only_error(&req.params))
            }

            "grep_graph" => {
                let pat = req
                    .params
                    .get("pattern")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let path_prefix =
                    str_param(&req.params, "path_prefix").map(|p| p.trim_start_matches("./"));
                let limit = usize_param(
                    req.params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(100),
                );
                let fetch_limit = if path_prefix.is_some() {
                    limit.saturating_mul(20).max(500)
                } else {
                    limit
                };
                Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                    let matched = store
                        .grep_in_snapshot(&snap_id, pat, fetch_limit)
                        .map_err(|e| e.to_string())?;
                    let refs: Vec<&SymbolVersion> = matched.iter().collect();
                    let locs = Self::hit_locations(store, adapter, &snap_id, &refs)?;
                    let hits: Vec<Value> = matched
                        .iter()
                        .filter_map(|sv| {
                            let loc = locs.get(&sv.symbol_id);
                            if let Some(prefix) = path_prefix
                                && !loc.is_some_and(|l| l.0.starts_with(prefix))
                            {
                                return None;
                            }
                            let start = loc.and_then(|l| l.1).map(|p| p.1);
                            let matching_lines: Vec<Value> = sv
                                .body
                                .lines()
                                .enumerate()
                                .filter(|(_, line)| line.contains(pat))
                                .map(|(i, line)| {
                                    json!({
                                        "line": i + 1,
                                        "file_line": start.map(|s| s + i),
                                        "text": line,
                                    })
                                })
                                .collect();
                            if matching_lines.is_empty() {
                                None
                            } else {
                                Some(json!({
                                    "symbol_id": sv.symbol_id,
                                    "name": sv.display_name,
                                    "container_id": sv.container_id,
                                    "path": loc.map(|l| l.0.clone()),
                                    "source_line": start,
                                    "lines": matching_lines,
                                }))
                            }
                        })
                        .take(limit)
                        .collect();
                    Ok(json!({ "hits": hits }))
                })
            }

            // `tx_id` reads see the caller's OWN open tx (`tx.base + staged`), never `main`.
            "read_symbol" | "read_symbols" | "read_container" | "callers"
                if req.params.get("tx_id").is_some_and(|t| !t.is_null()) =>
            {
                self.read_in_tx(store, adapter, &req.tool, &req.params, &mut returned_reads)
            }

            "read_symbol" => Self::handle_read_symbol(
                &*store,
                adapter,
                ref_name,
                &req.params,
                &mut returned_reads,
            ),

            "read_symbols" => Self::handle_read_symbols(
                &*store,
                adapter,
                ref_name,
                &req.params,
                &mut returned_reads,
            ),

            "read_container" => {
                let bodies = req
                    .params
                    .get("bodies")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                    let ctr_id = match (
                        str_param(&req.params, "container_id"),
                        str_param(&req.params, "path"),
                    ) {
                        (Some(cid), _) => cid.to_string(),
                        (None, Some(path)) => store
                            .find_container_by_path_in_snapshot(
                                &snap_id,
                                path.trim_start_matches("./"),
                            )
                            .map_err(|e| e.to_string())?
                            .ok_or_else(|| format!("no container owns path `{path}`"))?,
                        (None, None) => return Err("container_id (or path) is required".into()),
                    };
                    let ctr = Self::containers_of(store, &snap_id, [ctr_id.clone()])?
                        .remove(&ctr_id)
                        .ok_or_else(|| format!("container not found: {ctr_id}"))?;
                    if bodies {
                        let mut seeds = BTreeSet::new();
                        seeds.insert(ctr_id.clone());
                        let slice = store
                            .get_closure_snapshot(&snap_id, &seeds)
                            .map_err(|e| e.to_string())?;
                        let proj =
                            sace_engine::MemberIndex::new(&slice).project(adapter, &ctr_id)?;
                        for (sid, sv) in slice.live_symbols() {
                            if sv.container_id == ctr_id {
                                returned_reads.insert(sid.clone());
                            }
                        }
                        let mut out = to_json(proj)?;
                        if let Value::Object(o) = &mut out {
                            o.insert("container_id".into(), json!(ctr_id));
                            o.insert("path".into(), json!(ctr.path_meta));
                            o.insert("language".into(), json!(ctr.language));
                            o.insert("external_imports".into(), json!(ctr.external_imports));
                        }
                        Ok(out)
                    } else {
                        let mut members = store
                            .container_members_in_snapshot(&snap_id, &ctr_id)
                            .map_err(|e| e.to_string())?;
                        members.sort_by(|a, b| {
                            (a.order_rank, &a.symbol_id).cmp(&(b.order_rank, &b.symbol_id))
                        });
                        let outline: Vec<Value> = members
                            .into_iter()
                            .map(|sv| {
                                returned_reads.insert(sv.symbol_id.clone());
                                json!({
                                    "symbol_id": sv.symbol_id,
                                    "name": sv.display_name,
                                    "namespace": sv.namespace,
                                    "kind": sv.kind,
                                    "contract": sv.contract.surface,
                                })
                            })
                            .collect();
                        Ok(json!({
                            "container_id": ctr_id,
                            "path": ctr.path_meta,
                            "language": ctr.language,
                            "external_imports": ctr.external_imports,
                            "outline": outline,
                        }))
                    }
                })
            }

            "callers" => {
                Self::callers_at_ref(store, adapter, &req.params, ref_name, &mut returned_reads)
            }

            "begin_tx" => {
                let author = str_param(&req.params, "agent_id")
                    .filter(|a| !a.trim().is_empty())
                    .map_or_else(|| self.author_for(&req.session_id), ToString::to_string);
                self.commit_engine
                    .begin_tx(store, author.clone(), ref_name)
                    .map(|tx_id| json!({ "tx_id": tx_id, "agent_id": author }))
                    .map_err(|e| e.to_string())
            }

            "write_symbol" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let sid = req
                    .params
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let new_body = req
                    .params
                    .get("body")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let new_contract = req.params.get("contract_surface").and_then(Value::as_str);

                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let mut sv = match tx.writes.get(sid).cloned() {
                            Some(staged) => staged,
                            None => store
                                .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("symbol not found: {sid}"))?,
                        };
                        sv.body = new_body.to_string();
                        // `refs` and `contract` are re-extracted from the new body inside
                        // `stage_write_with_contract`; an explicit `contract_surface` overrides
                        // only the contract.
                        let contract_override =
                            new_contract.map(|surface| Contract::new(sv.language.clone(), surface));
                        sv.rehash();
                        Ok((sv, contract_override))
                    })
                    .and_then(|(sv, contract_override)| {
                        self.commit_engine
                            .stage_write_with_contract(
                                store,
                                adapter,
                                tx_id,
                                sv,
                                BTreeSet::new(),
                                contract_override,
                            )
                            .map(|diags| {
                                Self::staged_result(&self.commit_engine, tx_id, sid, &diags)
                            })
                            .map_err(|e| e.to_string())
                    })
            }

            "replace_in_symbol" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let sid = req
                    .params
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let old = req
                    .params
                    .get("old")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let new = req
                    .params
                    .get("new")
                    .and_then(Value::as_str)
                    .unwrap_or_default();

                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let mut sv = match tx.writes.get(sid).cloned() {
                            Some(staged) => staged,
                            None => store
                                .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("symbol not found: {sid}"))?,
                        };
                        let matches = sv.body.matches(old).count();
                        if matches != 1 {
                            return Err(format!(
                                "replace_in_symbol requires exactly 1 match for `old` inside `{sid}`, found {matches}"
                            ));
                        }
                        sv.body = sv.body.replacen(old, new, 1);
                        sv.rehash();
                        Ok(sv)
                    })
                    .and_then(|sv| {
                        // `stage_write` re-extracts `refs` and `contract` from the edited body.
                        self.commit_engine
                            .stage_write(store, adapter, tx_id, sv, BTreeSet::new())
                            .map(|diags| Self::staged_result(&self.commit_engine, tx_id, sid, &diags))
                            .map_err(|e| e.to_string())
                    })
            }

            "rename_symbol" => {
                let tx_id = tx_param(&req.params);
                let sid = str_param(&req.params, "symbol_id")
                    .unwrap_or_default()
                    .to_string();
                let new_name = str_param(&req.params, "new_name")
                    .unwrap_or_default()
                    .to_string();
                let update_references = req
                    .params
                    .get("update_references")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                if new_name.trim().is_empty() {
                    Err("rename_symbol requires a non-empty `new_name`".into())
                } else if update_references {
                    self.rename_refactor(store, adapter, tx_id, &sid, &new_name)
                } else {
                    self.commit_engine
                        .active_tx(tx_id)
                        .ok_or_else(|| format!("tx not found: {tx_id}"))
                        .and_then(|tx| {
                            let sv = match tx.writes.get(&sid).cloned() {
                                Some(staged) => staged,
                                None => store
                                    .get_symbol_in_snapshot(&tx.base_snapshot_id, &sid)
                                    .map_err(|e| e.to_string())?
                                    .ok_or_else(|| format!("symbol not found: {sid}"))?,
                            };
                            Ok(sv.renamed(new_name.as_str()))
                        })
                        .and_then(|sv| {
                            self.commit_engine
                                .stage_write(store, adapter, tx_id, sv, BTreeSet::new())
                                .map(|diags| {
                                    json!({
                                        "staged": true,
                                        "renamed_symbol": sid,
                                        "update_references": false,
                                        "advisory_diagnostics": diags,
                                    })
                                })
                                .map_err(|e| e.to_string())
                        })
                }
            }

            "move_symbol" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let sid = req
                    .params
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let dst = req
                    .params
                    .get("container_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let sv = match tx.writes.get(sid).cloned() {
                            Some(staged) => staged,
                            None => store
                                .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("symbol not found: {sid}"))?,
                        };
                        let mut touched = BTreeSet::new();
                        touched.insert(sv.container_id.clone());
                        touched.insert(dst.to_string());
                        Ok((sv.moved(dst), touched))
                    })
                    .and_then(|(sv, touched)| {
                        self.commit_engine
                            .stage_write(store, adapter, tx_id, sv, touched)
                            .map(|diags| json!({ "staged": true, "advisory_diagnostics": diags }))
                            .map_err(|e| e.to_string())
                    })
            }

            "delete_symbol" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let sid = req
                    .params
                    .get("symbol_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let sv = match tx.writes.get(sid).cloned() {
                            Some(staged) => staged,
                            None => store
                                .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                .map_err(|e| e.to_string())?
                                .ok_or_else(|| format!("symbol not found: {sid}"))?,
                        };
                        let mut touched = BTreeSet::new();
                        touched.insert(sv.container_id.clone());
                        Ok((sv.deleted(), touched))
                    })
                    .and_then(|(sv, touched)| {
                        self.commit_engine
                            .stage_write(store, adapter, tx_id, sv, touched)
                            .map(|diags| json!({ "staged": true, "advisory_diagnostics": diags }))
                            .map_err(|e| e.to_string())
                    })
            }

            "rebase_tx" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                self.commit_engine
                    .rebase_tx(store, adapter, tx_id)
                    .map_err(|e| e.to_string())
                    .and_then(to_json)
            }

            "commit" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                let meta = sace_engine::CommitMeta {
                    message: str_param(&req.params, "message").map(ToString::to_string),
                    timestamp_ms: Some(self.clock.0.now_ms()),
                };
                match self
                    .commit_engine
                    .commit_with_meta(store, adapter, tx_id, &meta)
                {
                    Ok(c) => to_json(c),
                    Err(e) => {
                        // A rejected commit keeps the tx open with everything staged: the agent
                        // fixes the failing symbol (or `rebase_tx`es) and retries `commit`.
                        let mut detail = serde_json::Map::new();
                        detail.insert("tx_id".into(), json!(tx_id));
                        detail.insert(
                            "tx_alive".into(),
                            json!(self.commit_engine.active_tx(tx_id).is_some()),
                        );
                        // Surface the full structured `symbol_id:line` diagnostics, not just a count.
                        if let CommitError::ValidationFailed(diags) = &e {
                            detail.insert("diagnostics".into(), json!(diags));
                        }
                        failure_detail = Some(Value::Object(detail));
                        Err(e.to_string())
                    }
                }
            }

            "abort" => {
                let tx_id = req.params.get("tx_id").and_then(Value::as_u64).unwrap_or(0);
                self.commit_engine
                    .abort(store, tx_id)
                    .map(|()| json!({ "aborted": tx_id }))
                    .map_err(|e| e.to_string())
            }

            "merge_branches" => {
                let commits: Vec<String> = req
                    .params
                    .get("commits")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let target_ref = req
                    .params
                    .get("target_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                if commits.is_empty() {
                    Err("commits must be a non-empty array".into())
                } else {
                    // Resolve every entry BEFORE touching `target_ref`: one unresolvable entry
                    // fails the whole call with `target_ref` unchanged.
                    // Malformed `resolutions` and unresolvable commits both fail before any merge.
                    resolutions_param(&req.params).and_then(|resolutions| {
                        let ids = Self::resolve_commit_ids(store, &commits)?;
                        match MergeEngine::merge_into_ref_with_resolutions(
                            store,
                            adapter,
                            &ids,
                            target_ref,
                            self.author_for(&req.session_id),
                            &resolutions,
                        ) {
                            Ok(Ok(commit)) => to_json(commit),
                            Ok(Err(conflicts)) => {
                                Ok(json!({ "merged": false, "conflicts": conflicts }))
                            }
                            Err(e) => Err(e.to_string()),
                        }
                    })
                }
            }

            "preview_merge" => {
                let commits: Vec<String> = req
                    .params
                    .get("commits")
                    .and_then(Value::as_array)
                    .map(|arr| {
                        arr.iter()
                            .filter_map(Value::as_str)
                            .map(ToString::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                if commits.is_empty() {
                    Err("commits must be a non-empty array".into())
                } else {
                    resolutions_param(&req.params).and_then(|resolutions| {
                        let ids = Self::resolve_commit_ids(store, &commits)?;
                        match MergeEngine::merge_commits_with_resolutions(
                            store,
                            adapter,
                            &ids,
                            &resolutions,
                        ) {
                            Ok(MergeOutcome::Merged(s)) => Ok(json!({
                                "ok": true,
                                "snapshot_id": s.snapshot_id,
                                "symbol_count": s.symbols.len(),
                                "commits": ids,
                            })),
                            Ok(MergeOutcome::Conflicts(c)) => Ok(json!({
                                "ok": false,
                                "conflicts": c,
                                "commits": ids,
                            })),
                            Err(e) => Err(e.to_string()),
                        }
                    })
                }
            }

            "export_git" => {
                let out_dir = req
                    .params
                    .get("out_dir")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let surgical = req
                    .params
                    .get("surgical")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                if out_dir.is_empty() {
                    Err("out_dir is required".into())
                } else if surgical {
                    let base_dir = req
                        .params
                        .get("base_dir")
                        .and_then(Value::as_str)
                        .unwrap_or(out_dir);
                    match req.params.get("base_ref").and_then(Value::as_str) {
                        None => Err("surgical export requires base_ref".into()),
                        Some(base_ref) => Self::resolve_commit(store, base_ref).and_then(|bc| {
                            let tc = Self::resolve_commit(store, ref_name)?;
                            // O(k): when the store can bound the changed containers from its delta
                            // chain, load ONLY them (+ closure) instead of two full snapshots.
                            let changed = store
                                .changed_containers_between(&bc.snapshot_id, &tc.snapshot_id)
                                .map_err(|e| e.to_string())?;
                            let (base, target, strategy) = match &changed {
                                Some(c) => (
                                    store
                                        .get_closure_snapshot(&bc.snapshot_id, c)
                                        .map_err(|e| e.to_string())?,
                                    store
                                        .get_closure_snapshot(&tc.snapshot_id, c)
                                        .map_err(|e| e.to_string())?,
                                    "delta_chain",
                                ),
                                None => (
                                    store
                                        .get_snapshot(&bc.snapshot_id)
                                        .map_err(|e| e.to_string())?,
                                    store
                                        .get_snapshot(&tc.snapshot_id)
                                        .map_err(|e| e.to_string())?,
                                    "full_diff",
                                ),
                            };
                            let report = sace_git::export_surgical_scoped(
                                adapter,
                                &base,
                                &target,
                                Path::new(base_dir),
                                Path::new(out_dir),
                                changed.as_ref(),
                            )
                            .map_err(|e| e.to_string())?;
                            let receipts = record_export_receipts(
                                store,
                                &mut self.pending_export_receipts,
                                sace_git::export_receipts(&target, &report.files_written),
                            );
                            let mut out = to_json(report)?;
                            if let Value::Object(o) = &mut out {
                                o.insert("export_receipts".into(), receipts);
                                o.insert("strategy".into(), json!(strategy));
                                o.insert(
                                    "candidate_containers".into(),
                                    json!(changed.as_ref().map(BTreeSet::len)),
                                );
                            }
                            Ok(out)
                        }),
                    }
                } else {
                    Self::head_snapshot_id(store, ref_name).and_then(|snap_id| {
                        let snap = store.get_snapshot(&snap_id).map_err(|e| e.to_string())?;
                        let written_files =
                            sace_git::export_full(adapter, &snap, Path::new(out_dir), false)
                                .map_err(|e| e.to_string())?;
                        let receipts = record_export_receipts(
                            store,
                            &mut self.pending_export_receipts,
                            sace_git::export_receipts(&snap, &written_files),
                        );
                        Ok(json!({
                            "snapshot_id": snap.snapshot_id,
                            "files_written": written_files,
                            "export_receipts": receipts,
                        }))
                    })
                }
            }

            "slice_pr" => {
                let base_c = req
                    .params
                    .get("base_commit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let target_c = req
                    .params
                    .get("target_commit")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let groups: Result<Option<Vec<Vec<String>>>, String> =
                    match req.params.get("groups") {
                        None | Some(Value::Null) => Ok(None),
                        Some(g) => serde_json::from_value(g.clone())
                            .map(Some)
                            .map_err(|e| format!("groups must be an array of string arrays: {e}")),
                    };
                let store_refs = req.params.get("store_refs").and_then(Value::as_str);
                let materialize = req.params.get("materialize").cloned();
                groups
                    .and_then(|groups| Self::resolve_commit(store, base_c).map(|bc| (groups, bc)))
                    .and_then(|(groups, bc)| {
                        let tc = Self::resolve_commit(store, target_c)?;
                        let plan = sace_engine::slice::slice_pr(
                            store,
                            adapter,
                            &bc.commit_id,
                            &tc.commit_id,
                            groups.as_deref(),
                            store_refs,
                        )
                        .map_err(|e| e.to_string())?;
                        let base = store
                            .get_snapshot(&bc.snapshot_id)
                            .map_err(|e| e.to_string())?;
                        let mut export_summary = Value::Null;
                        let materialized = match materialize {
                            None => Value::Null,
                            Some(m) => {
                                let get = |k: &str| m.get(k).and_then(Value::as_str);
                                let res = match get("mode").unwrap_or("git") {
                                    "git" => {
                                        let repo =
                                            get("repo").ok_or("materialize.repo is required")?;
                                        sace_git::materialize_slices_git(
                                            adapter,
                                            &plan,
                                            &base,
                                            Path::new(repo),
                                            get("base_rev").unwrap_or("HEAD"),
                                            get("branch_prefix").unwrap_or("sace/slice"),
                                            get("message").unwrap_or("SACE stacked slice"),
                                        )
                                    }
                                    "dir" => {
                                        let base_dir = get("base_dir")
                                            .ok_or("materialize.base_dir is required")?;
                                        let out_root = get("out_root")
                                            .ok_or("materialize.out_root is required")?;
                                        sace_git::materialize_slices_dir(
                                            adapter,
                                            &plan,
                                            &base,
                                            Path::new(base_dir),
                                            Path::new(out_root),
                                        )
                                    }
                                    other => {
                                        return Err(format!("unknown materialize.mode `{other}`"));
                                    }
                                };
                                let res = res.map_err(|e| e.to_string())?;
                                let receipts: Vec<ExportReceipt> = res
                                    .iter()
                                    .filter_map(|m| {
                                        plan.slices.iter().find(|s| s.index == m.index).map(|s| {
                                            sace_git::export_receipts(&s.snapshot, &m.files_written)
                                        })
                                    })
                                    .flatten()
                                    .collect();
                                export_summary = record_export_receipts(
                                    store,
                                    &mut self.pending_export_receipts,
                                    receipts,
                                );
                                to_json(res)?
                            }
                        };
                        let slices: Vec<Value> = plan
                            .slices
                            .iter()
                            .map(|s| {
                                json!({
                                    "index": s.index,
                                    "snapshot_id": s.snapshot.snapshot_id,
                                    "symbols": s.symbols,
                                    "symbol_names": s.symbol_names,
                                    "paths": s.paths,
                                    "valid": s.valid,
                                    "checked": s.checked.len(),
                                    "diagnostics": s.diagnostics,
                                    "commit_id": s.commit_id,
                                    "ref": s.ref_name,
                                })
                            })
                            .collect();
                        Ok(json!({
                            "base_snapshot_id": plan.base_snapshot_id,
                            "target_snapshot_id": plan.target_snapshot_id,
                            "all_valid": plan.all_valid(),
                            "slices": slices,
                            "materialized": materialized,
                            "export_receipts": export_summary,
                        }))
                    })
            }

            "sync_from_git" => {
                let repo = req
                    .params
                    .get("repo")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let to = req.params.get("to").and_then(Value::as_str);
                let target_ref = req
                    .params
                    .get("target_ref")
                    .and_then(Value::as_str)
                    .unwrap_or("main");
                let parent_ref = req.params.get("parent_ref").and_then(Value::as_str);
                let options = sace_git::SyncOptions {
                    allow_clobber: req
                        .params
                        .get("allow_clobber")
                        .and_then(Value::as_bool)
                        .unwrap_or(false),
                };
                // Explicit `from` > the Git cursor recorded for `target_ref` (#55).
                let from = match req.params.get("from").and_then(Value::as_str) {
                    Some(f) if !f.is_empty() => Ok(Some(f.to_string())),
                    _ => store
                        .get_git_ref_cursor(target_ref)
                        .map(|c| c.map(|(sha, _)| sha))
                        .map_err(|e| e.to_string()),
                };
                match from {
                    Err(e) => Err(e),
                    Ok(_) if repo.is_empty() => Err("repo is required".into()),
                    Ok(None) => Err(format!(
                        "from is required: no Git cursor is recorded for `{target_ref}`"
                    )),
                    Ok(Some(from)) => sace_git::sync_from_git_with_options(
                        store,
                        adapter,
                        Path::new(repo),
                        &from,
                        to,
                        target_ref,
                        parent_ref,
                        options,
                    )
                    .map_err(|e| e.to_string())
                    .and_then(|report| {
                        // `target_ref` now reflects Git `to`: make that SHA a valid `ref` and
                        // the cursor the next sync of `target_ref` resumes from.
                        if report.git_to != "WORKTREE" {
                            let cid = match &report.commit {
                                Some(c) => c.commit_id.clone(),
                                None => store.get_ref(target_ref).map_err(|e| e.to_string())?,
                            };
                            store
                                .record_git_sha(&report.git_to, &cid)
                                .map_err(|e| e.to_string())?;
                            store
                                .record_git_ref_cursor(target_ref, &report.git_to, &cid)
                                .map_err(|e| e.to_string())?;
                        }
                        to_json(report)
                    }),
                }
            }

            "pull_from_git" => {
                let p = &req.params;
                let s = |k: &str, d: &'static str| -> String {
                    p.get(k)
                        .and_then(Value::as_str)
                        .filter(|v| !v.is_empty())
                        .unwrap_or(d)
                        .to_string()
                };
                let repo = s("repo", "");
                let remote = s("remote", "origin");
                let remote_branch = s("remote_branch", "main");
                let tracking_ref = s("tracking_ref", "origin-main");
                let target_ref = s("target_ref", "main");
                let from = p
                    .get("from")
                    .and_then(Value::as_str)
                    .filter(|v| !v.is_empty());
                let agent = self.author_for(&req.session_id);
                let opts = sace_git::PullOptions {
                    remote: &remote,
                    remote_branch: &remote_branch,
                    tracking_ref: &tracking_ref,
                    target_ref: &target_ref,
                    from,
                    fetch: p.get("fetch").and_then(Value::as_bool).unwrap_or(true),
                    agent: &agent,
                    max_cas_retries: p
                        .get("max_cas_retries")
                        .and_then(Value::as_u64)
                        .and_then(|n| usize::try_from(n).ok())
                        .unwrap_or(8),
                };
                // #95: when `repo` IS this server's repo_root (the checkout run_tests overlays),
                // fast-forward it to the pulled commit; any other host checkout is untouched.
                let backs_run_tests = self
                    .repo_root()
                    .and_then(|root| fs::canonicalize(root).ok())
                    .is_some_and(|root| fs::canonicalize(&repo).is_ok_and(|pulled| pulled == root));
                if repo.is_empty() {
                    Err("repo is required".into())
                } else if backs_run_tests {
                    sace_git::pull_from_git_advancing_worktree(
                        store,
                        adapter,
                        Path::new(&repo),
                        &opts,
                        "main",
                    )
                    .map_err(|e| e.to_string())
                    .and_then(to_json)
                } else {
                    sace_git::pull_from_git(store, adapter, Path::new(&repo), &opts)
                        .map_err(|e| e.to_string())
                        .and_then(to_json)
                }
            }

            "move_containers" => self.move_containers(store, adapter, &req.params, false),

            "plan_move_containers" => self.move_containers(store, adapter, &req.params, true),

            "create_container" => {
                let tx_id = tx_param(&req.params);
                let path = str_param(&req.params, "path")
                    .unwrap_or_default()
                    .trim_start_matches("./")
                    .to_string();
                // Explicit > the adapter's mapping for this path (polyglot router: by extension) > default.
                let language = str_param(&req.params, "language").map_or_else(
                    || {
                        adapter
                            .language_for_path(&path)
                            .unwrap_or_else(|| adapter.language().to_string())
                    },
                    ToString::to_string,
                );
                let kind = str_param(&req.params, "kind").unwrap_or("module");
                let ordering_sensitive = req
                    .params
                    .get("ordering_sensitive")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                string_list(&req.params, "external_imports").and_then(|imports| {
                    let cid = str_param(&req.params, "container_id").map_or_else(
                        || {
                            Self::importer_ids(adapter, &path, None)
                                .map_or_else(|| Self::default_container_id(&path), |(c, _)| c)
                        },
                        ToString::to_string,
                    );
                    let mut ctr = Container::new(
                        cid.clone(),
                        language,
                        kind,
                        path.clone(),
                        ordering_sensitive,
                    );
                    ctr.external_imports = imports.unwrap_or_default();
                    ctr.rehash();
                    self.commit_engine
                        .stage_create_container(store, tx_id, ctr)
                        .map(|()| json!({ "staged": true, "container_id": cid, "path": path }))
                        .map_err(|e| e.to_string())
                })
            }

            "delete_container" => {
                let tx_id = tx_param(&req.params);
                let cascade = req
                    .params
                    .get("cascade_symbols")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| Self::resolve_container_param(store, tx, &req.params))
                    .and_then(|cid| {
                        let diags = self
                            .commit_engine
                            .stage_delete_container(store, adapter, tx_id, cid.clone(), cascade)
                            .map_err(|e| e.to_string())?;
                        let tombstoned: Vec<&String> = self
                            .commit_engine
                            .active_tx(tx_id)
                            .map(|tx| {
                                tx.writes
                                    .iter()
                                    .filter(|(_, sv)| !sv.alive && sv.container_id == cid)
                                    .map(|(sid, _)| sid)
                                    .collect()
                            })
                            .unwrap_or_default();
                        Ok(json!({
                            "staged": true,
                            "container_id": cid,
                            "tombstoned": tombstoned,
                            "advisory_diagnostics": diags,
                        }))
                    })
            }

            "update_container_imports" => {
                let tx_id = tx_param(&req.params);
                let confirm_clear = req
                    .params
                    .get("confirm_clear")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                let lists = string_list(&req.params, "external_imports").and_then(|replace| {
                    let add = string_list(&req.params, "add")?.unwrap_or_default();
                    let remove = string_list(&req.params, "remove")?.unwrap_or_default();
                    Ok((replace, add, remove))
                });
                lists.and_then(|(replace, add, remove)| {
                    let (cid, current) = {
                        let tx = self
                            .commit_engine
                            .active_tx(tx_id)
                            .ok_or_else(|| format!("tx not found: {tx_id}"))?;
                        let cid = Self::resolve_container_param(store, tx, &req.params)?;
                        let current =
                            Self::staged_container(store, tx, &cid)?.map(|c| c.external_imports);
                        (cid, current)
                    };
                    // `external_imports: []` on a container that HAS imports is almost always an
                    // agent that meant `add` / `remove`: refuse the wipe unless confirmed.
                    if let (Some(rep), Some(cur)) = (&replace, &current)
                        && rep.is_empty()
                        && !cur.is_empty()
                        && !confirm_clear
                    {
                        return Err(format!(
                            "refusing to clear all {} external_imports of `{cid}` ({}); use `add` / `remove` to edit lines, or pass `confirm_clear: true` to really remove every import",
                            cur.len(),
                            cur.join(" | ")
                        ));
                    }
                    let mut imports = replace.or(current).unwrap_or_default();
                    imports.retain(|line| !remove.iter().any(|r| r.trim() == line.trim()));
                    for line in add {
                        if !imports.iter().any(|l| l.trim() == line.trim()) {
                            imports.push(line);
                        }
                    }
                    let before: BTreeSet<SymbolId> = self
                        .commit_engine
                        .active_tx(tx_id)
                        .map(|tx| tx.writes.keys().cloned().collect())
                        .unwrap_or_default();
                    let diags = self
                        .commit_engine
                        .stage_update_container_imports(store, adapter, tx_id, cid.clone(), imports.clone())
                        .map_err(|e| e.to_string())?;
                    let restaged: Vec<String> = self
                        .commit_engine
                        .active_tx(tx_id)
                        .map(|tx| tx.writes.keys().filter(|k| !before.contains(*k)).cloned().collect())
                        .unwrap_or_default();
                    Ok(json!({
                        "staged": true,
                        "container_id": cid,
                        "external_imports": imports,
                        "restaged_symbols": restaged,
                        "advisory_diagnostics": diags,
                    }))
                })
            }

            "create_symbol" => {
                let tx_id = tx_param(&req.params);
                let placement = sace_engine::commit::SymbolPlacement::from_anchors(
                    str_param(&req.params, "before_symbol_id"),
                    str_param(&req.params, "after_symbol_id"),
                )
                .map_err(|e| e.to_string());
                let body = str_param(&req.params, "body")
                    .unwrap_or_default()
                    .to_string();
                self.commit_engine
                    .active_tx(tx_id)
                    .ok_or_else(|| format!("tx not found: {tx_id}"))
                    .and_then(|tx| {
                        let cid = Self::resolve_container_param(store, tx, &req.params)?;
                        let language = Self::staged_container(store, tx, &cid)?
                            .map_or_else(|| adapter.language().to_string(), |c| c.language);
                        // Adapter parse (falls back to explicit metadata when unsupported).
                        let parsed = match adapter.parse_symbol_in_language(&language, &body) {
                            Ok(p) if !p.ok => {
                                let detail = p.syntax_error.map_or_else(String::new, |e| {
                                    format!(" (line {}: {})", e.line, e.message)
                                });
                                return Err(format!("create_symbol: body is not one parseable declaration{detail}"));
                            }
                            Ok(p) => p,
                            Err(_) => sace_engine::ParsedSymbol::default(),
                        };
                        let pick = |key: &str, parsed_v: Option<String>, default: &str| {
                            str_param(&req.params, key)
                                .map(ToString::to_string)
                                .or(parsed_v)
                                .unwrap_or_else(|| default.to_string())
                        };
                        let display_name = pick("display_name", parsed.display_name.clone(), "");
                        if display_name.is_empty() {
                            return Err("create_symbol: display_name is required (adapter could not infer it)".into());
                        }
                        let kind = pick("kind", parsed.kind.clone(), "symbol");
                        let namespace = pick("namespace", parsed.namespace.clone(), "value");
                        let visibility = pick("visibility", parsed.visibility.clone(), "exported");
                        let fallback_id = || {
                            let h = sace_model::sha256_hex(
                                format!(
                                    "create_symbol\0{}\0{tx_id}\0{}\0{cid}\0{namespace}\0{display_name}",
                                    tx.agent_id, tx.base_commit
                                )
                                .as_bytes(),
                            );
                            format!("sym_{}_{}", slug(&display_name), &h[..12])
                        };
                        let symbol_id = if let Some(sid) = str_param(&req.params, "symbol_id") {
                            sid.to_string()
                        } else {
                            // Importer-scheme id (matches a later re-import of the file),
                            // unless that permanent id is already taken (e.g. a tombstone).
                            let path = Self::staged_container(store, tx, &cid)?
                                .map(|c| c.path_meta)
                                .unwrap_or_default();
                            let taken = |sid: &str| {
                                tx.writes.contains_key(sid)
                                    || store
                                        .get_symbol_in_snapshot(&tx.base_snapshot_id, sid)
                                        .ok()
                                        .flatten()
                                        .is_some()
                            };
                            let parsed_meta = Some((body.as_str(), display_name.as_str(), namespace.as_str()));
                            Self::importer_ids(adapter, &path, parsed_meta)
                                .and_then(|(_, sid)| sid)
                                .filter(|sid| !taken(sid))
                                .unwrap_or_else(fallback_id)
                        };
                        let contract = parsed
                            .contract
                            .clone()
                            .unwrap_or_else(|| Contract::new(language.clone(), body.clone()));
                        let contract_override = str_param(&req.params, "contract_surface")
                            .map(|surface| Contract::new(language.clone(), surface));
                        let order_rank = self
                            .commit_engine
                            .next_order_rank(store, tx_id, &cid)
                            .map_err(|e| e.to_string())?;
                        let mut sv = SymbolVersion {
                            symbol_id,
                            alive: true,
                            language,
                            kind,
                            display_name,
                            namespace,
                            container_id: cid,
                            parent_id: None,
                            visibility,
                            body: body.clone(),
                            // The adapter-parsed doc comment / docstring (same rule as import);
                            // `stage_create_symbol` re-syncs it from `analyze_symbol_with_doc`.
                            doc: parsed.doc.clone().unwrap_or_default(),
                            contract,
                            refs: BTreeSet::new(),
                            order_rank,
                            body_hash: String::new(),
                            version_hash: String::new(),
                            body_commit: String::new(),
                            meta_commit: String::new(),
                            last_commit: String::new(),
                            sym_ver: 0,
                            source_line: None,
                        };
                        sv.rehash();
                        Ok((sv, contract_override))
                    })
                    .and_then(|(sv, contract_override)| {
                        let sid = sv.symbol_id.clone();
                        let meta = json!({
                            "symbol_id": sid,
                            "display_name": sv.display_name,
                            "kind": sv.kind,
                            "namespace": sv.namespace,
                            "visibility": sv.visibility,
                            "container_id": sv.container_id,
                            "order_rank": sv.order_rank,
                        });
                        let placement = placement?;
                        let diags = self
                            .commit_engine
                            .stage_create_symbol_placed(
                                store,
                                adapter,
                                tx_id,
                                sv,
                                contract_override,
                                &placement,
                            )
                            .map_err(|e| e.to_string())?;
                        let mut out = Self::staged_result(&self.commit_engine, tx_id, &sid, &diags);
                        let staged_rank = self
                            .commit_engine
                            .active_tx(tx_id)
                            .and_then(|tx| tx.writes.get(&sid))
                            .map(|sv| sv.order_rank);
                        if let (Value::Object(o), Value::Object(m)) = (&mut out, meta) {
                            o.extend(m);
                            if let Some(rank) = staged_rank {
                                o.insert("order_rank".into(), json!(rank));
                            }
                        }
                        Ok(out)
                    })
            }

            "find_impacted_tests" => self.find_impacted_tests_tool(store, &req.params, ref_name),
            "diff_tx" => self.diff_tx(store, adapter, &req.params),
            "preview_tx" => self.preview_tx(store, adapter, &req.params),

            "graph_health" => Self::graph_health_tool(store, &req.params, ref_name),

            "list_unresolved" => self.list_unresolved_tool(store, &req.params, ref_name),

            "run_tests" => self.run_tests_tool(store, adapter, &req.params),

            "log_commits" => {
                let limit = usize_param(
                    req.params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(20),
                );
                Self::resolve_commit(store, ref_name)
                    .and_then(|head| Self::log_commits(store, head, limit))
            }

            "commit_info" => {
                let target = str_param(&req.params, "commit_id").unwrap_or(ref_name);
                let limit = usize_param(
                    req.params
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(200),
                );
                Self::resolve_commit(store, target)
                    .and_then(|c| Self::commit_info(store, &c, limit))
            }

            "gc_sweep" => {
                let reclaimed = store.gc_sweep();
                Ok(json!({
                    "reclaimed_snapshots": reclaimed,
                    "active_txs": self.commit_engine.active_tx_count(),
                    "staged_writes": self.commit_engine.total_staged_writes(),
                }))
            }

            "create_branch" | "list_branches" | "delete_branch" => {
                self.branch_tool(store, req.tool.as_str(), &req.params)
            }

            other => Err(format!("unknown tool: {other}")),
        };

        // Piggybacked stale-contract check runs on EVERY call (O(|read_set|) RAM via SQLite index!)
        let warnings = Self::head_snapshot_id(store, ref_name)
            .map(|snap_id| {
                self.session_cursor(&req.session_id).on_tool_call_store(
                    store,
                    &snap_id,
                    &returned_reads,
                )
            })
            .unwrap_or_default();

        let (ok, mut result) = match outcome {
            Ok(result) => (true, result),
            Err(msg) => {
                let mut result = json!({ "error": msg });
                if let (Some(Value::Object(extra)), Value::Object(obj)) =
                    (failure_detail, &mut result)
                {
                    obj.extend(extra);
                }
                (false, result)
            }
        };
        // Soft tx-size advisory (issue #40): never changes `ok`, never blocks a commit.
        self.attach_tx_size_advisory(req.tool.as_str(), &req.params, &mut result);
        ToolResponse {
            ok,
            warnings,
            result,
        }
    }
}

/// Wall clock for commit metadata (`Commit::timestamp_ms`): the injected
/// [`sace_engine::Clock`] of the production server. The pure engine never reads time itself.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemClock;

impl sace_engine::Clock for SystemClock {
    #[expect(
        clippy::disallowed_methods,
        reason = "wall-clock read used ONLY for commit timestamp metadata; the engine receives \
                  it as a plain value and never derives snapshot ids or state from it"
    )]
    fn now_ms(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
    }
}

/// Shared handle to the server's injected clock (`Debug` without requiring it of the clock).
#[derive(Clone)]
struct ClockHandle(std::sync::Arc<dyn sace_engine::Clock>);

impl std::fmt::Debug for ClockHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ClockHandle")
    }
}

mod callers_trace;
mod dep_index;
mod impact_tools;

pub use dep_index::SharedDepCache;
mod tx_reads;

/// Concise workflow guidance returned in MCP `initialize.instructions` so every connected AI
/// client uses SACE's symbol-level MVCC directly instead of falling back to Git worktrees or
/// under-parallelizing out of fear of file conflicts.
pub const SACE_MCP_AGENT_INSTRUCTIONS: &str = "\
Use SACE MCP tools (read_symbol/read_symbols, read_container, grep_graph, search_symbols, \
begin_tx, stage_batch, preview_tx, rebase_tx, run_tests, commit) for all code reading, editing, \
testing, and committing. Do NOT create Git worktrees (git worktree / isolation:\"worktree\") or \
duplicate local checkouts for parallel work: branch inside SACE (`create_branch` from `origin-main` \
or `main`) instead, and only export to Git when opening a PR. SACE enforces symbol-level MVCC, so \
many agents (10-20+) can safely work in parallel on the same SACE branch — even editing different \
functions in the same file — and rebase cleanly with `rebase_tx`. Fan out boldly by module, symbol \
group, and test suite instead of serializing a whole feature in one agent, and commit small \
compiling slices (~3-10 symbols).";

/// The optional `resolutions` merge parameter: a JSON object mapping each conflicting
/// `symbol_id` to its resolved body (`Ok(empty)` when absent or `null`; `Err` when it is not an
/// object, a key is empty, or any value is not a string).
fn resolutions_param(params: &Value) -> Result<BTreeMap<SymbolId, String>, String> {
    match params.get("resolutions") {
        None | Some(Value::Null) => Ok(BTreeMap::new()),
        Some(Value::Object(map)) => map
            .iter()
            .map(|(sid, body)| {
                if sid.is_empty() {
                    return Err("`resolutions` keys must be non-empty symbol ids".to_string());
                }
                body.as_str()
                    .map(|b| (sid.clone(), b.to_string()))
                    .ok_or_else(|| {
                        format!("`resolutions.{sid}` must be a string (the resolved symbol body)")
                    })
            })
            .collect(),
        Some(_) => Err(
            "`resolutions` must be an object mapping symbol_id -> resolved body string".to_string(),
        ),
    }
}

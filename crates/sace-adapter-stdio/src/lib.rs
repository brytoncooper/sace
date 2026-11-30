//! Generic language-agnostic stdio JSON-RPC `LanguageAdapter` client (SACE v3 §3).
//!
//! Spawns any external language adapter sidecar (TypeScript, Go, Python, Java, Rust, etc.)
//! over stdin/stdout so `sace-engine` stays 100% language-agnostic.

use sace_engine::{
    CompatClass, ContainerMoveRequest, LanguageAdapter, MovePlan, ParsedSymbol, SoundnessMode,
    SymbolAnalysis,
};
use sace_model::{
    ContainerId, Contract, DependencyEdge, Diagnostic, ProjectedContainer, Snapshot, SymbolId,
    SymbolVersion,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;

#[derive(Debug, Serialize)]
struct RpcRequest<'a, P: Serialize> {
    id: u64,
    method: &'a str,
    params: P,
}

#[derive(Debug, Deserialize)]
struct RpcResponse {
    #[expect(
        dead_code,
        reason = "JSON-RPC wire field: deserialized for protocol fidelity, responses are matched in order"
    )]
    id: u64,
    ok: bool,
    result: Option<Value>,
    error: Option<String>,
}

struct ProcessPipe {
    child: Child,
    /// `None` once closed: `Drop` closes stdin first so the sidecar sees EOF.
    stdin: Option<ChildStdin>,
    stdout: BufReader<ChildStdout>,
    next_id: u64,
}

/// Grace period for a sidecar to exit on stdin EOF: `EXIT_POLLS` x `EXIT_POLL_INTERVAL` (150 ms).
const EXIT_POLLS: u32 = 15;

const EXIT_POLL_INTERVAL: Duration = Duration::from_millis(10);

impl Drop for ProcessPipe {
    /// Close stdin first and give the sidecar a short, bounded grace period to see EOF and run its
    /// own cleanup (the TS adapter deletes its `sace-tsgo-*` overlay dir), then fall back to SIGKILL.
    fn drop(&mut self) {
        drop(self.stdin.take());
        for _ in 0..EXIT_POLLS {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(EXIT_POLL_INTERVAL),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Subprocess JSON-RPC client implementing [`LanguageAdapter`] for any external sidecar.
pub struct StdioAdapter {
    language: String,
    mode: SoundnessMode,
    pipe: Mutex<ProcessPipe>,
}

impl std::fmt::Debug for StdioAdapter {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StdioAdapter")
            .field("language", &self.language)
            .field("mode", &self.mode)
            .finish_non_exhaustive()
    }
}

impl StdioAdapter {
    /// Spawn a language adapter sidecar command (e.g. `("node", &["adapters/ts/dist/index.js"])`).
    pub fn spawn(
        language: impl Into<String>,
        mode: SoundnessMode,
        program: &str,
        args: &[&str],
    ) -> Result<Self, String> {
        Self::spawn_with_env(language, mode, program, args, &[])
    }

    /// Spawn a language adapter sidecar command with additional environment variables.
    pub fn spawn_with_env(
        language: impl Into<String>,
        mode: SoundnessMode,
        program: &str,
        args: &[&str],
        envs: &[(&str, &str)],
    ) -> Result<Self, String> {
        let mut cmd = Command::new(program);
        cmd.args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit());
        for (k, v) in envs {
            cmd.env(k, v);
        }
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("failed to spawn adapter `{program}`: {e}"))?;

        let stdin = child.stdin.take().ok_or("failed to open adapter stdin")?;
        let stdout = BufReader::new(child.stdout.take().ok_or("failed to open adapter stdout")?);

        Ok(Self {
            language: language.into(),
            mode,
            pipe: Mutex::new(ProcessPipe {
                child,
                stdin: Some(stdin),
                stdout,
                next_id: 1,
            }),
        })
    }

    /// Extract a minimal self-contained sub-snapshot covering `seed_containers` plus their
    /// transitive dependency closure (`refs` + `dep_order`). Avoids serializing 10k+ unrelated
    /// containers over stdio JSON-RPC on large monorepos!
    ///
    /// Borrowed (zero-copy) when nothing would be dropped: small snapshots, and the common case
    /// of a snapshot that already IS a closure slice (the engine hands adapters
    /// `ObjectStore::get_closure_snapshot` slices), so its bodies are never deep-cloned.
    fn slice_closure<'a>(
        snapshot: &'a Snapshot,
        seed_containers: &BTreeSet<ContainerId>,
    ) -> std::borrow::Cow<'a, Snapshot> {
        if snapshot.containers.len() <= 64 {
            return std::borrow::Cow::Borrowed(snapshot);
        }
        let mut wanted_ctrs: BTreeSet<ContainerId> = seed_containers.clone();
        let mut frontier: Vec<ContainerId> = seed_containers.iter().cloned().collect();

        while let Some(cid) = frontier.pop() {
            if let Some(ctr) = snapshot.containers.get(&cid) {
                for dep in &ctr.dep_order {
                    if wanted_ctrs.insert(dep.container_id.clone()) {
                        frontier.push(dep.container_id.clone());
                    }
                }
                for sid in &ctr.members {
                    if let Some(sv) = snapshot.symbols.get(sid) {
                        for edge in &sv.refs {
                            if let Some(target) = snapshot.symbols.get(&edge.to)
                                && wanted_ctrs.insert(target.container_id.clone())
                            {
                                frontier.push(target.container_id.clone());
                            }
                        }
                    }
                }
            }
        }

        if snapshot.containers.keys().all(|c| wanted_ctrs.contains(c))
            && snapshot
                .symbols
                .values()
                .all(|sv| wanted_ctrs.contains(&sv.container_id))
        {
            return std::borrow::Cow::Borrowed(snapshot);
        }

        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        for cid in &wanted_ctrs {
            if let Some(ctr) = snapshot.containers.get(cid) {
                containers.insert(cid.clone(), ctr.clone());
                for sid in &ctr.members {
                    if let Some(sv) = snapshot.symbols.get(sid) {
                        symbols.insert(sid.clone(), sv.clone());
                    }
                }
            }
        }
        // Also include any live symbols belonging to wanted_ctrs that were newly staged into a container
        for (sid, sv) in &snapshot.symbols {
            if wanted_ctrs.contains(&sv.container_id) {
                symbols.entry(sid.clone()).or_insert_with(|| sv.clone());
            }
        }

        std::borrow::Cow::Owned(Snapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            symbols,
            containers,
        })
    }

    /// Minimal slice for projecting one container: only that container + 1-hop referenced symbols/containers.
    fn slice_for_project(snapshot: &Snapshot, container_id: &ContainerId) -> Snapshot {
        if snapshot.containers.len() <= 64 {
            return snapshot.clone();
        }
        let mut containers = BTreeMap::new();
        let mut symbols = BTreeMap::new();
        if let Some(ctr) = snapshot.containers.get(container_id) {
            containers.insert(container_id.clone(), ctr.clone());
            for dep in &ctr.dep_order {
                if let Some(dctr) = snapshot.containers.get(&dep.container_id) {
                    containers.insert(dep.container_id.clone(), dctr.clone());
                }
            }
        }
        for (sid, sv) in &snapshot.symbols {
            if &sv.container_id == container_id {
                symbols.insert(sid.clone(), sv.clone());
                for edge in &sv.refs {
                    if let Some(target) = snapshot.symbols.get(&edge.to) {
                        symbols.insert(target.symbol_id.clone(), target.clone());
                        if let Some(tctr) = snapshot.containers.get(&target.container_id) {
                            containers.insert(target.container_id.clone(), tctr.clone());
                        }
                    }
                }
            }
        }
        Snapshot {
            snapshot_id: snapshot.snapshot_id.clone(),
            symbols,
            containers,
        }
    }

    /// One JSON-RPC round trip. `params` is serialized straight into the request line (never
    /// through an intermediate `serde_json::Value` tree, which re-allocated every body of a
    /// multi-megabyte snapshot) and written with a single `write_all`.
    fn call<P: Serialize>(&self, method: &str, params: P) -> Result<Value, String> {
        let mut guard = self.pipe.lock().map_err(|_| "adapter mutex poisoned")?;
        let id = guard.next_id;
        guard.next_id += 1;

        let req = RpcRequest { id, method, params };
        let mut line = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
        line.push(b'\n');
        let stdin = guard.stdin.as_mut().ok_or("adapter stdin is closed")?;
        stdin
            .write_all(&line)
            .map_err(|e| format!("adapter write error: {e}"))?;
        stdin
            .flush()
            .map_err(|e| format!("adapter flush error: {e}"))?;

        let mut resp_line = String::new();
        let bytes = guard
            .stdout
            .read_line(&mut resp_line)
            .map_err(|e| format!("adapter read error: {e}"))?;
        if bytes == 0 {
            return Err(format!("adapter EOF while calling `{method}`"));
        }

        let resp: RpcResponse = serde_json::from_str(&resp_line)
            .map_err(|e| format!("invalid adapter JSON response: {e}; raw={resp_line}"))?;
        if !resp.ok {
            return Err(resp.error.unwrap_or_else(|| "unknown adapter error".into()));
        }
        Ok(resp.result.unwrap_or(Value::Null))
    }

    /// Call any sidecar JSON-RPC method directly (methods outside the [`LanguageAdapter`] trait,
    /// e.g. `rename_symbol_body`). Returns the raw `result` value.
    pub fn call_raw(&self, method: &str, params: Value) -> Result<Value, String> {
        self.call(method, params)
    }

    /// Language-aware rename of `old_name` -> `new_name` inside one symbol body (or import line)
    /// via the sidecar's `rename_symbol_body` RPC: only genuine identifier tokens change (never
    /// strings, comments or longer identifiers). Returns `(rewritten body, replacement count)`.
    pub fn rename_symbol_body(
        &self,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, u64), String> {
        let val = self.call(
            "rename_symbol_body",
            json!({
                "body": body,
                "old_name": old_name,
                "new_name": new_name,
                "is_definition": is_definition,
            }),
        )?;
        let new_body = val
            .get("body")
            .and_then(Value::as_str)
            .ok_or_else(|| {
                format!(
                    "adapter `{}` returned an invalid rename_symbol_body reply: {val}",
                    self.language
                )
            })?
            .to_string();
        let replacements = val.get("replacements").and_then(Value::as_u64).unwrap_or(0);
        Ok((new_body, replacements))
    }

    /// One-time import of an existing repository on disk into a SACE `Snapshot`.
    pub fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        let val = self.call("import_repo", json!({ "repo_root": repo_root }))?;
        serde_json::from_value(val).map_err(|e| format!("failed to decode imported snapshot: {e}"))
    }
}

impl LanguageAdapter for StdioAdapter {
    fn language(&self) -> &str {
        &self.language
    }

    fn soundness_mode(&self) -> SoundnessMode {
        self.mode
    }

    fn compute_derived_writes(
        &self,
        snapshot: &Snapshot,
        writes: &BTreeMap<SymbolId, SymbolVersion>,
    ) -> BTreeMap<SymbolId, SymbolVersion> {
        let seeds: BTreeSet<ContainerId> =
            writes.values().map(|sv| sv.container_id.clone()).collect();
        let sliced = Self::slice_closure(snapshot, &seeds);
        let Ok(val) = self.call(
            "compute_derived_writes",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "writes": writes }),
            },
        ) else {
            return BTreeMap::new();
        };
        val.get("derived_writes")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    fn classify_compat(&self, old: &Contract, new: &Contract) -> CompatClass {
        let Ok(val) = self.call("classify_compat", json!({ "old": old, "new": new })) else {
            return CompatClass::Unknown;
        };
        val.get("compat")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or(CompatClass::Unknown)
    }

    fn impacted(&self, snapshot: &Snapshot, target: &SymbolId) -> BTreeSet<SymbolId> {
        if snapshot.containers.len() > 64 {
            // Fast O(N) local scan for direct reverse-refs & structural children, avoiding
            // multi-megabyte JSON serialization on huge monorepos.
            let mut out = BTreeSet::new();
            for sv in snapshot.symbols.values() {
                if !sv.alive {
                    continue;
                }
                if sv
                    .refs
                    .iter()
                    .any(|e| &e.to == target && e.kind != sace_model::EdgeKind::Unresolved)
                    || sv.parent_id.as_ref() == Some(target)
                {
                    out.insert(sv.symbol_id.clone());
                }
            }
            return out;
        }
        let Ok(val) = self.call(
            "impacted",
            SnapshotParams {
                snapshot,
                rest: json!({ "target": target }),
            },
        ) else {
            return BTreeSet::new();
        };
        val.get("impacted")
            .and_then(|v| serde_json::from_value(v.clone()).ok())
            .unwrap_or_default()
    }

    fn validate_scoped(
        &self,
        overlay_snapshot: &Snapshot,
        to_check: &BTreeSet<SymbolId>,
    ) -> Result<(), Vec<Diagnostic>> {
        let mut seeds: BTreeSet<ContainerId> = to_check
            .iter()
            .filter_map(|sid| overlay_snapshot.symbols.get(sid))
            .map(|sv| sv.container_id.clone())
            .collect();
        // Preserve every container drifted from the on-disk import checkout (`sym_ver > 0`, or a
        // newly created empty container), which `CommitEngine` already seeded via
        // `disk_drift_seeds`. Without this, re-slicing a >64-container workspace drops
        // sibling-crate files committed since import that have no direct symbol edge from
        // `to_check`, causing the adapter to compile committed code against stale on-disk files.
        for sv in overlay_snapshot.symbols.values() {
            if sv.sym_ver > 0 {
                seeds.insert(sv.container_id.clone());
            }
        }
        for (cid, ctr) in &overlay_snapshot.containers {
            if ctr.members.is_empty() {
                seeds.insert(cid.clone());
            }
        }
        let sliced = Self::slice_closure(overlay_snapshot, &seeds);
        let to_check_vec: Vec<&String> = to_check.iter().collect();
        match self.call(
            "validate_scoped",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "to_check": to_check_vec }),
            },
        ) {
            Ok(val) => {
                let diags: Vec<Diagnostic> = val
                    .get("diagnostics")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                if diags.is_empty() { Ok(()) } else { Err(diags) }
            }
            Err(msg) => Err(vec![Diagnostic {
                symbol_id: "__adapter__".into(),
                line: 1,
                message: msg,
                suggestion: None,
            }]),
        }
    }

    fn project_container(
        &self,
        snapshot: &Snapshot,
        container_id: &ContainerId,
    ) -> Result<ProjectedContainer, String> {
        let sliced = Self::slice_for_project(snapshot, container_id);
        let val = self.call(
            "project_container",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "container_id": container_id }),
            },
        )?;
        serde_json::from_value(val).map_err(|e| format!("failed to decode projection: {e}"))
    }

    fn analyze_symbol(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<(BTreeSet<DependencyEdge>, Contract), String> {
        self.analyze_symbol_with_doc(overlay_snapshot, symbol)
            .map(|a| (a.refs, a.contract))
    }

    fn analyze_symbol_with_doc(
        &self,
        overlay_snapshot: &Snapshot,
        symbol: &SymbolVersion,
    ) -> Result<SymbolAnalysis, String> {
        #[derive(Deserialize)]
        struct Analysis {
            refs: Vec<DependencyEdge>,
            contract: Contract,
            /// Optional: adapters that do not report docs omit it (stored doc kept).
            #[serde(default)]
            doc: Option<String>,
        }
        let mut seeds = BTreeSet::new();
        seeds.insert(symbol.container_id.clone());
        let mut sliced = Self::slice_closure(overlay_snapshot, &seeds);
        // The engine's probe overlay already carries `symbol`: only copy when it does not.
        if sliced.symbols.get(&symbol.symbol_id) != Some(symbol) {
            sliced
                .to_mut()
                .symbols
                .insert(symbol.symbol_id.clone(), symbol.clone());
        }
        let val = self.call(
            "analyze_symbol",
            SnapshotParams {
                snapshot: &sliced,
                rest: json!({ "symbol_id": symbol.symbol_id }),
            },
        )?;
        // Fail closed: a reply without both fields must never be read as "no edges".
        let a: Analysis = serde_json::from_value(val).map_err(|e| {
            format!(
                "adapter `{}` returned an invalid analyze_symbol reply: {e}",
                self.language
            )
        })?;
        // Re-hash on our side so the contract hash always matches `Contract::new`.
        let contract = Contract::new(a.contract.language, a.contract.surface);
        Ok(SymbolAnalysis {
            refs: a.refs.into_iter().collect(),
            contract,
            doc: a.doc,
        })
    }

    fn parse_symbol(&self, body: &str) -> Result<ParsedSymbol, String> {
        let val = self.call("parse_symbol", json!({ "body": body }))?;
        let mut parsed: ParsedSymbol = serde_json::from_value(val).map_err(|e| {
            format!(
                "adapter `{}` returned an invalid parse_symbol reply: {e}",
                self.language
            )
        })?;
        // Re-hash on our side so the contract hash always matches `Contract::new`.
        parsed.contract = parsed
            .contract
            .map(|c| Contract::new(c.language, c.surface));
        Ok(parsed)
    }

    fn import_repo(&self, repo_root: &str) -> Result<Snapshot, String> {
        Self::import_repo(self, repo_root)
    }

    fn import_files(&self, repo_root: &str, rel_paths: &[String]) -> Result<Snapshot, String> {
        let val = self.call(
            "import_files",
            json!({ "repo_root": repo_root, "files": rel_paths }),
        )?;
        serde_json::from_value(val).map_err(|e| format!("failed to decode imported files: {e}"))
    }

    fn rename_symbol_body(
        &self,
        _language: &str,
        body: &str,
        old_name: &str,
        new_name: &str,
        is_definition: bool,
    ) -> Result<(String, usize), String> {
        let (rewritten, count) =
            Self::rename_symbol_body(self, body, old_name, new_name, is_definition)?;
        Ok((rewritten, usize::try_from(count).unwrap_or(usize::MAX)))
    }

    /// `plan_move_containers {snapshot, moves}`. The WHOLE snapshot is sent (never a closure
    /// slice): callers of a moved container are reverse dependencies anywhere in the repo.
    fn plan_move_containers(
        &self,
        snapshot: &Snapshot,
        moves: &[ContainerMoveRequest],
    ) -> Result<MovePlan, String> {
        let val = self.call(
            "plan_move_containers",
            SnapshotParams {
                snapshot,
                rest: json!({ "moves": moves }),
            },
        )?;
        serde_json::from_value(val).map_err(|e| {
            format!(
                "invalid plan_move_containers reply from `{}`: {e}",
                self.language
            )
        })
    }
}

/// `{ "snapshot": .., <rest> }` RPC params, serialized by reference: the (possibly
/// multi-megabyte) snapshot is written straight to the pipe, never cloned into a `Value`.
#[derive(Serialize)]
struct SnapshotParams<'a> {
    snapshot: &'a Snapshot,
    #[serde(flatten)]
    rest: Value,
}

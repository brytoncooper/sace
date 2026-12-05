//! Glue binding each registry [`RepoHandle`] to the HTTP seams: the MCP Streamable HTTP backend
//! ([`SgpBackend`]) and VM delta bundles ([`DeltaBackend`]).
//!
//! Transaction-id model: MCP `begin_tx` returns the commit engine's `u64` tx id (owned by the MCP
//! session that opened it and authored by its Bearer agent); `GET /v1/repos/{repo}/tx/{tx_id}/delta`
//! addresses that same id. The id is allocated from the repo's crash-durable `SQLite` sequence
//! (`mcp_tx_seq`, never reset) and bound to its `(agent_id, session_id)` in `mcp_txs` together with
//! its staged state, which is persisted before every acknowledged staging call; a restarted (or
//! reopened) handle re-opens every live tx under its own id (Model 20,
//! `models/durable_tx_restart.qnt`).
//!
//! Durable leases: every MCP tx is ALSO a leased row of the repo's [`DurableTxStore`]
//! (`active_txs`, `tx_<hex>` id) linked to the engine tx id ([`LeaseLink`]). Every later tool
//! call carrying that `tx_id` first renews the lease atomically ([`DurableTxStore::heartbeat`]);
//! an expired (or reaped / REST-aborted) lease is refused with [`rpc_code::LEASE_EXPIRED`]
//! (HTTP `410`) even before the reaper runs. `commit` / `abort` close both sides, and
//! [`RepoHandle::reaper_tick`] aborts the engine tx of every lease whose row is gone, so an
//! abandoned MCP session can never keep a snapshot pinned or a repo handle busy forever.
//!
//! Commits: unless `RegistryConfig::two_phase_max_symbols` is `0`, MCP `commit` runs
//! [`RepoCommitter::two_phase_commit_blocking`] — Phase 1 on a pooled compiler worker holding
//! neither the runtime's server lock nor its store mutex (bounded by `max_queue_depth`, beyond
//! which the call is refused with [`rpc_code::OVERLOADED`] / HTTP `429`), so reads and other
//! sessions' edits proceed while a slow validator runs; Phase 2 is serialized under the repo's
//! commit lock and takes the runtime's (single, shared) writer connection only for the CAS.
//! The engine tx is then closed (and unpinned) through the regular `abort` path so `McpServer`
//! state stays authoritative. On this `SqliteStore` every phase is `O(k)` (closure slices and
//! a delta commit, never a full snapshot), so the two-phase path has no repo-size cap.

use crate::AppState;
use crate::auth::AgentClaims;
use crate::compiler_pool::{CompilerPool, RepoCommitter, SharedStore};
use crate::delta::{self, DeltaBackend, DeltaBundle, DeltaError};
use crate::registry::{RegistryError, RepoEntry, RepoHandle};
use crate::request_log::{self, log_wait};
use crate::scheduler::CapacitySignal;
use crate::sgp_http::{
    IdempotencyClaim, IdempotencyLog, SgpBackend, TxBinding, TxBindingState, rpc_code, rpc_error,
};
use crate::tx_store::TxStoreError;
use sace_engine::{Clock, ContainerOps, LanguageAdapter, TxHandle};
use sace_mcp::test_runner::RunTestsCall;
use sace_mcp::tool_registry::ToolDescriptor;
use sace_mcp::{McpServer, SharedDepCache};
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::durable_tx::{McpTxRow, McpTxState};
use serde_json::{Map, Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

mod handle_ops;
mod hot_symbol;
mod presence;
pub(crate) mod queued_tests;
mod rpc_helpers;
mod test_slots;

#[cfg(test)]
mod tests;

use handle_ops::finish_warm_test;
use rpc_helpers::{
    ToolCall, authenticated_tool_reply, call_arguments, commit_failure, detached_reply,
    is_conflict, is_pooled_read, lease_expired_error, mcp_server, no_warnings, overloaded_error,
    phase2_path_name, pool_error_reply, tool_ok, tool_reply, tx_busy_error, with_result_fields,
};
use test_slots::{is_cargo_run, planned_run_is_cargo};

/// Commit retries the engine performs on a Phase 2 CAS race before reporting a conflict (also
/// the two-phase committer's auto-rebase budget).
const MCP_MAX_RETRIES: u32 = 3;

/// Stale-contract warnings delivered per tool response.
const MCP_MAX_WARNINGS: usize = 20;

/// Warning-cursor sessions kept per repo (matches the HTTP transport's session cap).
const MCP_MAX_SESSIONS: usize = 4096;

/// Staged symbol writes allowed in one transaction.
const MCP_MAX_STAGED_PER_TX: usize = 512;

/// Snapshot cache capacity of the MCP runtime's dedicated store connection.
const MCP_STORE_CACHE_CAP: usize = 32;

/// Warning-cursor key of server-internal tool calls (reaper teardown).
const INTERNAL_SESSION: &str = "sace-server-internal";

/// Idle reader servers kept per repo for pooled reads and detached tx calls (more concurrent
/// calls build extra ones on demand and drop them afterwards). Readers are cheap: they share
/// the runtime's ONE dependency-index cache ([`SharedDepCache`]) and hold no tx between calls.
pub const MCP_MAX_IDLE_READERS: usize = 16;

/// Off-lock routing of MCP tools comes from the single tool registry
/// ([`sace_mcp::tool_registry`], issue #215), never from per-host name tables:
///
/// - [`ToolDescriptor::pooled_read`]: read-only tools that run WITHOUT a `tx_id` on the
///   lock-free pooled read path ([`RepoHandle::mcp_pooled_read`]): reader servers over the
///   repo's pooled read-only WAL connections, never the runtime's server lock or writer
///   connection. A write attempted through the read path is refused (`PooledReads`), so a
///   writer registered as a pooled read fails closed, never racing the writer connection.
/// - [`ToolDescriptor::tx_detached_read`]: read-only tools that, WITH a `tx_id`, run detached
///   ([`RepoHandle::mcp_tx_read`]): the open tx is cloned under a microsecond server lock, then
///   the read runs on a pooled reader holding that copy (issue #64).
/// - [`ToolDescriptor::tx_detached_stage`]: staging tools that, WITH a `tx_id`, run detached
///   ([`RepoHandle::mcp_tx_stage`]): Phase 1 marks the tx busy and clones it under a microsecond
///   server lock; Phase 2 stages on a pooled reader holding that copy, holding NO runtime lock
///   and NO writer connection (`run_codegen` runs its generator subprocess here); Phase 3
///   installs the staged copy over the still-open tx and clears the mark in ONE microsecond
///   critical section. Every one of them only READS the store (a write through the detached
///   path is refused by `PooledReads`, failing closed).
fn descriptor(tool: &str) -> ToolDescriptor {
    ToolDescriptor::of(tool)
}

/// Registered tools whose descriptor satisfies `pred`, in registry order.
#[cfg(test)]
fn registered_tools(pred: fn(ToolDescriptor) -> bool) -> Vec<&'static str> {
    sace_mcp::tool_registry::McpTool::ALL
        .iter()
        .filter(|tool| pred(tool.descriptor()))
        .map(|tool| tool.name())
        .collect()
}

/// Non-Cargo `run_tests` commands (`vitest`, `pytest`, `go test`, `sh -c "echo ok"`, ...) of one
/// repo allowed to run at once. They never take a Cargo slot (nor wait for one): this cap only
/// bounds the scratch workspaces and child process trees a burst of them can create.
const MCP_MAX_NON_CARGO_RUNS: usize = 16;

/// Bounded pool of `run_tests` slots `0..capacity` (stdlib `Mutex` + `Condvar`, no `unsafe`):
/// [`Self::acquire`] hands out the LOWEST free index and blocks while every slot is taken; the
/// [`TestSlot`] guard gives its index back on drop (every exit path, panic unwind included),
/// wakes one waiter and raises the shared [`CapacitySignal`] for queued-test dispatchers.
///
/// The pool OWNS its warm-workspace state: a process-unique `workspace_id` naming its slot
/// workspaces and each used slot's [`sace_mcp::test_runner::WarmSlot`] manifest. Both live and
/// die with the pool (no side table keyed by its address), so two pools never share a workspace
/// and a dropped pool leaves nothing behind.
#[derive(Debug)]
pub struct TestSlotPool {
    free: Mutex<BTreeSet<usize>>,
    returned: Condvar,
    capacity: usize,
    workspace_id: u64,
    slots: Mutex<BTreeMap<usize, sace_mcp::test_runner::WarmSlot>>,
    released: Arc<CapacitySignal>,
}

impl TestSlotPool {
    /// A pool of `capacity` slots (`0` behaves as `1`).
    pub fn new(capacity: usize) -> Self {
        /// Monotonic pool id allocator (never reused within the process).
        static NEXT_WORKSPACE_ID: std::sync::atomic::AtomicU64 =
            std::sync::atomic::AtomicU64::new(0);
        let capacity = capacity.max(1);
        Self {
            free: Mutex::new((0..capacity).collect()),
            returned: Condvar::new(),
            capacity,
            workspace_id: NEXT_WORKSPACE_ID.fetch_add(1, Ordering::Relaxed),
            slots: Mutex::new(BTreeMap::new()),
            released: Arc::new(CapacitySignal::default()),
        }
    }

    /// Raise `signal` (normally the lane scheduler's) whenever a slot comes back.
    #[must_use]
    pub fn with_release_signal(mut self, signal: Arc<CapacitySignal>) -> Self {
        self.released = signal;
        self
    }

    /// This pool's process-unique workspace id (`<repo>-pool-<id>` workspace owners).
    pub fn workspace_id(&self) -> u64 {
        self.workspace_id
    }

    /// The warm manifest of slot `index` (created empty on first use).
    fn warm_state(&self, index: usize) -> sace_mcp::test_runner::WarmSlot {
        self.slots
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(index)
            .or_default()
            .clone()
    }

    /// Slots in the pool.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// Slots free right now.
    pub fn available(&self) -> usize {
        self.free_slots().len()
    }

    /// Take the lowest free slot, waiting for one to be returned while all are taken.
    pub fn acquire(&self) -> TestSlot<'_> {
        let mut free = self.free_slots();
        loop {
            if let Some(index) = free.pop_first() {
                return TestSlot { pool: self, index };
            }
            free = self
                .returned
                .wait(free)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn free_slots(&self) -> MutexGuard<'_, BTreeSet<usize>> {
        // The free set is only ever popped or extended: a panicked holder leaves it whole.
        self.free.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// One held slot of a [`TestSlotPool`], returned to it on drop.
#[derive(Debug)]
pub struct TestSlot<'a> {
    pool: &'a TestSlotPool,
    index: usize,
}

impl TestSlot<'_> {
    /// This slot's index (`0..capacity`).
    pub fn index(&self) -> usize {
        self.index
    }
}

impl Drop for TestSlot<'_> {
    fn drop(&mut self) {
        self.pool.free_slots().insert(self.index);
        self.pool.returned.notify_one();
        self.pool.released.notify();
    }
}

/// Private `CARGO_TARGET_DIR` of Cargo `run_tests` slot `index` of the repo at `repo_root`:
/// `<isolated_cargo_target_dir>/slot-<index>`, outside `repo_root` and persistent across runs,
/// so each slot stays warm (incremental) and no two concurrent Cargo runs ever share one.
pub fn slot_target_dir(repo_root: Option<&std::path::Path>, index: usize) -> std::path::PathBuf {
    sace_mcp::test_runner::isolated_cargo_target_dir(repo_root).join(format!("slot-{index}"))
}

/// The durable lease backing one open MCP transaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LeaseLink {
    /// `tx_<hex>` row id in the repo's `active_txs`.
    pub durable_tx_id: String,
    /// Owner (the Bearer agent that ran `begin_tx`).
    pub agent_id: String,
    /// Lease length granted on `begin_tx` and on every heartbeat.
    pub lease_ms: u64,
}

/// Outcome of one [`RepoHandle::reaper_tick`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ReaperTick {
    /// Expired durable leases deleted (and unpinned) by this pass.
    pub leases_reaped: usize,
    /// In-memory MCP engine txs aborted (and unpinned) because their lease row is gone.
    pub mcp_txs_aborted: usize,
    /// Durable leased txs still open after the pass.
    pub live_leases: usize,
}

/// Per-repo MCP runtime: one stateful [`McpServer`] (open txs) plus a dedicated writer
/// connection to the repo DB, because the engine needs `&mut dyn ObjectStore`. Stateful calls
/// serialize on one mutex, mirroring the single-threaded `sace-mcp` model, except a commit's
/// Phase 1 / Phase 2 and a `run_tests` command (planned under the lock, run without it, in a
/// [`TestSlotPool`] slot).
/// Tx-free reads ([`ToolDescriptor::pooled_read`]) take neither: they run in parallel on idle reader
/// servers over the repo's pooled read-only WAL connections.
pub struct McpRuntime {
    repo_id: String,
    inner: Mutex<McpInner>,
    /// The runtime's ONE writer connection, shared by tool calls and the committer's Phase 2:
    /// a second writer connection to the same WAL DB races deferred-transaction upgrades
    /// (`SQLITE_BUSY` "database is locked") under swarm load.
    store: Arc<Mutex<SqliteStore>>,
    /// Slots of Cargo `run_tests` ([`is_cargo_run`]), each held for a whole run (plan +
    /// command), and ONLY by `run_tests`: up to `test_slots_per_repo` Cargo runs overlap, slot
    /// `i` building into its own warm `CARGO_TARGET_DIR` ([`slot_target_dir`]), so concurrent
    /// `cargo test`s of different workspaces never share a target dir (where they would execute
    /// each other's test binaries). Reads, edits and commits never take one.
    cargo_slots: TestSlotPool,
    /// Slots of every other `run_tests` (at most [`MCP_MAX_NON_CARGO_RUNS`] at once): they keep
    /// the default target dir and never wait for a Cargo slot.
    other_slots: TestSlotPool,
    /// Engine tx id -> (durable lease, last known `lease_expires_at_ms`).
    leases: Mutex<BTreeMap<u64, (LeaseLink, u64)>>,
    /// Session key -> that session's stale-contract warning cursor (at most
    /// `MCP_MAX_SESSIONS`, oldest key evicted first). Owned HERE, not by the stateful server,
    /// so pooled reads (no `inner` lock) and stateful calls advance ONE cursor per session:
    /// a stateful call holds its session's slot for the whole call, a pooled read only for its
    /// warnings step. Lock order: `inner` -> `store` -> one slot; the map lock is never held
    /// while a slot is locked.
    cursors: Mutex<BTreeMap<String, Arc<Mutex<sace_mcp::sgp_session::SessionCursor>>>>,
    /// Idle reader servers for pooled reads and detached tx calls (at most
    /// [`MCP_MAX_IDLE_READERS`]; none holds a tx while idle).
    readers: Mutex<Vec<McpServer>>,
    /// ONE read-only dependency-index cache shared by the stateful server and every reader.
    dep_cache: SharedDepCache,
    /// Held for a whole off-lock `export_git`, and ONLY by it: exports of this repo never
    /// interleave their file writes (they used to serialize on `inner`), while every other
    /// call proceeds.
    export_slot: Mutex<()>,
    /// `run_tests` scaffold root, also given to every reader server.
    repo_root: Option<std::path::PathBuf>,
    /// Soft tx-size advisory threshold, also given to every reader server.
    tx_warn_threshold: usize,
    /// Opt-in `gc_sweep` scratch sweep, also given to every reader server.
    scratch_gc: Option<sace_mcp::scratch_gc::ScratchGcConfig>,
    /// Shutdown admission gate of the test target dirs (shared with the server's
    /// `ScratchMaintenance`): every `run_tests` holds a reservation while it may write one.
    test_targets: Arc<crate::scratch_maintenance::TestTargetGate>,
    /// Two-phase committer: Phase 1 on the pool with no runtime / store lock, Phase 2 under its
    /// commit lock + the store mutex only (never the `inner` server lock).
    committer: RepoCommitter,
    clock: Arc<dyn Clock>,
    default_lease_ms: u64,
    /// `commit` via [`RepoCommitter`] unless `0` (debugging). The symbol cap never applies to
    /// this `SqliteStore`: its two-phase commit is `O(k)` end to end.
    two_phase_max_symbols: usize,
    /// Set once a commit saw the repo above `two_phase_max_symbols`: later commits go straight
    /// to the engine's O(k) delta commit (no wasted full-snapshot load).
    large_repo: AtomicBool,
    /// Process-wide lane scheduler (issue #101): every `run_tests` / `commit` / `preview_tx`
    /// holds one of its permits for the whole call (`McpRuntime::with_scheduler`).
    pub(crate) scheduler: Arc<crate::scheduler::LaneScheduler>,
    /// Bounded sliding-window tracker for repeated concurrent write conflicts (#197).
    hot_symbols: Mutex<hot_symbol::HotSymbolTracker>,
}

/// State guarded by [`McpRuntime`]'s mutex.
struct McpInner {
    server: McpServer,
    presence: BTreeMap<u64, TxPresence>,
    /// Engine txs whose commit is in flight: every other call on them is refused until it ends,
    /// so a staged write can never race (and be lost by) a landing commit.
    committing: BTreeSet<u64>,
    /// Engine txs with a detached staging call in flight ([`RepoHandle::mcp_tx_stage`]): a
    /// commit, another staging call or any other mutating call on the SAME tx is refused
    /// ([`TxBusy`]) until it lands, so no staged write is ever lost. `abort` (and the reaper)
    /// still close the tx; the in-flight call then reports `tx not found` and stages nothing.
    mutating: BTreeSet<u64>,
}

impl std::fmt::Debug for McpRuntime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpRuntime")
            .field("committer", &self.committer)
            .field("default_lease_ms", &self.default_lease_ms)
            .finish_non_exhaustive()
    }
}

/// A tx-scoped call refused because the tx is mid-commit (or, for mutating calls, mid-stage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TxBusy;

/// Marks one engine tx as committing; clears the mark on drop (every exit path).
struct CommitGuard<'a> {
    runtime: &'a McpRuntime,
    tx_id: u64,
}

impl Drop for CommitGuard<'_> {
    fn drop(&mut self) {
        self.runtime.lock().committing.remove(&self.tx_id);
    }
}

/// Marks one engine tx as having a detached staging call in flight ([`McpInner::mutating`]).
/// [`Self::land`] clears it together with installing the staged copy; on any other exit
/// (pool overload, panic) the drop clears it. Never dropped while `inner` is held.
struct StageGuard<'a> {
    runtime: &'a McpRuntime,
    tx_id: u64,
    armed: bool,
}

impl StageGuard<'_> {
    /// Install `staged` (the detached copy as the staging call left it) over the still-open tx
    /// and clear the busy mark in ONE critical section. `Err` (`tx not found`) when the tx was
    /// aborted or reaped meanwhile: nothing is staged then.
    fn land(
        mut self,
        staged: Option<TxHandle>,
        containers: Option<BTreeSet<String>>,
        requested: &BTreeSet<&str>,
    ) -> Result<Vec<sace_engine::warnings::InFlightOverlap>, String> {
        let tx_id = self.tx_id;
        let mut inner = self.runtime.lock();
        inner.mutating.remove(&tx_id);
        self.armed = false;
        let gone = || format!("tx not found: {tx_id}");
        let tx = staged.ok_or_else(gone)?;
        let previous = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .ok_or_else(gone)?;
        let mut changed = BTreeSet::new();
        let mut symbol_ids = BTreeSet::new();
        if containers.is_some() {
            for (id, version) in &tx.writes {
                symbol_ids.insert(id.clone());
                if requested.contains(id.as_str()) || previous.writes.get(id) != Some(version) {
                    changed.insert(id.clone());
                }
            }
        }
        inner.server.restore_detached_tx(tx).map_err(|_| gone())?;
        if let Some(containers) = containers
            && let Some(presence) = inner.presence.get_mut(&tx_id)
        {
            presence.symbol_ids = symbol_ids;
            presence.containers = containers;
        }
        Ok(presence::in_flight_overlaps(&inner, tx_id, &changed))
    }
}

impl Drop for StageGuard<'_> {
    fn drop(&mut self) {
        if self.armed {
            self.runtime.lock().mutating.remove(&self.tx_id);
        }
    }
}

/// `(reply, open txs before, open txs after)` of one runtime call.
type Counted = (Option<Value>, usize, usize);

impl McpRuntime {
    /// Open the runtime for `entry`: its own `SqliteStore` connection and a fresh `McpServer`,
    /// plus a two-phase committer (own writer connection) over the repo's `compiler_pool`.
    /// `tx_warn_threshold` is the server's soft tx-size advisory threshold (`0` = off).
    pub fn open(
        entry: &RepoEntry,
        compiler_pool: &CompilerPool,
        guard_adapter: &Arc<dyn LanguageAdapter>,
        clock: &Arc<dyn Clock>,
        default_lease_ms: u64,
        two_phase_max_symbols: usize,
        tx_warn_threshold: usize,
    ) -> Result<Self, RegistryError> {
        let open = |cap: usize| {
            SqliteStore::open(&entry.db_path, cap).map_err(|e| RegistryError::Store {
                repo_id: entry.repo_id.clone(),
                message: e.to_string(),
            })
        };
        let store = Arc::new(Mutex::new(open(MCP_STORE_CACHE_CAP)?));
        let commit_store: SharedStore = store.clone();
        let dep_cache = SharedDepCache::new();
        let server = mcp_server(
            clock,
            entry.repo_root.as_ref(),
            tx_warn_threshold,
            &dep_cache,
        );
        let committer = RepoCommitter::new(
            commit_store,
            compiler_pool.clone(),
            Arc::clone(guard_adapter),
        )
        .with_max_auto_rebases(MCP_MAX_RETRIES)
        .with_max_symbols(Some(two_phase_max_symbols));
        Ok(Self {
            repo_id: entry.repo_id.clone(),
            inner: Mutex::new(McpInner {
                server,
                presence: BTreeMap::new(),
                committing: BTreeSet::new(),
                mutating: BTreeSet::new(),
            }),
            store,
            cargo_slots: TestSlotPool::new(crate::default_test_slots()),
            other_slots: TestSlotPool::new(MCP_MAX_NON_CARGO_RUNS),
            leases: Mutex::new(BTreeMap::new()),
            cursors: Mutex::new(BTreeMap::new()),
            readers: Mutex::new(Vec::new()),
            dep_cache,
            export_slot: Mutex::new(()),
            repo_root: entry.repo_root.clone(),
            tx_warn_threshold,
            scratch_gc: None,
            test_targets: Arc::new(crate::scratch_maintenance::TestTargetGate::new()),
            committer,
            clock: Arc::clone(clock),
            default_lease_ms,
            two_phase_max_symbols,
            large_repo: AtomicBool::new(false),
            scheduler: Arc::new(crate::scheduler::LaneScheduler::unbounded()),
            hot_symbols: Mutex::new(hot_symbol::HotSymbolTracker::default()),
        })
    }

    /// Guard this repo's test target dirs with `gate` (the registry's shutdown gate).
    #[must_use]
    pub fn with_test_targets(
        mut self,
        gate: Arc<crate::scratch_maintenance::TestTargetGate>,
    ) -> Self {
        self.test_targets = gate;
        self
    }

    /// Opt this repo's MCP servers (the stateful one and every reader) in to the `gc_sweep`
    /// scratch sweep; `None` keeps it off.
    #[must_use]
    pub fn with_scratch_gc(
        mut self,
        config: Option<sace_mcp::scratch_gc::ScratchGcConfig>,
    ) -> Self {
        self.inner
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .server
            .set_scratch_gc(config.clone());
        self.scratch_gc = config;
        self
    }

    /// Raise `signal` whenever one of this repo's test slots comes back (the lane scheduler's
    /// [`CapacitySignal`], so queued tests of every repo wake on any released capacity).
    pub(crate) fn attach_capacity_signal(&mut self, signal: &Arc<CapacitySignal>) {
        for pool in [&mut self.cargo_slots, &mut self.other_slots] {
            pool.released = Arc::clone(signal);
        }
    }

    /// Keep shutdown cleanup out of the test target dirs while a test may write them; `None`
    /// once the server is shutting down.
    pub(crate) fn reserve_test_target(
        &self,
    ) -> Option<crate::scratch_maintenance::TestTargetReservation<'_>> {
        self.test_targets.reserve()
    }

    /// Read the repo's per-machine `local.toml` (#142) from `path` on every `run_tests(suite)`.
    #[must_use]
    pub fn with_local_config_path(mut self, path: impl Into<std::path::PathBuf>) -> Self {
        self.inner
            .get_mut()
            .unwrap_or_else(PoisonError::into_inner)
            .server
            .set_local_config_path(path);
        self
    }

    /// The repo's resolved `[bridges.git]` through the one strict resolver (#193,
    /// [`sace_mcp::repo_config::resolve_git_bridge`]): `main`'s `sace.toml` of `store` overlaid by
    /// this repo's `local.toml`.
    pub fn git_bridge_strict(
        &self,
        store: &dyn sace_engine::ObjectStore,
    ) -> Result<sace_mcp::repo_config::GitBridge, String> {
        self.lock().server.git_bridge_strict(store)
    }

    /// The repo's `local.toml` (#142), read now.
    pub fn local_config(&self) -> Result<Option<sace_mcp::repo_config::LocalConfig>, String> {
        self.lock().server.local_config()
    }

    fn lock(&self) -> MutexGuard<'_, McpInner> {
        // Every critical section is a whole `handle_jsonrpc` call; the server stays consistent.
        let started = request_log::now();
        let guard = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        log_wait(&self.repo_id, "repo_runtime_lock", started);
        guard
    }

    fn store_lock(&self) -> MutexGuard<'_, SqliteStore> {
        // Store calls leave the connection consistent (each write is its own SQL transaction).
        let started = request_log::now();
        let guard = self.store.lock().unwrap_or_else(PoisonError::into_inner);
        log_wait(&self.repo_id, "repo_store_lock", started);
        guard
    }

    fn lease_table(&self) -> MutexGuard<'_, BTreeMap<u64, (LeaseLink, u64)>> {
        self.leases.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Handle one JSON-RPC message; also returns the open-tx count before and after it.
    pub fn dispatch_runtime_rpc(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
    ) -> Counted {
        let mut inner = self.lock();
        self.run_locked(&mut inner, adapter, session_key, msg)
    }

    /// Run one message with the server lock held (`inner`) and the store mutex taken inside it
    /// (lock order: `inner` -> `store`; Phase 2 takes only `store`).
    fn run_locked(
        &self,
        inner: &mut McpInner,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
    ) -> Counted {
        self.run_locked_guarded(
            inner,
            adapter,
            session_key,
            msg,
            sace_model::policy::CallerPolicyScope::unrestricted_admin(),
        )
    }

    fn run_locked_guarded(
        &self,
        inner: &mut McpInner,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        scope: sace_model::policy::CallerPolicyScope,
    ) -> Counted {
        let server = &mut inner.server;
        let mut store = self.store_lock();
        let before = server.commit_engine().active_tx_count();
        server.set_caller_policy_scope(scope);
        let reply = self.with_session_cursor(server, session_key, |server| {
            server.handle_jsonrpc(&mut *store, adapter, session_key, msg)
        });
        let after = server.commit_engine().active_tx_count();
        (reply, before, after)
    }

    /// [`Self::handle_jsonrpc`] for a call scoped to `tx_id`, refused while that tx commits or
    /// has a detached staging call in flight (the call may mutate the tx).
    fn handle_tx_jsonrpc(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        tx_id: u64,
    ) -> Result<Counted, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) || inner.mutating.contains(&tx_id) {
            return Err(TxBusy);
        }
        Ok(self.run_locked(&mut inner, adapter, session_key, msg))
    }

    /// [`Self::handle_jsonrpc`] for `abort` of `tx_id`: refused only while that tx commits. An
    /// abort during a detached staging call closes the tx; that call then lands nothing and
    /// reports `tx not found` ([`StageGuard::land`]).
    fn handle_abort_jsonrpc(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        tx_id: u64,
    ) -> Result<Counted, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) {
            return Err(TxBusy);
        }
        Ok(self.run_locked(&mut inner, adapter, session_key, msg))
    }

    /// Phase 1 of a detached tx call: under a microsecond server lock, refuse a busy tx and
    /// clone it (`Ok(None)`: not an open tx). With `stage`, the tx is also marked mutating
    /// until the returned guard lands or drops; a second staging call on it is refused.
    fn detach_tx(
        &self,
        tx_id: u64,
        stage: bool,
    ) -> Result<Option<(TxHandle, Option<StageGuard<'_>>)>, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) || (stage && inner.mutating.contains(&tx_id)) {
            return Err(TxBusy);
        }
        let Some(tx) = inner.server.commit_engine().active_tx(tx_id).cloned() else {
            return Ok(None);
        };
        if stage {
            inner.mutating.insert(tx_id);
        }
        drop(inner);
        // Built only after `inner` is released: its drop locks `inner`.
        let guard = stage.then_some(StageGuard {
            runtime: self,
            tx_id,
            armed: true,
        });
        Ok(Some((tx, guard)))
    }

    /// Mark `tx_id` as committing and snapshot its handle (`Ok(None)`: not an open tx).
    /// Refused while it commits already or has a detached staging call in flight.
    fn begin_commit(&self, tx_id: u64) -> Result<(CommitGuard<'_>, Option<TxHandle>), TxBusy> {
        let mut inner = self.lock();
        if inner.mutating.contains(&tx_id) || !inner.committing.insert(tx_id) {
            return Err(TxBusy);
        }
        let tx = inner.server.commit_engine().active_tx(tx_id).cloned();
        drop(inner);
        Ok((
            CommitGuard {
                runtime: self,
                tx_id,
            },
            tx,
        ))
    }

    /// Clone of open engine tx `tx_id`.
    pub fn tx_snapshot(&self, tx_id: u64) -> Option<TxHandle> {
        self.lock().server.commit_engine().active_tx(tx_id).cloned()
    }

    /// The engine's GC pin key of tx `tx_id`.
    pub fn tx_pin_key(&self, tx_id: u64) -> String {
        self.lock().server.tx_pin_key(tx_id)
    }

    /// Open engine txs right now.
    pub fn open_tx_count(&self) -> usize {
        self.lock().server.commit_engine().active_tx_count()
    }

    /// The durable lease linked to engine tx `tx_id`.
    pub fn lease_of(&self, tx_id: u64) -> Option<LeaseLink> {
        self.lease_table().get(&tx_id).map(|(link, _)| link.clone())
    }

    /// Every `(engine tx id, lease)` link.
    pub fn leases_snapshot(&self) -> Vec<(u64, LeaseLink)> {
        self.lease_table()
            .iter()
            .map(|(id, (link, _))| (*id, link.clone()))
            .collect()
    }

    fn lease_entry(&self, tx_id: u64) -> Option<(LeaseLink, u64)> {
        self.lease_table().get(&tx_id).cloned()
    }

    fn link_lease(&self, tx_id: u64, link: LeaseLink, expires_at_ms: u64) {
        self.lease_table().insert(tx_id, (link, expires_at_ms));
    }

    fn renewed_lease(&self, tx_id: u64, expires_at_ms: u64) {
        if let Some((_, deadline)) = self.lease_table().get_mut(&tx_id) {
            *deadline = expires_at_ms;
        }
    }

    fn unlink_lease(&self, tx_id: u64) -> Option<LeaseLink> {
        self.lease_table().remove(&tx_id).map(|(link, _)| link)
    }

    /// The two-phase committer (Phase 1 pool + serialized Phase 2).
    pub fn committer(&self) -> &RepoCommitter {
        &self.committer
    }

    /// Delta bundle of open MCP transaction `tx_id`, which `agent_id` must own.
    pub fn tx_delta(
        &self,
        adapter: &dyn LanguageAdapter,
        agent_id: &str,
        tx_id: u64,
    ) -> Result<DeltaBundle, DeltaError> {
        let inner = self.lock();
        let tx = inner
            .server
            .commit_engine()
            .active_tx(tx_id)
            .ok_or_else(|| DeltaError::TxNotFound(tx_id.to_string()))?;
        if tx.agent_id != agent_id {
            return Err(DeltaError::Forbidden(format!(
                "tx {tx_id} is not an open transaction of agent `{agent_id}`"
            )));
        }
        let store = self.store_lock();
        delta::compute_tx_delta(
            &*store,
            adapter,
            &tx.base_snapshot_id,
            &tx.writes,
            ContainerOps {
                writes: &tx.container_writes,
                deleted: &tx.deleted_containers,
            },
        )
    }
}

impl McpRuntime {
    fn admit_lane(
        &self,
        lane: crate::scheduler::JobLane,
        class: crate::scheduler::TestClass,
    ) -> Result<crate::scheduler::BudgetPermit, crate::scheduler::AdmissionRejected> {
        let started = request_log::now();
        let permit = self.scheduler().admit_lane(lane, class);
        log_wait(&self.repo_id, "scheduler_lane", started);
        permit
    }

    /// Allow `slots` concurrent Cargo `run_tests` on this repo (`0` behaves as `1`;
    /// `RegistryConfig::test_slots_per_repo`). Call it before the runtime serves any call.
    pub fn with_test_slots(mut self, slots: usize) -> Self {
        let signal = Arc::clone(&self.cargo_slots.released);
        self.cargo_slots = TestSlotPool::new(slots).with_release_signal(signal);
        self
    }

    /// Acquire an exclusive warm workspace. Cargo calls also get the slot's private target.
    fn test_slot(&self, repo_id: &str, is_cargo: bool) -> WarmTestSlot<'_> {
        let pool = if is_cargo {
            &self.cargo_slots
        } else {
            &self.other_slots
        };
        let started = request_log::now();
        let slot = pool.acquire();
        log_wait(repo_id, "test_workspace", started);
        warm_test_slot(self.repo_root.as_deref(), repo_id, is_cargo, slot)
    }

    /// Phase A of a lock-free `run_tests`: validate and plan the run under the server lock and
    /// the store mutex (lock order `inner` -> `store`, as in [`Self::run_locked`]), and return
    /// with BOTH released. The test command therefore never blocks reads, edits or commits of
    /// other sessions on this repo. Refused while `tx_id` is committing.
    fn begin_run_tests(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        args: &Value,
        tx_id: Option<u64>,
    ) -> Result<RunTestsCall, TxBusy> {
        let mut inner = self.lock();
        if tx_id.is_some_and(|id| inner.committing.contains(&id)) {
            return Err(TxBusy);
        }
        let mut store = self.store_lock();
        Ok(
            self.with_session_cursor(&mut inner.server, session_key, |server| {
                server.begin_run_tests(&mut *store, adapter, session_key, args)
            }),
        )
    }
}

impl McpRuntime {
    /// `session_key`'s warning-cursor slot, created (evicting the oldest key at
    /// `MCP_MAX_SESSIONS`, like `McpServer`'s own session table) on first use.
    fn cursor_slot(&self, session_key: &str) -> Arc<Mutex<sace_mcp::sgp_session::SessionCursor>> {
        let mut slots = self.cursors.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(slot) = slots.get(session_key) {
            return Arc::clone(slot);
        }
        if slots.len() >= MCP_MAX_SESSIONS
            && let Some(oldest) = slots.keys().next().cloned()
        {
            slots.remove(&oldest);
        }
        let slot = Arc::new(Mutex::new(sace_mcp::sgp_session::SessionCursor::new(
            MCP_MAX_WARNINGS,
        )));
        slots.insert(session_key.to_string(), Arc::clone(&slot));
        slot
    }

    /// Run `call` on `server` with `session_key`'s cursor attached (and detached again after),
    /// holding that session's slot throughout: the stateful half of the shared-cursor protocol.
    fn with_session_cursor<R>(
        &self,
        server: &mut McpServer,
        session_key: &str,
        call: impl FnOnce(&mut McpServer) -> R,
    ) -> R {
        let slot = self.cursor_slot(session_key);
        // A panicked holder left the cursor whole (it was only being read or replaced).
        let mut cursor = slot.lock().unwrap_or_else(PoisonError::into_inner);
        let attached = std::mem::replace(
            &mut *cursor,
            sace_mcp::sgp_session::SessionCursor::new(MCP_MAX_WARNINGS),
        );
        server.put_warning_cursor(session_key, attached);
        let out = call(server);
        if let Some(detached) = server.take_warning_cursor(session_key) {
            *cursor = detached;
        }
        out
    }

    /// An idle reader server for one pooled read (a new one when every reader is busy).
    fn checkout_reader(&self) -> McpServer {
        let idle = self
            .readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .pop();
        idle.unwrap_or_else(|| {
            mcp_server(
                &self.clock,
                self.repo_root.as_ref(),
                self.tx_warn_threshold,
                &self.dep_cache,
            )
            .with_scratch_gc(self.scratch_gc.clone())
        })
    }

    /// Idle reader servers right now (never above [`MCP_MAX_IDLE_READERS`]).
    pub fn idle_readers(&self) -> usize {
        self.readers
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .len()
    }

    /// The dependency-index cache shared by this runtime's stateful server and every reader.
    pub fn dep_cache(&self) -> &SharedDepCache {
        &self.dep_cache
    }

    /// `true` when every idle reader AND the stateful server share [`Self::dep_cache`].
    pub fn readers_share_dep_cache(&self) -> bool {
        let shared = |server: &McpServer| server.dep_cache().ptr_eq(&self.dep_cache);
        shared(&self.lock().server)
            && self
                .readers
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .iter()
                .all(shared)
    }

    /// The repo's `export_git` slot (one export at a time per repo; see `export_slot`).
    fn export_slot(&self) -> MutexGuard<'_, ()> {
        // Guards no data: a panicked holder leaves nothing inconsistent.
        self.export_slot
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Return `reader` to the idle pool (dropped beyond `MCP_MAX_IDLE_READERS`).
    fn return_reader(&self, reader: McpServer) {
        let mut idle = self.readers.lock().unwrap_or_else(PoisonError::into_inner);
        if idle.len() < MCP_MAX_IDLE_READERS {
            idle.push(reader);
        }
    }
}

impl RepoHandle {
    /// The durable lease of open MCP tx `tx_id`, if any.
    pub fn mcp_lease(&self, tx_id: u64) -> Option<LeaseLink> {
        self.mcp().lease_of(tx_id)
    }

    /// One lease-reaper pass over this repo: reap expired durable leases (releasing their pins,
    /// pruning stale idempotency records) AND abort + unpin the in-memory MCP engine tx of every
    /// lease whose row is gone — reaped now, by an earlier pass / `spawn_reaper_task`, or deleted
    /// over REST. Txs mid-commit are left to their commit and retried next tick.
    pub fn reaper_tick(&self) -> Result<ReaperTick, TxStoreError> {
        // Links first: a link is only ever inserted AFTER its row exists, so every link in this
        // snapshot whose row is missing from the listing below really lost its lease.
        let links = self.mcp().leases_snapshot();
        let reaped = self.tx_store().maintenance_pass_ids()?;
        let live: BTreeSet<String> = self
            .tx_store()
            .list_active(None)?
            .into_iter()
            .map(|meta| meta.tx_id)
            .collect();
        let mut tick = ReaperTick {
            leases_reaped: reaped.len(),
            mcp_txs_aborted: 0,
            live_leases: live.len(),
        };
        for (tx_id, link) in links {
            if live.contains(&link.durable_tx_id) {
                continue;
            }
            let abort = json!({
                "jsonrpc": "2.0",
                "id": 0,
                "method": "tools/call",
                "params": { "name": "abort", "arguments": { "tx_id": tx_id } },
            });
            // Busy = mid-commit: left to that commit, retried next tick. A detached staging
            // call in flight does not hold it back: that call then lands nothing.
            if let Ok(counted) = self.mcp().handle_abort_jsonrpc(
                self.adapter().as_ref(),
                INTERNAL_SESSION,
                &abort,
                tx_id,
            ) {
                let reply = self.apply_counts(counted);
                self.mcp().unlink_lease(tx_id);
                self.close_binding(tx_id, McpTxState::Expired);
                if reply.as_ref().is_some_and(tool_ok) {
                    tick.mcp_txs_aborted += 1;
                }
            }
        }
        Ok(tick)
    }
}

impl SgpBackend for RepoHandle {
    fn handle_jsonrpc(&self, session_key: &str, msg: &Value) -> Option<Value> {
        Self::dispatch_jsonrpc(self, session_key, msg, None, None)
    }

    fn handle_authenticated_jsonrpc(
        &self,
        session_key: &str,
        msg: &Value,
        claims: &AgentClaims,
    ) -> Option<Value> {
        Self::dispatch_jsonrpc(self, session_key, msg, Some(claims), None)
            .map(authenticated_tool_reply)
    }

    fn tx_binding(&self, tx_id: u64) -> Option<TxBinding> {
        let row = Self::mcp_tx_binding(self, tx_id)?;
        let state = match row.state {
            McpTxState::Open | McpTxState::Committing => TxBindingState::Open,
            McpTxState::Committed | McpTxState::Aborted => TxBindingState::Closed,
            McpTxState::Expired => TxBindingState::Expired,
        };
        Some(TxBinding {
            agent_id: row.agent_id,
            session_id: row.session_id,
            ref_name: row.ref_name,
            state,
        })
    }

    fn session_txs(&self, session_id: &str) -> Vec<u64> {
        Self::mcp_session_txs(self, session_id)
    }

    fn idempotency_log(&self) -> Option<&dyn IdempotencyLog> {
        Some(self)
    }

    fn handle_hosted_jsonrpc(
        self: Arc<Self>,
        session_key: &str,
        msg: &Value,
        claims: &AgentClaims,
    ) -> Option<Value> {
        Self::dispatch_jsonrpc(&self, session_key, msg, Some(claims), Some(&self))
            .map(authenticated_tool_reply)
    }
}

/// MCP `Idempotency-Key`s in the repo DB's `idempotency_keys` (Model 20 `idemLog`): a reply
/// recorded before a crash replays after it, and a reservation left pending by a crash keeps
/// answering "in flight" (never re-executed) until the retention prune.
impl IdempotencyLog for RepoHandle {
    fn claim(&self, agent_id: &str, key: &str, fingerprint: &str) -> IdempotencyClaim {
        let now = self.tx_store().now_ms();
        // A briefly busy WAL must not refuse the call outright (503, #296): the reservation
        // gets the same bounded `SQLITE_BUSY` retry as `finish` / `abandon`. The MCP transport
        // claims on a blocking thread, so the backoff never stalls a Tokio worker.
        match retry_busy(|| {
            self.tx_store()
                .store()
                .reserve_idempotency(agent_id, key, fingerprint, now)
        }) {
            Ok(None) => IdempotencyClaim::Fresh,
            Ok(Some(record)) if record.request_hash != fingerprint => IdempotencyClaim::Mismatch,
            Ok(Some(record)) if record.is_pending() => IdempotencyClaim::InFlight,
            Ok(Some(record)) => match serde_json::from_str(&record.response_json) {
                Ok(reply) => IdempotencyClaim::Replay(reply),
                Err(e) => IdempotencyClaim::Unavailable(format!("stored reply unreadable: {e}")),
            },
            Err(e) => IdempotencyClaim::Unavailable(e.to_string()),
        }
    }

    fn finish(&self, agent_id: &str, key: &str, fingerprint: &str, reply: &Value) {
        let reply = reply.to_string();
        if let Err(e) = retry_busy(|| {
            self.tx_store()
                .store_idempotency(agent_id, key, fingerprint, 200, &reply)
        }) {
            // The reservation stays pending: retries answer "in flight", never re-execute.
            eprintln!(
                "sace-server: repo `{}`: recording an idempotent reply failed: {e}",
                self.repo_id()
            );
        }
    }

    fn abandon(&self, agent_id: &str, key: &str, fingerprint: &str) {
        if let Err(e) = retry_busy(|| {
            self.tx_store()
                .store()
                .release_idempotency(agent_id, key, fingerprint)
        }) {
            // A leaked reservation answers "in flight" until the prune.
            eprintln!(
                "sace-server: repo `{}`: releasing an idempotency reservation failed: {e}",
                self.repo_id()
            );
        }
    }
}

/// Attempts of an idempotency-log settlement that keeps hitting `SQLITE_BUSY` (#284).
const IDEMPOTENCY_SETTLE_ATTEMPTS: u32 = 6;

/// Run `op`, retrying a transient `SQLITE_BUSY` with a short bounded backoff (10..160 ms, about
/// 0.3 s in all; #284): a briefly busy WAL must not leave a key `InFlight` (a 409 for every
/// retry) until the retention prune. Any other error, or the last attempt's, is returned.
fn retry_busy<T, E: std::fmt::Display>(mut op: impl FnMut() -> Result<T, E>) -> Result<T, E> {
    let mut attempt = 1;
    loop {
        match op() {
            Err(e)
                if attempt < IDEMPOTENCY_SETTLE_ATTEMPTS
                    && crate::compiler_pool::is_sqlite_busy(&e) =>
            {
                std::thread::sleep(std::time::Duration::from_millis(5 << attempt));
                attempt += 1;
            }
            outcome => return outcome,
        }
    }
}

/// Tracked initial imports kept for `GET /v1/repos/{repo}/import-status`; beyond this the
/// oldest FINISHED entry is evicted (running imports are never evicted).
pub const MAX_TRACKED_IMPORTS: usize = 1024;

/// Lifecycle of one `POST /v1/repos` initial import (`import: true`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportState {
    /// The adapter import runs on the blocking pool; the repo is NOT registered yet.
    Running,
    /// The root `main` commit is written and the repo is registered.
    Succeeded,
    /// The import failed and was rolled back: the repo is not registered and a DB file the
    /// import created was removed.
    Failed,
}

/// What a running import is doing right now (`git_url` imports clone first).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ImportPhase {
    /// `git clone` of the request's `git_url` into the server-managed checkout.
    Cloning,
    /// The language adapters parse the checkout into the symbol graph.
    Importing,
}

/// Counts and root commit of a successful initial import.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImportSummary {
    pub symbols: usize,
    pub containers: usize,
    /// Root commit now at the repo's `main` ref.
    pub commit_id: String,
}

/// One tracked import as reported by `GET /v1/repos/{repo}/import-status`.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ImportStatus {
    pub repo_id: String,
    pub state: ImportState,
    /// Progress of a running `git_url` import ([`ImportPhase`]); absent otherwise.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub phase: Option<ImportPhase>,
    pub started_at_ms: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub finished_at_ms: Option<u64>,
    /// `symbols`, `containers` and `commit_id` once [`ImportState::Succeeded`].
    #[serde(flatten)]
    pub summary: Option<ImportSummary>,
    /// Why the import failed ([`ImportState::Failed`] only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Refusal of [`ImportTracker::begin`]: an import of that repo is already running.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ImportRunning;

/// Per-server status table of initial imports (`running` -> `succeeded` / `failed`), keyed by
/// `repo_id`. At most one import per repo runs at a time ([`Self::begin`] hands out an exclusive
/// [`ImportTicket`]); finished entries stay queryable until evicted ([`MAX_TRACKED_IMPORTS`]).
pub struct ImportTracker {
    clock: Arc<dyn Clock>,
    statuses: Mutex<BTreeMap<String, ImportStatus>>,
}

impl std::fmt::Debug for ImportTracker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ImportTracker")
            .field("tracked", &self.statuses().len())
            .finish_non_exhaustive()
    }
}

impl ImportTracker {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self {
            clock,
            statuses: Mutex::new(BTreeMap::new()),
        }
    }

    fn statuses(&self) -> MutexGuard<'_, BTreeMap<String, ImportStatus>> {
        self.statuses.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Mark `repo_id`'s import `running` and return its exclusive ticket; refused while another
    /// import of `repo_id` is running. A previous finished status of `repo_id` is replaced.
    pub fn begin(self: &Arc<Self>, repo_id: &str) -> Result<ImportTicket, ImportRunning> {
        let mut statuses = self.statuses();
        if statuses
            .get(repo_id)
            .is_some_and(|s| s.state == ImportState::Running)
        {
            return Err(ImportRunning);
        }
        if !statuses.contains_key(repo_id) && statuses.len() >= MAX_TRACKED_IMPORTS {
            let oldest = statuses
                .values()
                .filter(|s| s.state != ImportState::Running)
                .min_by_key(|s| (s.finished_at_ms, s.repo_id.clone()))
                .map(|s| s.repo_id.clone());
            if let Some(oldest) = oldest {
                statuses.remove(&oldest);
            }
        }
        statuses.insert(
            repo_id.to_string(),
            ImportStatus {
                repo_id: repo_id.to_string(),
                state: ImportState::Running,
                phase: None,
                started_at_ms: self.clock.now_ms(),
                finished_at_ms: None,
                summary: None,
                error: None,
            },
        );
        Ok(ImportTicket {
            tracker: Arc::clone(self),
            repo_id: repo_id.to_string(),
            finished: false,
        })
    }

    /// The tracked status of `repo_id`'s latest import, if any.
    pub fn status(&self, repo_id: &str) -> Option<ImportStatus> {
        self.statuses().get(repo_id).cloned()
    }

    /// `true` while an import of `repo_id` is running.
    pub fn is_running(&self, repo_id: &str) -> bool {
        self.statuses()
            .get(repo_id)
            .is_some_and(|s| s.state == ImportState::Running)
    }

    fn set_phase(&self, repo_id: &str, phase: ImportPhase) {
        if let Some(status) = self.statuses().get_mut(repo_id)
            && status.state == ImportState::Running
        {
            status.phase = Some(phase);
        }
    }

    fn finish(&self, repo_id: &str, outcome: Result<ImportSummary, String>) {
        let now = self.clock.now_ms();
        if let Some(status) = self.statuses().get_mut(repo_id) {
            status.finished_at_ms = Some(now);
            status.phase = None;
            match outcome {
                Ok(summary) => {
                    status.state = ImportState::Succeeded;
                    status.summary = Some(summary);
                    status.error = None;
                }
                Err(error) => {
                    status.state = ImportState::Failed;
                    status.summary = None;
                    status.error = Some(error);
                }
            }
        }
    }
}

/// Exclusive claim on one repo's running import. [`Self::finish`] records the outcome; a ticket
/// dropped unfinished (panicking or cancelled import task) records `failed`, so a status can
/// never stick at `running`.
#[derive(Debug)]
pub struct ImportTicket {
    tracker: Arc<ImportTracker>,
    repo_id: String,
    finished: bool,
}

impl ImportTicket {
    pub fn repo_id(&self) -> &str {
        &self.repo_id
    }

    /// Report the running import's current [`ImportPhase`].
    pub fn set_phase(&self, phase: ImportPhase) {
        self.tracker.set_phase(&self.repo_id, phase);
    }

    /// Record the import outcome (`Err` carries the client-facing failure message).
    pub fn finish(mut self, outcome: Result<ImportSummary, String>) {
        self.finished = true;
        self.tracker.finish(&self.repo_id, outcome);
    }
}

impl Drop for ImportTicket {
    fn drop(&mut self) {
        if !self.finished {
            self.tracker.finish(
                &self.repo_id,
                Err("import task ended without reporting an outcome".to_string()),
            );
        }
    }
}

/// Import `repo_root` as `repo_id`'s root `main` commit with the registry's default adapters and
/// register the repo ONLY on success, failing closed (see [`import_fail_closed_with`]).
/// Synchronous (runs the language adapters): call it from the blocking pool.
pub fn import_repo_fail_closed(
    registry: &crate::registry::RepoRegistry,
    repo_id: &str,
    repo_root: &std::path::Path,
    agent_id: &str,
) -> Result<ImportSummary, RegistryError> {
    import_fail_closed_with(registry, repo_id, || {
        registry.import_repo(repo_id, repo_root, agent_id)
    })
}

/// Run `import` (which must register `repo_id` only after writing its root commit) and count the
/// imported graph. On ANY failure the import is rolled back: an entry registered by this import
/// is unregistered and a DB file that did not exist before is removed (with its `-wal` / `-shm`
/// / `-journal` siblings), so a half-written DB is never registered as healthy nor blocks a
/// retry. A repo that was already registered or whose DB pre-existed is never touched.
pub fn import_fail_closed_with(
    registry: &crate::registry::RepoRegistry,
    repo_id: &str,
    import: impl FnOnce() -> Result<crate::registry::ImportOutcome, RegistryError>,
) -> Result<ImportSummary, RegistryError> {
    if registry.get_entry(repo_id).is_some() {
        return Err(RegistryError::AlreadyRegistered(repo_id.to_string()));
    }
    let db_path = registry.db_path_for(repo_id)?;
    let fresh_db = !sqlite_files(&db_path).iter().any(|p| p.exists());
    let result = import().and_then(|outcome| {
        import_summary(&outcome, registry.config().store_cache_cap).map_err(|e| {
            RegistryError::Store {
                repo_id: repo_id.to_string(),
                message: format!("imported graph is unreadable: {e}"),
            }
        })
    });
    if let Err(e) = &result
        && !matches!(e, RegistryError::AlreadyRegistered(_))
    {
        rollback_import(registry, repo_id, &db_path, fresh_db);
    }
    result
}

/// `db_path` and the `SQLite` side files it may own.
fn sqlite_files(db_path: &std::path::Path) -> [std::path::PathBuf; 4] {
    let with_suffix = |suffix: &str| {
        let mut name = db_path.as_os_str().to_os_string();
        name.push(suffix);
        std::path::PathBuf::from(name)
    };
    [
        db_path.to_path_buf(),
        with_suffix("-wal"),
        with_suffix("-shm"),
        with_suffix("-journal"),
    ]
}

fn rollback_import(
    registry: &crate::registry::RepoRegistry,
    repo_id: &str,
    db_path: &std::path::Path,
    fresh_db: bool,
) {
    if registry.get_entry(repo_id).is_some()
        && let Err(e) = registry.unregister_repo(repo_id)
    {
        eprintln!("sace-server: rollback of failed import `{repo_id}` could not unregister: {e}");
    }
    if !fresh_db || registry.get_entry(repo_id).is_some() {
        return;
    }
    for path in sqlite_files(db_path) {
        if let Err(e) = std::fs::remove_file(&path)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "sace-server: rollback of failed import `{repo_id}` could not remove `{}`: {e}",
                path.display()
            );
        }
    }
}

/// Symbol / container counts of `outcome`'s root commit, read on a dedicated connection that is
/// closed before returning (so a rollback can remove the DB file).
fn import_summary(
    outcome: &crate::registry::ImportOutcome,
    cache_cap: usize,
) -> Result<ImportSummary, sace_engine::StoreError> {
    let store = SqliteStore::open(&outcome.entry.db_path, cache_cap.max(1))?;
    let commit = sace_engine::ObjectStore::get_commit(&store, &outcome.commit_id)?;
    let snapshot = sace_engine::ObjectStore::get_snapshot(&store, &commit.snapshot_id)?;
    Ok(ImportSummary {
        symbols: snapshot.symbols.len(),
        containers: snapshot.containers.len(),
        commit_id: outcome.commit_id.clone(),
    })
}

/// Open `repo_id`'s handle, mapping registry failures onto delta HTTP errors.
fn open_handle(state: &AppState, repo_id: &str) -> Result<Arc<RepoHandle>, DeltaError> {
    state.registry.open_or_get(repo_id).map_err(|e| match e {
        RegistryError::NotFound(_) | RegistryError::InvalidRepoId(_) => {
            DeltaError::RepoNotFound(repo_id.to_string())
        }
        other => DeltaError::Internal(other.to_string()),
    })
}

impl DeltaBackend for AppState {
    fn snapshot_delta(
        &self,
        _claims: &AgentClaims,
        repo_id: &str,
        base_snapshot_id: &str,
        target_snapshot_id: &str,
    ) -> Result<DeltaBundle, DeltaError> {
        let handle = open_handle(self, repo_id)?;
        delta::compute_snapshot_delta(
            handle.store().as_ref(),
            handle.adapter().as_ref(),
            base_snapshot_id,
            target_snapshot_id,
        )
    }

    fn tx_delta(
        &self,
        claims: &AgentClaims,
        repo_id: &str,
        tx_id: &str,
    ) -> Result<DeltaBundle, DeltaError> {
        let id: u64 = tx_id
            .parse()
            .map_err(|_| DeltaError::TxNotFound(tx_id.to_string()))?;
        let handle = open_handle(self, repo_id)?;
        handle
            .mcp()
            .tx_delta(handle.adapter().as_ref(), &claims.agent_id, id)
    }
}

/// [`ObjectStore`] view of the repo's shared pooled-reader store for the pooled read path
/// ([`McpServer`] tools take `&mut dyn ObjectStore`). Every read forwards to the inner store (on
/// `SqliteStore`: a pooled read-only WAL connection in its own read transaction, never the
/// runtime's writer) and every write is REFUSED, so the read path can never open a second
/// writer. The impl is generated by [`sace_engine::delegate_object_store!`] from the trait's
/// single method list (#296): EVERY read, defaulted ones included, is forwarded, so a trait
/// method added later can never silently answer with its default here (`runtime_edges_to`
/// defaults to empty, `resolve_git_sha` to `None`) instead of the store's indexed answer.
mod pooled_reads {
    use sace_engine::{ObjectStore, StoreError};

    /// Read-only view of a shared store.
    pub(super) struct PooledReads<'a>(pub(super) &'a dyn ObjectStore);

    fn refused(op: &str) -> StoreError {
        StoreError::Backend(format!("`{op}` refused: the pooled read path is read-only"))
    }

    sace_engine::delegate_object_store! {
        impl ObjectStore for PooledReads<'_> => |this| this.0;
        refuse_writes => refused;

        /// Pins are the writer's: the read path never takes one, so there is none to release.
        fn unpin(&mut self, _pin_id: &str) {}

        /// The read path never sweeps.
        fn gc_sweep(&mut self) -> usize {
            0
        }
    }
}

impl McpRuntime {
    /// Phase 1 of `run_tests(record_runtime_edges: true)` under the server lock and the store
    /// mutex; returns with both released (see [`sace_mcp::runtime_trace`]).
    fn prepare_traced_run(
        &self,
        args: &Value,
    ) -> Result<sace_mcp::runtime_trace::TracedRun, String> {
        let inner = self.lock();
        let mut store = self.store_lock();
        inner.server.prepare_traced_run(&mut *store, args)
    }

    /// Phase 3: map and record the observed edges under the store mutex.
    fn record_traced_run(
        &self,
        outcome: sace_mcp::runtime_trace::TracedOutcome,
        adapter: &dyn LanguageAdapter,
    ) -> Result<Value, String> {
        let _inner = self.lock();
        let mut store = self.store_lock();
        outcome.record(&mut *store, adapter)
    }

    /// Run `call` on this repo's ONE writer connection, under the same `inner` -> `store` lock
    /// order as MCP tool calls, so a server-side writer (REST `git/pull`) never races the
    /// committer with a second writer connection.
    pub fn with_writer_store<R>(&self, call: impl FnOnce(&mut SqliteStore) -> R) -> R {
        let _inner = self.lock();
        let mut store = self.store_lock();
        call(&mut store)
    }
}

/// Durable `(agent, session)` bindings, persist-before-ack staging and crash hydration of MCP
/// txs (Model 20, `models/durable_tx_restart.qnt`; `proofs/SACE/DurableTxRestart.lean`). Every
/// issued `tx_id` has one `mcp_txs` row: its owner `(agent_id, session_id)`, its leased
/// `active_txs` row and the serialized staged tx, written BEFORE the corresponding call is
/// acknowledged and tombstoned (never deleted while live) on commit / abort / expiry.
impl RepoHandle {
    fn durable_now_ms(&self) -> u64 {
        self.mcp().clock.now_ms()
    }

    /// Persist `tx` (serialized staged state and base) into its OPEN `mcp_txs` row. A tx with no
    /// open row (unbound, or closed meanwhile: its lease check refuses it) has nothing to persist.
    fn persist_staged(&self, tx: &TxHandle) -> Result<(), String> {
        let bytes = serde_json::to_vec(tx).map_err(|e| e.to_string())?;
        self.tx_store()
            .store()
            .save_mcp_tx_staged(
                tx.tx_id,
                &tx.base_snapshot_id,
                &bytes,
                self.durable_now_ms(),
            )
            .map(|_| ())
            .map_err(|e| e.to_string())
    }

    /// Bind freshly opened `tx` to `(agent, session_key)` with its (empty) staged state.
    fn bind_mcp_tx(
        &self,
        tx: &TxHandle,
        session_key: &str,
        durable_tx_id: &str,
        lease_ms: u64,
    ) -> Result<(), String> {
        let now = self.durable_now_ms();
        let row = McpTxRow {
            engine_tx_id: tx.tx_id,
            agent_id: tx.agent_id.clone(),
            session_id: session_key.to_string(),
            ref_name: tx.target_ref.clone(),
            base_snapshot_id: tx.base_snapshot_id.clone(),
            durable_tx_id: durable_tx_id.to_string(),
            lease_ms,
            state: McpTxState::Open,
            staged_tx: serde_json::to_vec(tx).map_err(|e| e.to_string())?,
            staged_version: 0,
            created_at_ms: now,
            updated_at_ms: now,
        };
        match self.tx_store().store().insert_mcp_tx(&row) {
            Ok(true) => Ok(()),
            Ok(false) => Err(format!("tx id {} is already bound", tx.tx_id)),
            Err(e) => Err(e.to_string()),
        }
    }

    /// Tombstone `tx_id`'s binding (best effort: logged on failure).
    fn close_binding(&self, tx_id: u64, state: McpTxState) {
        self.mcp().lock().presence.remove(&tx_id);
        if let Err(e) = self
            .tx_store()
            .store()
            .close_mcp_tx(tx_id, state, self.durable_now_ms())
        {
            eprintln!(
                "sace-server: repo `{}`: closing the durable binding of tx {tx_id} failed: {e}",
                self.repo_id()
            );
        } else {
            self.test_queue().close(tx_id);
        }
    }

    /// The durable binding of MCP tx `tx_id` (any state).
    pub fn mcp_tx_binding(&self, tx_id: u64) -> Option<McpTxRow> {
        self.tx_store().store().get_mcp_tx(tx_id).ok().flatten()
    }

    /// Open MCP txs durably bound to `session_id`.
    pub fn mcp_session_txs(&self, session_id: &str) -> Vec<u64> {
        self.tx_store()
            .store()
            .list_mcp_txs(Some(McpTxState::Open))
            .unwrap_or_default()
            .into_iter()
            .filter(|row| row.session_id == session_id)
            .map(|row| row.engine_tx_id)
            .collect()
    }

    /// Crash recovery (a server restart, or an LRU reopen of this handle): re-open every OPEN
    /// durable MCP tx in the fresh runtime under its own id, with exactly its last acknowledged
    /// staged state, its lease link and its base pinned. A tx whose lease is dead (or whose row is
    /// unreadable) is tombstoned `Expired` (every later call answers `410`); a tx that crashed
    /// mid-commit is too, since its commit may have landed (at most one commit per tx). Returns
    /// how many txs were re-opened.
    pub(crate) fn hydrate_mcp_txs(&self) -> Result<usize, TxStoreError> {
        let store = self.tx_store().store();
        let now = self.durable_now_ms();
        // Gates of txs that can never commit again (no live binding row) are dead weight; a
        // live tx's gate survives so its recovered commit fails closed until re-tested.
        store.prune_orphan_tx_test_gates()?;
        for row in store.list_mcp_txs(Some(McpTxState::Committing))? {
            store.close_mcp_tx(row.engine_tx_id, McpTxState::Expired, now)?;
            self.mcp().release_tx_pin(row.engine_tx_id);
            let _ = store.delete_active_tx(&row.durable_tx_id, None);
            eprintln!(
                "sace-server: repo `{}`: tx {} crashed mid-commit; its outcome is unknown, so it \
                 is expired instead of re-opened",
                self.repo_id(),
                row.engine_tx_id
            );
        }
        let mut hydrated = 0;
        for row in store.list_mcp_txs(Some(McpTxState::Open))? {
            let tx_id = row.engine_tx_id;
            if self.mcp().tx_snapshot(tx_id).is_some() {
                continue;
            }
            let lease = store
                .get_active_tx(&row.durable_tx_id)?
                .filter(|lease| lease.lease_expires_at_ms > now);
            let Some(lease) = lease else {
                store.close_mcp_tx(tx_id, McpTxState::Expired, now)?;
                self.mcp().release_tx_pin(tx_id);
                let _ = store.delete_active_tx(&row.durable_tx_id, None);
                continue;
            };
            let reopened = serde_json::from_slice::<TxHandle>(&row.staged_tx)
                .map_err(|e| e.to_string())
                .and_then(|tx| {
                    if tx.tx_id == tx_id && tx.agent_id == row.agent_id {
                        self.mcp().hydrate_tx(tx, &row.session_id)
                    } else {
                        Err("stored tx does not match its binding".to_string())
                    }
                });
            if let Err(e) = reopened {
                eprintln!(
                    "sace-server: repo `{}`: could not re-open tx {tx_id} ({e}); expiring it",
                    self.repo_id()
                );
                store.close_mcp_tx(tx_id, McpTxState::Expired, now)?;
                self.mcp().release_tx_pin(tx_id);
                let _ = store.delete_active_tx(&row.durable_tx_id, None);
                continue;
            }
            self.mcp().link_lease(
                tx_id,
                LeaseLink {
                    durable_tx_id: row.durable_tx_id.clone(),
                    agent_id: row.agent_id.clone(),
                    lease_ms: row.lease_ms,
                },
                lease.lease_expires_at_ms,
            );
            self.tx_opened();
            hydrated += 1;
        }
        Ok(hydrated)
    }
}

/// Crash-durable MCP transactions (Model 20, `models/durable_tx_restart.qnt`): explicit-id
/// `begin_tx`, persist-before-ack staging and crash hydration, each inside ONE critical section
/// of the runtime lock.
impl McpRuntime {
    /// Run a `begin_tx` message so the engine opens exactly `tx_id` (allocated from the repo's
    /// crash-durable sequence): reserve and begin under one hold of the server lock.
    fn begin_with_id(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        tx_id: u64,
        scope: sace_model::policy::CallerPolicyScope,
    ) -> Counted {
        let mut inner = self.lock();
        inner.server.reserve_next_tx_id(tx_id);
        self.run_locked_guarded(&mut inner, adapter, session_key, msg, scope)
    }

    /// [`Self::handle_tx_jsonrpc`] that, when the call succeeds and `tx_id` is still open,
    /// persists the resulting staged tx with `persist` BEFORE the lock is released, i.e. before
    /// the reply is acknowledged (`invAckedStageDurable`). A failed persist restores the tx as it
    /// was and turns the reply into an error: nothing unpersisted is ever acknowledged.
    fn handle_tx_jsonrpc_durable(
        &self,
        adapter: &dyn LanguageAdapter,
        session_key: &str,
        msg: &Value,
        tx_id: u64,
        scope: sace_model::policy::CallerPolicyScope,
        persist: &dyn Fn(&TxHandle) -> Result<(), String>,
    ) -> Result<Counted, TxBusy> {
        let mut inner = self.lock();
        if inner.committing.contains(&tx_id) || inner.mutating.contains(&tx_id) {
            return Err(TxBusy);
        }
        let checkpoint = inner.server.commit_engine().active_tx(tx_id).cloned();
        let (mut reply, before, after) =
            self.run_locked_guarded(&mut inner, adapter, session_key, msg, scope);
        if !reply.as_ref().is_some_and(tool_ok) {
            return Ok((reply, before, after));
        }
        let Some(staged) = inner.server.commit_engine().active_tx(tx_id).cloned() else {
            return Ok((reply, before, after));
        };
        if let Err(e) = persist(&staged) {
            if let Some(checkpoint) = checkpoint {
                // Best effort: a rebase moved the base, so its checkpoint cannot be restored.
                let _restored = inner.server.restore_detached_tx(checkpoint);
            }
            let id = msg.get("id").cloned().unwrap_or(Value::Null);
            let refusal = rpc_error(
                id,
                rpc_code::INTERNAL_ERROR,
                format!(
                    "tx {tx_id}: the staged change could not be persisted, so it was not applied: {e}"
                ),
            );
            return Ok((Some(refusal), before, after));
        }
        if msg["params"]["name"] == "rebase_tx" {
            let siblings = presence::active_sibling_summaries(&inner, tx_id);
            if !siblings.is_empty() {
                let extra = Map::from_iter([("active_siblings".into(), json!(siblings))]);
                reply = reply.map(|reply| with_result_fields(reply, extra));
            }
        }
        Ok((reply, before, after))
    }

    /// Re-open a durable copy of an open tx under its own id after a restart (its base
    /// snapshot is pinned first; an id already open is refused).
    fn hydrate_tx(&self, tx: TxHandle, session_key: &str) -> Result<u64, String> {
        let mut inner = self.lock();
        let mut store = self.store_lock();
        let containers = presence::staged_container_paths(&*store, &tx);
        let presence = presence::tx_presence(&tx, session_key, None, containers);
        let tx_id = inner.server.hydrate_tx(&mut *store, tx)?;
        inner.presence.insert(tx_id, presence);
        Ok(tx_id)
    }

    /// Release the deterministic engine snapshot pin of a tx that was expired during crash
    /// recovery without being re-opened in the engine.
    fn release_tx_pin(&self, tx_id: u64) {
        let inner = self.lock();
        let mut store = self.store_lock();
        sace_engine::ObjectStore::unpin(&mut *store, &inner.server.tx_pin_key(tx_id));
    }
}

/// Stable `run_tests` workspace of slot `index` of repo `repo_id` (root `repo_root`, issue
/// #93): [`slot_workspace_dir_in`] the slot's target-dir base ([`slot_target_dir`]), outside
/// `repo_root`. Every run holding the slot is delta-synced into this SAME path, so the
/// workspace's absolute paths (and with them Cargo's fingerprints of every path dependency) stay
/// stable and builds stay incremental.
pub fn slot_workspace_dir(
    repo_root: Option<&std::path::Path>,
    repo_id: &str,
    index: usize,
) -> std::path::PathBuf {
    slot_workspace_dir_in(
        &sace_mcp::test_runner::isolated_cargo_target_dir(repo_root),
        repo_id,
        std::process::id(),
        index,
    )
}

/// `<base>/w-<sha256(repo id)[..8]>-p<pid>-s<index>` ([`sace_mcp::scratch_gc::slot_workspace_name`]).
/// A slot index is exclusive only within ONE repo of ONE server process, and `base` is shared by
/// every repo when `SACE_CARGO_TARGET_DIR` is set (or when repos share a root, or have none), so
/// the name carries both a hash of the repo id (one path-safe segment whatever the id holds) and
/// the PID: no two repos or processes ever sync into each other's workspace (a restart costs one
/// cold build per slot). The name is compact (issue #282): every projected file path under it
/// counts against Windows' 260-char `MAX_PATH`.
pub fn slot_workspace_dir_in(
    base: &std::path::Path,
    repo_id: &str,
    pid: u32,
    index: usize,
) -> std::path::PathBuf {
    base.join(sace_mcp::scratch_gc::slot_workspace_name(
        repo_id, pid, index,
    ))
}

/// Advisory-only state, published after a durable begin or stage has succeeded.
struct TxPresence {
    session_tag: String,
    branch: String,
    intent: Option<String>,
    symbol_ids: BTreeSet<String>,
    containers: BTreeSet<String>,
}

/// A checked-out workspace and its runner state. Keep the lease across command execution.
struct WarmTestSlot<'a> {
    _lease: TestSlot<'a>,
    workspace: std::path::PathBuf,
    state: sace_mcp::test_runner::WarmSlot,
    cargo_target: Option<std::path::PathBuf>,
}

fn warm_test_slot<'a>(
    root: Option<&std::path::Path>,
    repo_id: &str,
    is_cargo: bool,
    lease: TestSlot<'a>,
) -> WarmTestSlot<'a> {
    let index = lease.index();
    let state = lease.pool.warm_state(index);
    let workspace_owner = format!("{repo_id}-pool-{}", lease.pool.workspace_id());
    WarmTestSlot {
        _lease: lease,
        workspace: slot_workspace_dir(root, &workspace_owner, index),
        state,
        cargo_target: is_cargo.then(|| slot_target_dir(root, index)),
    }
}

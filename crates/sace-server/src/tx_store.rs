//! Durable, lease-backed transaction store & idempotency cache for 1,000+ HTTP agents.
//!
//! Every open HTTP transaction is a row of `SQLite` `active_txs` that owns one GC pin on its base
//! snapshot, so transactions survive reconnects AND server restarts. Leases follow Model 17
//! (`proofs/SACE/NetworkTxServer.lean`): a tx is alive iff `now < lease_expires_at_ms`; once
//! `now >= lease_expires_at_ms` it can no longer be loaded, staged, renewed or committed, and the
//! reaper ([`DurableTxStore::reap_expired`], [`spawn_reaper_task`]) deletes it and releases its
//! pin so a dead VM can never wedge GC.
//!
//! Commit protocol for HTTP handlers: [`DurableTxStore::load_tx`] (owner + lease check) → engine
//! commit → [`DurableTxStore::finish_committed_tx`] (delete row + unpin).

use crate::metrics::ServerMetrics;
use sace_engine::{Clock, ObjectStore, StoreError};
use sace_store_sqlite::SqliteStore;
use sace_store_sqlite::durable_tx::{ActiveTxRow, IdempotencyRecord, TxCasOutcome};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt::Write as _;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Durable metadata for one leased transaction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DurableTxMeta {
    pub tx_id: String,
    pub agent_id: String,
    pub base_snapshot_id: String,
    pub tx_version: u64,
    pub lease_expires_at_ms: u64,
}

/// Lease-backed durable transaction manager (one per repository database).
pub struct DurableTxStore {
    store: Arc<SqliteStore>,
    clock: Arc<dyn Clock>,
    default_lease_ms: u64,
    /// When set, every reaper pass also prunes idempotency records older than this.
    idempotency_ttl_ms: Option<u64>,
    /// Disambiguates `tx_id`s minted in the same millisecond; collisions with ids minted before a
    /// restart are retried (`insert_active_tx` never overwrites).
    nonce: AtomicU64,
}

impl DurableTxStore {
    pub fn new(store: Arc<SqliteStore>, clock: Arc<dyn Clock>, default_lease_ms: u64) -> Self {
        Self {
            store,
            clock,
            default_lease_ms,
            idempotency_ttl_ms: None,
            nonce: AtomicU64::new(0),
        }
    }

    /// Let [`spawn_reaper_task`] also drop idempotency records older than `ttl_ms` (including
    /// reservations stranded by a crash mid-request).
    pub fn with_idempotency_ttl(mut self, ttl_ms: u64) -> Self {
        self.idempotency_ttl_ms = Some(ttl_ms);
        self
    }

    pub fn default_lease_ms(&self) -> u64 {
        self.default_lease_ms
    }

    pub fn store(&self) -> &Arc<SqliteStore> {
        &self.store
    }

    fn deadline(now_ms: u64, lease_ms: u64) -> Result<u64, TxStoreError> {
        if lease_ms == 0 || lease_ms > MAX_LEASE_MS {
            return Err(TxStoreError::InvalidLease(lease_ms));
        }
        now_ms
            .checked_add(lease_ms)
            .ok_or(TxStoreError::InvalidLease(lease_ms))
    }

    fn encode(staged: &serde_json::Value) -> Result<Vec<u8>, TxStoreError> {
        serde_json::to_vec(staged).map_err(|e| TxStoreError::Codec(e.to_string()))
    }

    fn cas_result(
        tx_id: &str,
        expected: Option<u64>,
        outcome: TxCasOutcome,
    ) -> Result<DurableTxMeta, TxStoreError> {
        match outcome {
            TxCasOutcome::Updated(row) => Ok(DurableTxMeta::from_row(&row)),
            TxCasOutcome::NotFound => Err(TxStoreError::NotFound(tx_id.to_string())),
            TxCasOutcome::WrongOwner => Err(TxStoreError::WrongOwner(tx_id.to_string())),
            TxCasOutcome::LeaseExpired {
                lease_expires_at_ms,
            } => Err(TxStoreError::LeaseExpired {
                tx_id: tx_id.to_string(),
                lease_expires_at_ms,
            }),
            TxCasOutcome::VersionMismatch { actual } => Err(TxStoreError::VersionConflict {
                tx_id: tx_id.to_string(),
                expected: expected.unwrap_or(actual),
                actual,
            }),
        }
    }

    /// Open a durable transaction on `base_snapshot_id` for `agent_id`: pins the snapshot and
    /// mints a fresh `tx_<sha256 prefix>` id, atomically (`SqliteStore::insert_active_tx`).
    pub fn begin_tx(
        &self,
        agent_id: &str,
        base_snapshot_id: &str,
        lease_ms: u64,
    ) -> Result<DurableTxMeta, TxStoreError> {
        let now = self.clock.now_ms();
        let lease_expires_at_ms = Self::deadline(now, lease_ms)?;
        if !self.store.has_snapshot(base_snapshot_id) {
            return Err(TxStoreError::SnapshotNotFound(base_snapshot_id.to_string()));
        }
        let staged_json = Self::encode(&serde_json::Value::Null)?;
        for _ in 0..64 {
            let nonce = self.nonce.fetch_add(1, Ordering::Relaxed);
            let row = ActiveTxRow {
                tx_id: derive_tx_id(agent_id, base_snapshot_id, now, nonce),
                agent_id: agent_id.to_string(),
                base_snapshot_id: base_snapshot_id.to_string(),
                tx_version: 0,
                staged_json: staged_json.clone(),
                lease_expires_at_ms,
                created_at_ms: now,
                updated_at_ms: now,
            };
            if self.store.insert_active_tx(&row)? {
                return Ok(DurableTxMeta::from_row(&row));
            }
        }
        Err(TxStoreError::Store(StoreError::Backend(
            "could not mint a unique tx_id after 64 attempts".into(),
        )))
    }

    /// [`Self::begin_tx`] with the configured default lease.
    pub fn begin_tx_default(
        &self,
        agent_id: &str,
        base_snapshot_id: &str,
    ) -> Result<DurableTxMeta, TxStoreError> {
        self.begin_tx(agent_id, base_snapshot_id, self.default_lease_ms)
    }

    /// Renew `tx_id`'s lease to `now + lease_ms`. Rejects another agent's tx and an already
    /// expired lease (heartbeats never revive a dead tx). Does not change `tx_version`.
    pub fn heartbeat(
        &self,
        tx_id: &str,
        agent_id: &str,
        lease_ms: u64,
    ) -> Result<DurableTxMeta, TxStoreError> {
        let now = self.clock.now_ms();
        let deadline = Self::deadline(now, lease_ms)?;
        let outcome = self
            .store
            .extend_active_tx_lease(tx_id, agent_id, deadline, now)?;
        Self::cas_result(tx_id, None, outcome)
    }

    /// Load a live tx owned by `agent_id` (rejects wrong owner and `now >= lease_expires_at_ms`).
    pub fn load_tx(&self, tx_id: &str, agent_id: &str) -> Result<DurableTx, TxStoreError> {
        let now = self.clock.now_ms();
        let row = self
            .store
            .get_active_tx(tx_id)?
            .ok_or_else(|| TxStoreError::NotFound(tx_id.to_string()))?;
        if row.agent_id != agent_id {
            return Err(TxStoreError::WrongOwner(tx_id.to_string()));
        }
        if row.lease_expires_at_ms <= now {
            return Err(TxStoreError::LeaseExpired {
                tx_id: tx_id.to_string(),
                lease_expires_at_ms: row.lease_expires_at_ms,
            });
        }
        let staged = serde_json::from_slice(&row.staged_json)
            .map_err(|e| TxStoreError::Codec(e.to_string()))?;
        Ok(DurableTx {
            meta: DurableTxMeta::from_row(&row),
            staged,
        })
    }

    /// Compare-and-swap the staged payload: succeeds only at `tx_version == expected_version`
    /// on a live lease, and bumps `tx_version` by one.
    pub fn save_staged(
        &self,
        tx_id: &str,
        expected_version: u64,
        staged: &serde_json::Value,
    ) -> Result<DurableTxMeta, TxStoreError> {
        let now = self.clock.now_ms();
        let bytes = Self::encode(staged)?;
        let outcome = self
            .store
            .cas_update_active_tx(tx_id, expected_version, &bytes, now)?;
        Self::cas_result(tx_id, Some(expected_version), outcome)
    }

    /// Abort `agent_id`'s tx: deletes it and releases its snapshot pin (allowed even after the
    /// lease expired; that only does the reaper's work early).
    pub fn abort_tx(&self, tx_id: &str, agent_id: &str) -> Result<DurableTxMeta, TxStoreError> {
        if let Some(row) = self.store.delete_active_tx(tx_id, Some(agent_id))? {
            return Ok(DurableTxMeta::from_row(&row));
        }
        match self.store.get_active_tx(tx_id)? {
            Some(_) => Err(TxStoreError::WrongOwner(tx_id.to_string())),
            None => Err(TxStoreError::NotFound(tx_id.to_string())),
        }
    }

    /// After a successful engine commit: delete the tx and release its snapshot pin.
    pub fn finish_committed_tx(&self, tx_id: &str) -> Result<DurableTxMeta, TxStoreError> {
        self.store
            .delete_active_tx(tx_id, None)?
            .map(|row| DurableTxMeta::from_row(&row))
            .ok_or_else(|| TxStoreError::NotFound(tx_id.to_string()))
    }

    /// Abort every tx with `now >= lease_expires_at_ms` and release all of their pins
    /// atomically. Returns how many were reaped.
    pub fn reap_expired(&self) -> Result<usize, TxStoreError> {
        Ok(self.reap_expired_ids()?.len())
    }

    /// [`Self::reap_expired`] returning the reaped `tx_id`s, so callers can tear down state
    /// linked to them (e.g. the in-memory MCP `CommitEngine` tx of a leased MCP session).
    pub fn reap_expired_ids(&self) -> Result<Vec<String>, TxStoreError> {
        Ok(self
            .store
            .reap_expired_txs(self.clock.now_ms())?
            .into_iter()
            .map(|expired| expired.tx_id)
            .collect())
    }

    /// One reaper pass: [`Self::reap_expired`], then (if configured) prune idempotency records
    /// older than the TTL. Returns how many transactions were reaped.
    pub fn maintenance_pass(&self) -> Result<usize, TxStoreError> {
        Ok(self.maintenance_pass_ids()?.len())
    }

    /// [`Self::maintenance_pass`] returning the reaped `tx_id`s.
    pub fn maintenance_pass_ids(&self) -> Result<Vec<String>, TxStoreError> {
        let reaped = self.reap_expired_ids()?;
        if let Some(ttl_ms) = self.idempotency_ttl_ms {
            self.prune_idempotency(ttl_ms)?;
            // MCP tx tombstones (committed / aborted / expired) past the same retention; the
            // id counter is untouched, so a pruned id is still never reissued.
            let cutoff = self.clock.now_ms().saturating_sub(ttl_ms);
            self.store.prune_closed_mcp_txs(cutoff)?;
        }
        Ok(reaped)
    }

    /// Current time on this store's injected clock (lease math and duration metrics).
    pub fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Every durable tx row (live or expired-but-unreaped), optionally one agent's.
    pub fn list_active(&self, agent_id: Option<&str>) -> Result<Vec<DurableTxMeta>, TxStoreError> {
        Ok(self
            .store
            .list_active_txs(agent_id)?
            .iter()
            .map(DurableTxMeta::from_row)
            .collect())
    }

    fn replay(
        idem_key: &str,
        request_hash: &str,
        record: &IdempotencyRecord,
    ) -> Result<IdempotentResponse, TxStoreError> {
        if record.request_hash != request_hash {
            return Err(TxStoreError::IdempotencyKeyReused(idem_key.to_string()));
        }
        if record.is_pending() {
            return Err(TxStoreError::IdempotencyInFlight(idem_key.to_string()));
        }
        Ok(IdempotentResponse {
            status_code: record.status_code,
            response_json: record.response_json.clone(),
            replayed: true,
        })
    }

    /// The cached response for `(agent_id, idem_key)`, if a request with the same
    /// `request_hash` already completed. A different `request_hash` is
    /// [`TxStoreError::IdempotencyKeyReused`]; a still-running one is
    /// [`TxStoreError::IdempotencyInFlight`].
    pub fn check_idempotency(
        &self,
        agent_id: &str,
        idem_key: &str,
        request_hash: &str,
    ) -> Result<Option<IdempotentResponse>, TxStoreError> {
        self.store
            .check_idempotency(agent_id, idem_key)?
            .map(|r| Self::replay(idem_key, request_hash, &r))
            .transpose()
    }

    /// Record a final response. First writer wins: if another response is already stored for
    /// the key, that one is returned (`replayed = true`) instead.
    pub fn store_idempotency(
        &self,
        agent_id: &str,
        idem_key: &str,
        request_hash: &str,
        status_code: u16,
        response_json: &str,
    ) -> Result<IdempotentResponse, TxStoreError> {
        if !(100..=599).contains(&status_code) {
            return Err(TxStoreError::InvalidStatus(status_code));
        }
        let ours = IdempotencyRecord {
            agent_id: agent_id.to_string(),
            idem_key: idem_key.to_string(),
            request_hash: request_hash.to_string(),
            status_code,
            response_json: response_json.to_string(),
            created_at_ms: self.clock.now_ms(),
        };
        let stored = self.store.record_idempotency(&ours)?;
        if stored.status_code == ours.status_code
            && stored.response_json == ours.response_json
            && stored.request_hash == ours.request_hash
        {
            return Ok(IdempotentResponse {
                status_code,
                response_json: ours.response_json,
                replayed: false,
            });
        }
        Self::replay(idem_key, request_hash, &stored)
    }

    /// Exactly-once execution under an `Idempotency-Key`: the first request reserves the key,
    /// runs `run` and records its `(status, json)`; every later request with the same
    /// `request_hash` gets that cached response without running `run`. If `run` fails, the
    /// reservation is released so a retry can run again. The store lock is NOT held while `run`
    /// executes.
    pub fn lookup_or_run<F, E>(
        &self,
        agent_id: &str,
        idem_key: &str,
        request_hash: &str,
        run: F,
    ) -> Result<IdempotentResponse, E>
    where
        F: FnOnce() -> Result<(u16, String), E>,
        E: From<TxStoreError>,
    {
        let now = self.clock.now_ms();
        let existing = self
            .store
            .reserve_idempotency(agent_id, idem_key, request_hash, now)
            .map_err(TxStoreError::from)?;
        if let Some(record) = existing {
            return Ok(Self::replay(idem_key, request_hash, &record)?);
        }
        match run() {
            // If recording fails the reservation deliberately stays pending: `run` already took
            // effect, so releasing it would let a retry execute the handler a second time.
            // Retries answer 409 until the TTL prune (`with_idempotency_ttl`) drops it.
            Ok((status, body)) => {
                Ok(self.store_idempotency(agent_id, idem_key, request_hash, status, &body)?)
            }
            Err(e) => {
                // Best effort: the handler's own error must win over a cleanup failure, and a
                // leaked reservation only answers 409 until `prune_idempotency` drops it.
                let _ = self
                    .store
                    .release_idempotency(agent_id, idem_key, request_hash);
                Err(e)
            }
        }
    }

    /// Drop idempotency records older than `ttl_ms`. Returns how many were removed.
    pub fn prune_idempotency(&self, ttl_ms: u64) -> Result<usize, TxStoreError> {
        let cutoff = self.clock.now_ms().saturating_sub(ttl_ms);
        Ok(self.store.prune_idempotency(cutoff)?)
    }
}

/// Longest lease one `begin_tx` / `heartbeat` may grant: bounds how long a vanished VM can keep
/// a snapshot pinned.
pub const MAX_LEASE_MS: u64 = 24 * 60 * 60 * 1000;

/// Retention of idempotency records and MCP tx tombstones in a repo DB (pruned by every reaper
/// pass): long enough for any client to retry across a restart, and it also frees an
/// `Idempotency-Key` reservation stranded by a crash mid-request.
pub const DURABLE_RECORD_TTL_MS: u64 = 24 * 60 * 60 * 1000;

impl DurableTxMeta {
    fn from_row(row: &ActiveTxRow) -> Self {
        Self {
            tx_id: row.tx_id.clone(),
            agent_id: row.agent_id.clone(),
            base_snapshot_id: row.base_snapshot_id.clone(),
            tx_version: row.tx_version,
            lease_expires_at_ms: row.lease_expires_at_ms,
        }
    }
}

/// A live transaction: its metadata plus the staged payload saved by [`DurableTxStore::save_staged`].
#[derive(Debug, Clone, PartialEq)]
pub struct DurableTx {
    pub meta: DurableTxMeta,
    pub staged: serde_json::Value,
}

/// A response served under an `Idempotency-Key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdempotentResponse {
    pub status_code: u16,
    pub response_json: String,
    /// `true` when this is the cached response of an earlier request (the handler did not run).
    pub replayed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TxStoreError {
    #[error("transaction not found: {0}")]
    NotFound(String),
    #[error("transaction {0} is owned by another agent")]
    WrongOwner(String),
    #[error("transaction {tx_id} lease expired at {lease_expires_at_ms} ms")]
    LeaseExpired {
        tx_id: String,
        lease_expires_at_ms: u64,
    },
    #[error("transaction {tx_id} version conflict: expected {expected}, actual {actual}")]
    VersionConflict {
        tx_id: String,
        expected: u64,
        actual: u64,
    },
    #[error("invalid lease duration {0} ms (must be 1..={MAX_LEASE_MS})")]
    InvalidLease(u64),
    #[error("base snapshot not found: {0}")]
    SnapshotNotFound(String),
    #[error("idempotency key {0} was already used for a different request")]
    IdempotencyKeyReused(String),
    #[error("idempotency key {0} is still being processed")]
    IdempotencyInFlight(String),
    #[error("invalid HTTP status code {0}")]
    InvalidStatus(u16),
    #[error("staged payload codec error: {0}")]
    Codec(String),
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl TxStoreError {
    /// HTTP status a REST / MCP-over-HTTP handler should answer with.
    pub fn http_status(&self) -> u16 {
        match self {
            Self::NotFound(_) | Self::SnapshotNotFound(_) => 404,
            Self::WrongOwner(_) => 403,
            Self::LeaseExpired { .. } => 410,
            Self::VersionConflict { .. } | Self::IdempotencyInFlight(_) => 409,
            Self::InvalidLease(_) => 400,
            Self::IdempotencyKeyReused(_) => 422,
            Self::InvalidStatus(_) | Self::Codec(_) | Self::Store(_) => 500,
        }
    }
}

impl std::fmt::Debug for DurableTxStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DurableTxStore")
            .field("store", &self.store)
            .field("default_lease_ms", &self.default_lease_ms)
            .field("idempotency_ttl_ms", &self.idempotency_ttl_ms)
            .finish_non_exhaustive()
    }
}

/// `tx_<32 hex>`: SHA-256 prefix over the minting inputs.
fn derive_tx_id(agent_id: &str, base_snapshot_id: &str, now_ms: u64, nonce: u64) -> String {
    let mut h = Sha256::new();
    for part in [agent_id.as_bytes(), base_snapshot_id.as_bytes()] {
        h.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
        h.update(part);
    }
    h.update(now_ms.to_le_bytes());
    h.update(nonce.to_le_bytes());
    let mut id = String::with_capacity(35);
    id.push_str("tx_");
    for b in &h.finalize()[..16] {
        let _ = write!(id, "{b:02x}");
    }
    id
}

/// Stable hash identifying one HTTP request for idempotency (`method`, `path`, raw body).
pub fn hash_request(method: &str, path: &str, body: &[u8]) -> String {
    let mut h = Sha256::new();
    for part in [method.as_bytes(), path.as_bytes(), body] {
        h.update(u64::try_from(part.len()).unwrap_or(u64::MAX).to_le_bytes());
        h.update(part);
    }
    let mut out = String::with_capacity(64);
    for b in h.finalize() {
        let _ = write!(out, "{b:02x}");
    }
    out
}

/// Background lease reaper: every `interval`, abort expired transactions (releasing their pins),
/// add the count to `metrics.leases_reaped_total`, and prune idempotency records past the TTL
/// when one is configured ([`DurableTxStore::maintenance_pass`]). Runs until the handle is
/// aborted.
pub fn spawn_reaper_task(
    store: Arc<DurableTxStore>,
    interval: Duration,
    metrics: Arc<ServerMetrics>,
) -> tokio::task::JoinHandle<()> {
    // `tokio::time::interval` rejects a zero period.
    let period = interval.max(Duration::from_millis(1));
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(period);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            ticker.tick().await;
            let s = Arc::clone(&store);
            match tokio::task::spawn_blocking(move || s.maintenance_pass()).await {
                Ok(Ok(0)) => {}
                Ok(Ok(n)) => {
                    let n = u64::try_from(n).unwrap_or(u64::MAX);
                    metrics.leases_reaped_total.fetch_add(n, Ordering::Relaxed);
                }
                // Transient (e.g. `SQLITE_BUSY`): expired rows stay reapable, retry next tick.
                Ok(Err(e)) => eprintln!("sace-server: lease reaper pass failed: {e}"),
                Err(e) => eprintln!("sace-server: lease reaper task failed: {e}"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sace_engine::SimClock;
    use sace_model::Snapshot;
    use std::collections::BTreeMap;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::AtomicUsize;

    const AGENT: &str = "vm-agent-0001";
    const LEASE: u64 = 10_000;

    /// Unique on-disk `SQLite` file (plus `-wal` / `-shm`), removed on drop.
    struct TempDb(PathBuf);

    impl TempDb {
        fn new(name: &str) -> Self {
            static SEQ: AtomicU64 = AtomicU64::new(0);
            let seq = SEQ.fetch_add(1, Ordering::Relaxed);
            Self(std::env::temp_dir().join(format!(
                "sace-tx-store-{name}-{}-{seq}.db",
                std::process::id()
            )))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            for suffix in ["", "-wal", "-shm"] {
                let mut p = self.0.clone().into_os_string();
                p.push(suffix);
                let _ = std::fs::remove_file(PathBuf::from(p));
            }
        }
    }

    /// Store one unreferenced (no ref points at it) snapshot, so only a pin keeps it alive.
    fn seed_snapshot(db: &TempDb) -> String {
        let mut store = SqliteStore::open(db.path(), 4).unwrap();
        store
            .put_snapshot(Snapshot::from_maps(BTreeMap::new(), BTreeMap::new()))
            .unwrap()
    }

    fn open(db: &TempDb, clock: &Arc<SimClock>) -> DurableTxStore {
        let store = Arc::new(SqliteStore::open(db.path(), 4).unwrap());
        let clock: Arc<dyn Clock> = clock.clone();
        DurableTxStore::new(store, clock, LEASE)
    }

    fn active_pins(db: &TempDb) -> usize {
        SqliteStore::open(db.path(), 4).unwrap().stats().active_pins
    }

    #[test]
    fn tx_survives_server_restart() {
        let db = TempDb::new("restart");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(1_000));
        let staged =
            serde_json::json!({ "writes": [{ "symbol_id": "sym_a", "body": "fn a() {}" }] });

        let meta = {
            let txs = open(&db, &clock);
            let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
            assert!(meta.tx_id.starts_with("tx_") && meta.tx_id.len() == 35);
            assert_eq!(meta.tx_version, 0);
            assert_eq!(meta.lease_expires_at_ms, 1_000 + LEASE);
            let saved = txs.save_staged(&meta.tx_id, 0, &staged).unwrap();
            assert_eq!(saved.tx_version, 1);
            meta
            // `txs` and its `SqliteStore` are dropped here: the "server" is gone.
        };

        clock.advance(LEASE / 2);
        let txs = open(&db, &clock);
        let loaded = txs.load_tx(&meta.tx_id, AGENT).unwrap();
        assert_eq!(loaded.meta.tx_version, 1);
        assert_eq!(loaded.meta.base_snapshot_id, snap);
        assert_eq!(loaded.staged, staged);
        // The lease, the CAS version and the pin all survived the restart.
        let renewed = txs.heartbeat(&meta.tx_id, AGENT, LEASE).unwrap();
        assert_eq!(renewed.lease_expires_at_ms, 1_000 + LEASE / 2 + LEASE);
        assert_eq!(renewed.tx_version, 1, "heartbeat must not bump tx_version");
        assert_eq!(active_pins(&db), 1);
        assert_eq!(txs.list_active(Some(AGENT)).unwrap().len(), 1);
    }

    #[test]
    fn expired_lease_blocks_late_commit_before_reaper_runs() {
        let db = TempDb::new("expiry");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(5_000));
        let txs = open(&db, &clock);
        let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();

        // One millisecond before expiry the tx is alive...
        clock.advance(LEASE - 1);
        txs.load_tx(&meta.tx_id, AGENT).unwrap();
        // ...and at `now == lease_expires_at_ms` it is dead (Model 17: `lease <= now`).
        clock.advance(1);
        let expired = |r: Result<DurableTxMeta, TxStoreError>| {
            assert!(
                matches!(r, Err(TxStoreError::LeaseExpired { lease_expires_at_ms, .. })
                    if lease_expires_at_ms == 5_000 + LEASE),
                "expected LeaseExpired, got {r:?}"
            );
        };
        expired(txs.load_tx(&meta.tx_id, AGENT).map(|t| t.meta));
        expired(txs.save_staged(&meta.tx_id, 0, &serde_json::json!({ "late": true })));
        expired(txs.heartbeat(&meta.tx_id, AGENT, LEASE));
        assert_eq!(
            txs.load_tx(&meta.tx_id, AGENT).unwrap_err().http_status(),
            410
        );

        // The reaper has NOT run: the row is still there, yet nothing above revived or mutated it.
        let rows = txs.list_active(None).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].tx_version, 0);
        assert_eq!(rows[0].lease_expires_at_ms, 5_000 + LEASE);

        assert_eq!(txs.reap_expired().unwrap(), 1);
        assert!(matches!(
            txs.load_tx(&meta.tx_id, AGENT),
            Err(TxStoreError::NotFound(_))
        ));
    }

    #[test]
    fn reaper_releases_pins_so_gc_reclaims_unpinned_snapshot() {
        let db = TempDb::new("gc");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(0));
        let txs = open(&db, &clock);
        let dead = txs.begin_tx("vm-dead", &snap, LEASE).unwrap();
        assert_eq!(active_pins(&db), 1);

        // While the lease lives, GC (on a second connection, as an offline sweeper) keeps it.
        {
            let mut gc = SqliteStore::open(db.path(), 4).unwrap();
            gc.gc_sweep();
            assert!(
                gc.has_snapshot(&snap),
                "pinned base snapshot must survive GC"
            );
        }

        // The VM dies: no heartbeat, the lease runs out, the reaper aborts it.
        clock.advance(LEASE);
        assert_eq!(txs.reap_expired().unwrap(), 1);
        assert_eq!(txs.reap_expired().unwrap(), 0, "reaping is idempotent");
        assert_eq!(
            active_pins(&db),
            0,
            "reaper must release every pin it reaps"
        );
        assert!(matches!(
            txs.abort_tx(&dead.tx_id, "vm-dead"),
            Err(TxStoreError::NotFound(_))
        ));

        let mut gc = SqliteStore::open(db.path(), 4).unwrap();
        assert!(gc.has_snapshot(&snap));
        assert!(gc.gc_sweep() >= 1);
        assert!(
            !gc.has_snapshot(&snap),
            "unpinned snapshot must be reclaimed"
        );
    }

    #[test]
    fn reaper_keeps_live_txs_and_their_pins() {
        let db = TempDb::new("reap-mixed");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(0));
        let txs = open(&db, &clock);
        let short = txs.begin_tx("vm-a", &snap, 1_000).unwrap();
        let long = txs.begin_tx("vm-b", &snap, 50_000).unwrap();
        clock.advance(1_000);
        assert_eq!(txs.reap_expired().unwrap(), 1);
        assert!(matches!(
            txs.load_tx(&short.tx_id, "vm-a"),
            Err(TxStoreError::NotFound(_))
        ));
        txs.load_tx(&long.tx_id, "vm-b").unwrap();
        assert_eq!(active_pins(&db), 1);
        let mut gc = SqliteStore::open(db.path(), 4).unwrap();
        gc.gc_sweep();
        assert!(
            gc.has_snapshot(&snap),
            "live tx's pin must keep its snapshot"
        );
    }

    #[test]
    fn cas_conflict_rejects_concurrent_mutation() {
        let db = TempDb::new("cas");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(0));
        let txs = open(&db, &clock);
        let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
        let tx = txs.load_tx(&meta.tx_id, AGENT).unwrap();

        // Two reconnecting clients both read version 0 and race to save.
        let first = serde_json::json!({ "writer": "first" });
        let second = serde_json::json!({ "writer": "second" });
        assert_eq!(
            txs.save_staged(&meta.tx_id, tx.meta.tx_version, &first)
                .unwrap()
                .tx_version,
            1
        );
        let err = txs
            .save_staged(&meta.tx_id, tx.meta.tx_version, &second)
            .unwrap_err();
        assert_eq!(
            err,
            TxStoreError::VersionConflict {
                tx_id: meta.tx_id.clone(),
                expected: 0,
                actual: 1
            }
        );
        assert_eq!(err.http_status(), 409);
        assert_eq!(txs.load_tx(&meta.tx_id, AGENT).unwrap().staged, first);
        // The loser re-reads and retries at the current version.
        assert_eq!(
            txs.save_staged(&meta.tx_id, 1, &second).unwrap().tx_version,
            2
        );
        assert!(matches!(
            txs.save_staged("tx_missing", 0, &second),
            Err(TxStoreError::NotFound(_))
        ));
    }

    #[test]
    fn owner_checks_on_heartbeat_load_and_abort() {
        let db = TempDb::new("owner");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(0));
        let txs = open(&db, &clock);
        let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
        let wrong = |r: Result<DurableTxMeta, TxStoreError>| {
            assert!(matches!(r, Err(TxStoreError::WrongOwner(_))), "got {r:?}");
        };
        wrong(txs.heartbeat(&meta.tx_id, "intruder", LEASE));
        wrong(txs.load_tx(&meta.tx_id, "intruder").map(|t| t.meta));
        wrong(txs.abort_tx(&meta.tx_id, "intruder"));
        assert_eq!(active_pins(&db), 1, "a rejected abort must not unpin");

        let aborted = txs.abort_tx(&meta.tx_id, AGENT).unwrap();
        assert_eq!(aborted.tx_id, meta.tx_id);
        assert_eq!(active_pins(&db), 0);
        assert!(txs.list_active(None).unwrap().is_empty());
    }

    #[test]
    fn finish_committed_tx_unpins_and_is_single_shot() {
        let db = TempDb::new("finish");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(0));
        let txs = open(&db, &clock);
        let meta = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
        txs.finish_committed_tx(&meta.tx_id).unwrap();
        assert_eq!(active_pins(&db), 0);
        assert!(matches!(
            txs.finish_committed_tx(&meta.tx_id),
            Err(TxStoreError::NotFound(_))
        ));
    }

    #[test]
    fn begin_tx_validates_inputs_and_mints_unique_ids() {
        let db = TempDb::new("begin");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(42));
        let txs = open(&db, &clock);
        assert_eq!(
            txs.begin_tx(AGENT, &snap, 0).unwrap_err(),
            TxStoreError::InvalidLease(0)
        );
        assert_eq!(
            txs.begin_tx(AGENT, &snap, MAX_LEASE_MS + 1).unwrap_err(),
            TxStoreError::InvalidLease(MAX_LEASE_MS + 1)
        );
        assert!(matches!(
            txs.begin_tx(AGENT, "no-such-snapshot", LEASE),
            Err(TxStoreError::SnapshotNotFound(_))
        ));
        assert_eq!(
            txs.begin_tx_default(AGENT, &snap)
                .unwrap()
                .lease_expires_at_ms,
            42 + LEASE
        );

        // Same agent, snapshot and millisecond, even across a restart that resets the nonce:
        // ids never collide and no live tx is overwritten.
        let a = txs.begin_tx(AGENT, &snap, LEASE).unwrap();
        let restarted = open(&db, &clock);
        let b = restarted.begin_tx(AGENT, &snap, LEASE).unwrap();
        assert_ne!(a.tx_id, b.tx_id);
        assert_eq!(restarted.list_active(Some(AGENT)).unwrap().len(), 3);
        assert_eq!(active_pins(&db), 3);
    }

    #[derive(Debug, PartialEq, Eq)]
    enum HandlerError {
        Tx(TxStoreError),
        Boom,
    }

    impl From<TxStoreError> for HandlerError {
        fn from(e: TxStoreError) -> Self {
            Self::Tx(e)
        }
    }

    #[test]
    fn idempotency_returns_cached_response_exactly_once() {
        let db = TempDb::new("idem");
        let clock = Arc::new(SimClock::new(100));
        let runs = AtomicUsize::new(0);
        let hash = hash_request("POST", "/v1/repos/r/txs/tx_1/commit", br#"{"message":"m"}"#);
        let handler = || -> Result<(u16, String), HandlerError> {
            let n = runs.fetch_add(1, Ordering::SeqCst);
            Ok((201, format!(r#"{{"commit_id":"c{n}"}}"#)))
        };

        let first = {
            let txs = open(&db, &clock);
            let first = txs.lookup_or_run(AGENT, "key-1", &hash, handler).unwrap();
            assert!(!first.replayed);
            assert_eq!(first.status_code, 201);
            let again = txs.lookup_or_run(AGENT, "key-1", &hash, handler).unwrap();
            assert!(again.replayed);
            assert_eq!(again.response_json, first.response_json);
            first
        };
        // Retried after a server restart: still the cached response, the handler never reruns.
        let txs = open(&db, &clock);
        let replay = txs.lookup_or_run(AGENT, "key-1", &hash, handler).unwrap();
        assert!(replay.replayed);
        assert_eq!(replay.response_json, first.response_json);
        assert_eq!(
            txs.check_idempotency(AGENT, "key-1", &hash).unwrap(),
            Some(replay.clone())
        );
        assert_eq!(
            runs.load(Ordering::SeqCst),
            1,
            "handler must run exactly once"
        );

        // Same key, different request: rejected without running the handler.
        let other = hash_request("POST", "/v1/repos/r/txs/tx_2/commit", b"{}");
        assert_eq!(
            txs.lookup_or_run(AGENT, "key-1", &other, handler),
            Err(HandlerError::Tx(TxStoreError::IdempotencyKeyReused(
                "key-1".into()
            )))
        );
        // Keys are scoped per agent.
        assert!(
            !txs.lookup_or_run("vm-other", "key-1", &other, handler)
                .unwrap()
                .replayed
        );
        assert_eq!(runs.load(Ordering::SeqCst), 2);

        // A recorded response is first-writer-wins.
        let late = txs
            .store_idempotency(AGENT, "key-1", &hash, 500, r#"{"error":"late"}"#)
            .unwrap();
        assert!(late.replayed);
        assert_eq!(late.response_json, first.response_json);
    }

    #[test]
    fn idempotency_failed_or_in_flight_requests() {
        let db = TempDb::new("idem-fail");
        let clock = Arc::new(SimClock::new(0));
        let txs = open(&db, &clock);
        let hash = hash_request("POST", "/x", b"");

        // A failing handler releases its reservation, so the retry runs.
        assert_eq!(
            txs.lookup_or_run(AGENT, "k", &hash, || Err::<(u16, String), _>(
                HandlerError::Boom
            )),
            Err(HandlerError::Boom)
        );
        assert_eq!(txs.check_idempotency(AGENT, "k", &hash).unwrap(), None);
        let ok = txs
            .lookup_or_run(AGENT, "k", &hash, || {
                Ok::<_, HandlerError>((200, "{}".to_string()))
            })
            .unwrap();
        assert!(!ok.replayed);

        // While the first request is still running, a duplicate gets 409 instead of a rerun.
        let nested = txs
            .lookup_or_run(AGENT, "k2", &hash, || {
                let dup = txs.lookup_or_run(AGENT, "k2", &hash, || {
                    Ok::<_, HandlerError>((200, "dup".to_string()))
                });
                assert_eq!(
                    dup,
                    Err(HandlerError::Tx(TxStoreError::IdempotencyInFlight(
                        "k2".into()
                    )))
                );
                Ok::<_, HandlerError>((202, "original".to_string()))
            })
            .unwrap();
        assert_eq!(nested.response_json, "original");
        assert_eq!(
            txs.store_idempotency(AGENT, "k3", &hash, 0, "{}"),
            Err(TxStoreError::InvalidStatus(0))
        );

        // Pruning drops old records so the key can be reused.
        clock.advance(10_000);
        assert_eq!(txs.prune_idempotency(5_000).unwrap(), 2);
        assert_eq!(txs.check_idempotency(AGENT, "k", &hash).unwrap(), None);
    }

    #[tokio::test]
    async fn background_reaper_task_reaps_dead_vm_leases() {
        let db = TempDb::new("reaper-task");
        let snap = seed_snapshot(&db);
        let clock = Arc::new(SimClock::new(0));
        let txs = Arc::new(open(&db, &clock).with_idempotency_ttl(50));
        let metrics = Arc::new(ServerMetrics::new());
        let hash = hash_request("POST", "/x", b"");
        txs.store_idempotency("vm-dead", "old-key", &hash, 200, "{}")
            .unwrap();
        let dead = txs.begin_tx("vm-dead", &snap, 100).unwrap();
        let live = txs.begin_tx("vm-live", &snap, LEASE).unwrap();
        clock.advance(100);

        let handle = spawn_reaper_task(
            Arc::clone(&txs),
            Duration::from_millis(5),
            Arc::clone(&metrics),
        );
        let mut reaped = 0;
        for _ in 0..400 {
            reaped = metrics.leases_reaped_total.load(Ordering::Relaxed);
            if reaped >= 1 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        handle.abort();
        assert_eq!(reaped, 1);
        assert!(matches!(
            txs.load_tx(&dead.tx_id, "vm-dead"),
            Err(TxStoreError::NotFound(_))
        ));
        txs.load_tx(&live.tx_id, "vm-live").unwrap();
        assert_eq!(active_pins(&db), 1);
        assert_eq!(
            txs.check_idempotency("vm-dead", "old-key", &hash).unwrap(),
            None,
            "reaper pass must prune idempotency records past the TTL"
        );
    }
}

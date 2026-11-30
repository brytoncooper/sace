// -*- mode: Bluespec; -*-

/// SACE Model 5: Memory Efficiency, Bounded RAM Cache & Exact GC Reclamation.
///
/// Verifies that the local SACE server stays strictly memory-bounded regardless of
/// repository size `REPO_SYMS` or commit history length:
///   1. `ramWithinBudget`: Resident RAM (`cache` + tx staging) never exceeds
///      `CACHE_CAP + AGENTS.size() * MAX_STAGED` — independent of `REPO_SYMS` and `MAX_COMMITS`.
///   2. `evictionSafe`: Evicting cold objects from RAM cache never causes a missing read
///      (every ref and active tx base remains durable on `disk`).
///   3. `incrementalAllocBound`: Every commit allocates at most `MAX_STAGED` new symbol blobs,
///      never O(REPO_SYMS) full-repo copies.
///   4. `noLeakedPins`: Idle agents never hold stale GC pins, and after `gcSweep` every
///      surviving disk snapshot is strictly reachable from `refs U active_pins`.
module memory {

  const AGENTS: Set[str]
  const REPO_SYMS: int       // total symbols in repository (e.g. 100 — proves RAM doesn't scale with it!)
  const CACHE_CAP: int       // hard RAM LRU cache ceiling (objects)
  const MAX_STAGED: int      // max staged writes per open tx
  const MAX_COMMITS: int
  const BUG: str             // "none" for real protocol

  type SnapId = int

  type TxMem = {
    active: bool,
    baseSnap: SnapId,
    stagedCount: int,
    ramCost: int,            // real: stagedCount (handle-only); bugClone: REPO_SYMS + stagedCount
  }

  // ── State ────────────────────────────────────────────────────────────────

  var diskSnaps: Set[SnapId]      // durable snapshots in SQLite WAL
  var diskBlobCount: int          // total content-addressed symbol blobs on disk
  var ramCache: Set[SnapId]       // bounded LRU cache in RAM
  var mainRef: SnapId
  var nextSnap: SnapId
  var commits: int
  var tx: str -> TxMem
  var pins: str -> Set[SnapId]
  var justSwept: bool             // true right after gcSweep (checks exact reclamation)

  pure val idleTx: TxMem = { active: false, baseSnap: 0, stagedCount: 0, ramCost: 0 }

  action init = all {
    diskSnaps' = Set(1),
    diskBlobCount' = REPO_SYMS,
    ramCache' = Set(1),
    mainRef' = 1,
    nextSnap' = 2,
    commits' = 0,
    tx' = AGENTS.mapBy(_ => idleTx),
    pins' = AGENTS.mapBy(_ => Set()),
    justSwept' = false,
  }

  /// Helper: insert `sid` into bounded RAM cache (evicting an entry if at capacity).
  pure def cacheInsert(c: Set[SnapId], sid: SnapId): Set[SnapId] =
    if (c.contains(sid)) c
    else if (BUG == "unbounded cache" or c.size() < CACHE_CAP) c.union(Set(sid))
    else {
      // Deterministic eviction of oldest/smallest snapshot id to keep |cache| <= CACHE_CAP
      val victim = c.fold(999999, (m, x) => if (x < m) x else m)
      c.exclude(Set(victim)).union(Set(sid))
    }

  /// Agent begins a transaction (handle-only: stores baseSnapId + GC pin, NOT full repo copy!).
  action beginTx(a: str): bool = {
    val t = tx.get(a)
    val baseRam = if (BUG == "clone full snapshot") REPO_SYMS else 0
    all {
      not(t.active),
      tx' = tx.set(a, { active: true, baseSnap: mainRef, stagedCount: 0, ramCost: baseRam }),
      pins' = pins.set(a, Set(mainRef)),
      ramCache' = cacheInsert(ramCache, mainRef),
      diskSnaps' = diskSnaps, diskBlobCount' = diskBlobCount,
      mainRef' = mainRef, nextSnap' = nextSnap, commits' = commits, justSwept' = false,
    }
  }

  /// Agent stages 1 symbol write inside its open tx (O(1) RAM per staged write).
  action stageWrite(a: str): bool = {
    val t = tx.get(a)
    all {
      t.active,
      t.stagedCount < MAX_STAGED,
      tx' = tx.set(a, { ...t, stagedCount: t.stagedCount + 1, ramCost: t.ramCost + 1 }),
      diskSnaps' = diskSnaps, diskBlobCount' = diskBlobCount, ramCache' = ramCache,
      mainRef' = mainRef, nextSnap' = nextSnap, commits' = commits, pins' = pins, justSwept' = false,
    }
  }

  /// Agent commits its staged writes:
  /// Allocates ONLY `t.stagedCount` new content-addressed symbol blobs (never O(REPO_SYMS)!),
  /// writes new snapshot to disk, updates bounded cache, advances ref, releases tx + pin.
  action commitTx(a: str): bool = {
    val t = tx.get(a)
    val allocBlobs = if (BUG == "copy all blobs on commit") REPO_SYMS else t.stagedCount
    all {
      t.active,
      t.stagedCount > 0,
      commits < MAX_COMMITS,
      diskSnaps' = diskSnaps.union(Set(nextSnap)),
      diskBlobCount' = diskBlobCount + allocBlobs,
      ramCache' = cacheInsert(ramCache, nextSnap),
      mainRef' = nextSnap,
      nextSnap' = nextSnap + 1,
      commits' = commits + 1,
      tx' = tx.set(a, idleTx),
      pins' = pins.set(a, Set()),
      justSwept' = false,
    }
  }

  /// Agent aborts or its session TTL expires: frees staging RAM and releases GC pin.
  action abortOrExpireTx(a: str): bool = {
    val t = tx.get(a)
    all {
      t.active,
      tx' = tx.set(a, idleTx),
      pins' = if (BUG == "leak pin on abort") pins else pins.set(a, Set()),
      diskSnaps' = diskSnaps, diskBlobCount' = diskBlobCount, ramCache' = ramCache,
      mainRef' = mainRef, nextSnap' = nextSnap, commits' = commits, justSwept' = false,
    }
  }

  /// Explicit LRU cache eviction (drops a cold entry from RAM while keeping disk intact).
  action evictCache(sid: SnapId): bool = all {
    ramCache.contains(sid),
    ramCache' = ramCache.exclude(Set(sid)),
    diskSnaps' = diskSnaps, diskBlobCount' = diskBlobCount,
    mainRef' = mainRef, nextSnap' = nextSnap, commits' = commits,
    tx' = tx, pins' = pins, justSwept' = false,
  }

  /// Offline mark-and-sweep GC deletes every unreachable snapshot from disk and RAM cache.
  action gcSweep = {
    val activePins = AGENTS.fold(Set(), (acc, a) => acc.union(pins.get(a)))
    val roots = Set(mainRef).union(activePins)
    val dead = diskSnaps.exclude(roots)
    all {
      dead != Set(),
      diskSnaps' = diskSnaps.intersect(roots),
      ramCache' = ramCache.intersect(roots),
      justSwept' = true,
      diskBlobCount' = diskBlobCount, mainRef' = mainRef, nextSnap' = nextSnap,
      commits' = commits, tx' = tx, pins' = pins,
    }
  }

  action step = {
    nondet a = AGENTS.oneOf()
    nondet sid = 1.to(MAX_COMMITS + 1).oneOf()
    any {
      beginTx(a),
      stageWrite(a),
      commitTx(a),
      abortOrExpireTx(a),
      evictCache(sid),
      gcSweep,
    }
  }

  // ── Memory-Efficiency & Safety Invariants ────────────────────────────────

  val totalTxRam = AGENTS.fold(0, (acc, a) => acc + tx.get(a).ramCost)
  val maxRamBudget = CACHE_CAP + AGENTS.size() * MAX_STAGED

  /// 1. Hard RAM ceiling: resident RAM is strictly <= CACHE_CAP + AGENTS * MAX_STAGED,
  ///    completely independent of REPO_SYMS (100, 1M, etc.) and commit history!
  val ramWithinBudget = ramCache.size() + totalTxRam <= maxRamBudget

  /// 2. Safe eviction & durability: RAM cache is always a subset of disk, and every
  ///    ref + active tx base always exists on disk even after arbitrary RAM evictions.
  val evictionSafe = and {
    ramCache.subseteq(diskSnaps),
    diskSnaps.contains(mainRef),
    AGENTS.forall(a => not(tx.get(a).active) or diskSnaps.contains(tx.get(a).baseSnap)),
  }

  /// 3. O(k) incremental allocation: total stored symbol blobs never exceed
  ///    initial repo size + commits * MAX_STAGED (never O(commits * REPO_SYMS)!).
  val incrementalAllocBound = diskBlobCount <= REPO_SYMS + commits * MAX_STAGED

  /// 4. Zero pin leaks + exact GC reclamation: idle agents hold zero pins, and
  ///    immediately after gcSweep only root snapshots remain on disk.
  val noLeakedPinsAndExactGC = and {
    AGENTS.forall(a => not(tx.get(a).active) implies pins.get(a) == Set()),
    justSwept implies {
      val roots = Set(mainRef).union(AGENTS.fold(Set(), (acc, a) => acc.union(pins.get(a))))
      diskSnaps == roots
    },
  }

  val obsReclaimed = justSwept
}

// ── Configurations ───────────────────────────────────────────────────────────

module real {
  import memory(AGENTS = Set("A", "B"), REPO_SYMS = 100, CACHE_CAP = 2, MAX_STAGED = 2, MAX_COMMITS = 3, BUG = "none").*
}

module bugUnboundedCache {
  import memory(AGENTS = Set("A", "B"), REPO_SYMS = 100, CACHE_CAP = 2, MAX_STAGED = 2, MAX_COMMITS = 3, BUG = "unbounded cache").*
}

module bugCloneFullSnapshot {
  import memory(AGENTS = Set("A", "B"), REPO_SYMS = 100, CACHE_CAP = 2, MAX_STAGED = 2, MAX_COMMITS = 3, BUG = "clone full snapshot").*
}

module bugCopyAllBlobs {
  import memory(AGENTS = Set("A", "B"), REPO_SYMS = 100, CACHE_CAP = 2, MAX_STAGED = 2, MAX_COMMITS = 3, BUG = "copy all blobs on commit").*
}

module bugLeakPinOnAbort {
  import memory(AGENTS = Set("A", "B"), REPO_SYMS = 100, CACHE_CAP = 2, MAX_STAGED = 2, MAX_COMMITS = 3, BUG = "leak pin on abort").*
}

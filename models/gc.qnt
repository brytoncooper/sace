// -*- mode: Bluespec; -*-

/// SACE Model 4: Snapshot Pinning vs. Concurrent Offline GC (spec §5.5).
///
/// Answers:
///   When offline mark-and-sweep GC deletes unreachable snapshots while agents have
///   open transactions (including `rebase_tx`) and commits keep advancing `main`,
///   can an active transaction or ref ever observe a collected (missing) snapshot?
///   And can unpinned old snapshots actually be reclaimed?
module gc {

  const AGENTS: Set[str]
  const MAX_SNAPS: int
  const BUG: str  // "none" for real protocol

  type SnapId = int

  // ── State ────────────────────────────────────────────────────────────────

  var objects: Set[SnapId]       // live snapshots in SQLite `objects`
  var mainRef: SnapId            // current `main` pointer
  var nextSnap: SnapId
  var txBase: str -> SnapId      // 0 = idle; >0 = active tx reading this snapshot
  var pins: str -> Set[SnapId]   // GC pins held per agent (set allows pin-before-unpin on rebase)
  var reclaimed: bool            // true once GC has collected at least one old snapshot

  action init = all {
    objects' = Set(1),
    mainRef' = 1,
    nextSnap' = 2,
    txBase' = AGENTS.mapBy(_ => 0),
    pins' = AGENTS.mapBy(_ => Set()),
    reclaimed' = false,
  }

  /// A commit lands, creating a new snapshot and advancing `main`.
  action landCommit = all {
    nextSnap <= MAX_SNAPS,
    objects' = objects.union(Set(nextSnap)),
    mainRef' = nextSnap,
    nextSnap' = nextSnap + 1,
    txBase' = txBase,
    pins' = pins,
    reclaimed' = reclaimed,
  }

  /// Agent begins a transaction pinned to current `main`.
  action beginTx(a: str): bool = all {
    txBase.get(a) == 0,
    txBase' = txBase.set(a, mainRef),
    pins' = if (BUG == "no tx pin") pins else pins.set(a, Set(mainRef)),
    objects' = objects, mainRef' = mainRef, nextSnap' = nextSnap, reclaimed' = reclaimed,
  }

  /// Step 1 of safe `rebase_tx`: pin new `main` BEFORE releasing old base.
  /// Planted bug unpins old base first, exposing a window for concurrent GC!
  action rebaseStart(a: str): bool = all {
    txBase.get(a) != 0,
    txBase.get(a) != mainRef,
    if (BUG == "unpin before pin on rebase") all {
      pins' = pins.set(a, Set()),
      txBase' = txBase,
    } else all {
      pins' = pins.set(a, pins.get(a).union(Set(mainRef))),
      txBase' = txBase.set(a, mainRef),
    },
    objects' = objects, mainRef' = mainRef, nextSnap' = nextSnap, reclaimed' = reclaimed,
  }

  /// Step 2 of `rebase_tx`: release old pin after base moved (or re-pin in buggy version).
  action rebaseFinish(a: str): bool = all {
    txBase.get(a) != 0,
    pins.get(a).size() > 1 or (BUG == "unpin before pin on rebase" and pins.get(a) == Set()),
    if (BUG == "unpin before pin on rebase") all {
      pins' = pins.set(a, Set(mainRef)),
      txBase' = txBase.set(a, mainRef),
    } else all {
      pins' = pins.set(a, Set(txBase.get(a))),
      txBase' = txBase,
    },
    objects' = objects, mainRef' = mainRef, nextSnap' = nextSnap, reclaimed' = reclaimed,
  }

  /// Agent finishes (commits or aborts) and releases its pin.
  action endTx(a: str): bool = all {
    txBase.get(a) != 0,
    txBase' = txBase.set(a, 0),
    pins' = pins.set(a, Set()),
    objects' = objects, mainRef' = mainRef, nextSnap' = nextSnap, reclaimed' = reclaimed,
  }

  /// Offline mark-and-sweep GC deletes every snapshot not in `refs U pins`.
  action gcSweep = {
    val allPins = AGENTS.fold(Set(), (acc, a) => acc.union(pins.get(a)))
    val roots = Set(mainRef).union(allPins)
    val dead = objects.exclude(roots)
    all {
      dead != Set(),
      objects' = objects.intersect(roots),
      reclaimed' = true,
      mainRef' = mainRef, nextSnap' = nextSnap, txBase' = txBase, pins' = pins,
    }
  }

  action step = {
    nondet a = AGENTS.oneOf()
    any {
      landCommit,
      beginTx(a),
      rebaseStart(a),
      rebaseFinish(a),
      endTx(a),
      gcSweep,
    }
  }

  // ── Safety Invariants ────────────────────────────────────────────────────

  val noDanglingRef = objects.contains(mainRef)

  val noDanglingTxBase = AGENTS.forall(a =>
    txBase.get(a) == 0 or objects.contains(txBase.get(a)))

  val obsReclaimed = reclaimed
}

module real          { import gc(AGENTS = Set("A", "B"), MAX_SNAPS = 4, BUG = "none").* }
module bugNoTxPin    { import gc(AGENTS = Set("A", "B"), MAX_SNAPS = 4, BUG = "no tx pin").* }
module bugUnpinFirst { import gc(AGENTS = Set("A", "B"), MAX_SNAPS = 4, BUG = "unpin before pin on rebase").* }

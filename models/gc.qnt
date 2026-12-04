// -*- mode: Bluespec; -*-

/// SACE Model 4: Snapshot Pinning vs. Concurrent Offline GC (spec §5.5), with named refs
/// and `delete_ref` / `delete_branch` (#7, #27).
///
/// Answers:
///   When offline mark-and-sweep GC deletes unreachable snapshots while agents have
///   open transactions (including `rebase_tx`) on `main` and feature branches, commits keep
///   advancing those refs, and branches are created and deleted, can an active transaction
///   or ref ever observe a collected (missing) snapshot? Can an open transaction ever target
///   a ref that no longer exists, or can `main` ever be deleted? And do snapshots that only a
///   deleted branch reached actually become reclaimable?
module gc {

  const AGENTS: Set[str]
  const REFS: Set[str]     // every ref name that may ever exist; must contain "main"
  const MAX_SNAPS: int
  const BUG: str           // "none" for real protocol

  type SnapId = int

  pure val MAIN = "main"

  // ── State ────────────────────────────────────────────────────────────────

  var objects: Set[SnapId]       // live snapshots in SQLite `objects`
  var refs: str -> SnapId        // partial ref map: keys are exactly the refs that exist
  var nextSnap: SnapId
  var txBase: str -> SnapId      // 0 = idle; >0 = active tx reading this snapshot
  var txRef: str -> str          // "" = idle; otherwise the ref the open tx targets
  var pins: str -> Set[SnapId]   // GC pins held per agent (set allows pin-before-unpin on rebase)
  var reclaimed: bool            // true once GC has collected at least one old snapshot
  var lastDeleted: SnapId        // head snapshot of the most recently deleted ref (0 = none)
  var postSweep: bool            // true in the state right after a `gcSweep`

  /// The GC root set: every ref head plus every pinned snapshot.
  def isRoot(s: SnapId): bool =
    refs.keys().exists(r => refs.get(r) == s) or AGENTS.exists(a => pins.get(a).contains(s))

  action init = all {
    objects' = Set(1),
    refs' = Map(MAIN -> 1),
    nextSnap' = 2,
    txBase' = AGENTS.mapBy(_ => 0),
    txRef' = AGENTS.mapBy(_ => ""),
    pins' = AGENTS.mapBy(_ => Set()),
    reclaimed' = false,
    lastDeleted' = 0,
    postSweep' = false,
  }

  /// A commit lands on existing ref `r`, creating a new snapshot and advancing `r` (CAS).
  action landCommit(r: str): bool = all {
    refs.keys().contains(r),
    nextSnap <= MAX_SNAPS,
    objects' = objects.union(Set(nextSnap)),
    refs' = refs.set(r, nextSnap),
    nextSnap' = nextSnap + 1,
    txBase' = txBase, txRef' = txRef, pins' = pins, reclaimed' = reclaimed,
    lastDeleted' = lastDeleted, postSweep' = false,
  }

  /// `create_branch(r, from_ref: src)`: a new ref sharing `src`'s head snapshot.
  action createRef(r: str, src: str): bool = all {
    not(refs.keys().contains(r)),
    refs.keys().contains(src),
    refs' = refs.put(r, refs.get(src)),
    objects' = objects, nextSnap' = nextSnap, txBase' = txBase, txRef' = txRef, pins' = pins,
    reclaimed' = reclaimed, lastDeleted' = lastDeleted, postSweep' = false,
  }

  /// `delete_ref` / `delete_branch` (`CommitEngine::delete_ref`, the single engine-level guard,
  /// #256): refuses `main` and any ref an open transaction targets.
  /// Planted bugs skip one guard each.
  action deleteRef(r: str): bool = all {
    refs.keys().contains(r),
    r != MAIN or BUG == "delete main",
    AGENTS.forall(a => txRef.get(a) != r) or BUG == "delete ref with open tx",
    refs' = refs.keys().exclude(Set(r)).mapBy(k => refs.get(k)),
    lastDeleted' = refs.get(r),
    objects' = objects, nextSnap' = nextSnap, txBase' = txBase, txRef' = txRef, pins' = pins,
    reclaimed' = reclaimed, postSweep' = false,
  }

  /// Agent begins a transaction on existing ref `r`, pinned to `r`'s head.
  action beginTx(a: str, r: str): bool = all {
    txBase.get(a) == 0,
    refs.keys().contains(r),
    txBase' = txBase.set(a, refs.get(r)),
    txRef' = txRef.set(a, r),
    pins' = if (BUG == "no tx pin") pins else pins.set(a, Set(refs.get(r))),
    objects' = objects, refs' = refs, nextSnap' = nextSnap, reclaimed' = reclaimed,
    lastDeleted' = lastDeleted, postSweep' = false,
  }

  /// Step 1 of safe `rebase_tx`: pin the target ref's new head BEFORE releasing the old base.
  /// Planted bug unpins old base first, exposing a window for concurrent GC!
  action rebaseStart(a: str): bool = {
    val r = txRef.get(a)
    all {
      txBase.get(a) != 0,
      refs.keys().contains(r),
      txBase.get(a) != refs.get(r),
      if (BUG == "unpin before pin on rebase") all {
        pins' = pins.set(a, Set()),
        txBase' = txBase,
      } else all {
        pins' = pins.set(a, pins.get(a).union(Set(refs.get(r)))),
        txBase' = txBase.set(a, refs.get(r)),
      },
      objects' = objects, refs' = refs, nextSnap' = nextSnap, txRef' = txRef,
      reclaimed' = reclaimed, lastDeleted' = lastDeleted, postSweep' = false,
    }
  }

  /// Step 2 of `rebase_tx`: release old pin after base moved (or re-pin in buggy version).
  action rebaseFinish(a: str): bool = {
    val r = txRef.get(a)
    all {
      txBase.get(a) != 0,
      refs.keys().contains(r),
      pins.get(a).size() > 1 or (BUG == "unpin before pin on rebase" and pins.get(a) == Set()),
      if (BUG == "unpin before pin on rebase") all {
        pins' = pins.set(a, Set(refs.get(r))),
        txBase' = txBase.set(a, refs.get(r)),
      } else all {
        pins' = pins.set(a, Set(txBase.get(a))),
        txBase' = txBase,
      },
      objects' = objects, refs' = refs, nextSnap' = nextSnap, txRef' = txRef,
      reclaimed' = reclaimed, lastDeleted' = lastDeleted, postSweep' = false,
    }
  }

  /// Agent finishes (commits or aborts) and releases its pin.
  action endTx(a: str): bool = all {
    txBase.get(a) != 0,
    txBase' = txBase.set(a, 0),
    txRef' = txRef.set(a, ""),
    pins' = pins.set(a, Set()),
    objects' = objects, refs' = refs, nextSnap' = nextSnap, reclaimed' = reclaimed,
    lastDeleted' = lastDeleted, postSweep' = false,
  }

  /// Offline mark-and-sweep GC deletes every snapshot not in `refs U pins`.
  action gcSweep = {
    val dead = objects.filter(s => not(isRoot(s)))
    all {
      dead != Set(),
      objects' = objects.exclude(dead),
      reclaimed' = true,
      postSweep' = true,
      refs' = refs, nextSnap' = nextSnap, txBase' = txBase, txRef' = txRef, pins' = pins,
      lastDeleted' = lastDeleted,
    }
  }

  action step = {
    nondet a = AGENTS.oneOf()
    nondet r = REFS.oneOf()
    nondet src = REFS.oneOf()
    any {
      landCommit(r),
      createRef(r, src),
      deleteRef(r),
      beginTx(a, r),
      rebaseStart(a),
      rebaseFinish(a),
      endTx(a),
      gcSweep,
    }
  }

  // ── Safety Invariants ────────────────────────────────────────────────────

  /// Every existing ref points to a live snapshot.
  val noDanglingRef = refs.keys().forall(r => objects.contains(refs.get(r)))

  val noDanglingTxBase = AGENTS.forall(a =>
    txBase.get(a) == 0 or objects.contains(txBase.get(a)))

  /// Every open transaction's target ref exists (`delete_ref` refuses a ref with an open tx).
  /// Pins alone keep `noDanglingTxBase` true even when the guard is skipped, so this is the
  /// invariant that catches `bugDeleteRefWithOpenTx`.
  val openTxTargetRefExists = AGENTS.forall(a =>
    txBase.get(a) == 0 or refs.keys().contains(txRef.get(a)))

  /// The protected default ref always exists.
  val mainExists = refs.keys().contains(MAIN)

  /// Conditional reclaimability: right after a sweep, no non-root snapshot survives. In
  /// particular a deleted ref's head is gone unless it stays live through another ref or a
  /// pin (delta-parent / overlay-base liveness is Model 7's concern, `delta.qnt`).
  val sweepReclaimsNonRoots = postSweep implies objects.forall(s => isRoot(s))

  val deletedHeadReclaimable =
    (postSweep and lastDeleted != 0 and not(isRoot(lastDeleted)))
      implies not(objects.contains(lastDeleted))

  val refSafety = noDanglingRef and noDanglingTxBase and openTxTargetRefExists and mainExists

  val obsReclaimed = reclaimed

  /// Witness: a deleted branch's head snapshot is actually reclaimed by `gc_sweep`.
  val obsDeletedBranchReclaimed =
    postSweep and lastDeleted != 0 and not(objects.contains(lastDeleted))
}

module real          { import gc(AGENTS = Set("A", "B"), REFS = Set("main", "f1", "f2"), MAX_SNAPS = 4, BUG = "none").* }
module bugNoTxPin    { import gc(AGENTS = Set("A", "B"), REFS = Set("main", "f1", "f2"), MAX_SNAPS = 4, BUG = "no tx pin").* }
module bugUnpinFirst { import gc(AGENTS = Set("A", "B"), REFS = Set("main", "f1", "f2"), MAX_SNAPS = 4, BUG = "unpin before pin on rebase").* }

module bugDeleteRefWithOpenTx {
  import gc(AGENTS = Set("A", "B"), REFS = Set("main", "f1", "f2"), MAX_SNAPS = 4, BUG = "delete ref with open tx").*
}

module bugDeleteMain {
  import gc(AGENTS = Set("A", "B"), REFS = Set("main", "f1", "f2"), MAX_SNAPS = 4, BUG = "delete main").*
}

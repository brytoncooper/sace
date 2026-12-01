// -*- mode: Bluespec; -*-

/// SACE Model: Pre-commit bisecting group commit (issues #98, #102; the `main` commit queue of
/// `sace-server`).
///
/// Several ORTHOGONAL pending transactions target `main`. Each tx writes a symbol set, carries the
/// `baseSeq` of `main` it was staged against, and has a hidden ground-truth validity: it may be
/// individually invalid (a syntax / type error, `BAD`), and two specific txs may be mutually
/// incompatible although each is valid alone (`INCOMPAT`, e.g. a caller and a callee changing
/// the same contract in opposite directions). Instead of validating and committing every tx alone,
/// the server group-commits:
///
///   formBatch : the MVCC pre-filter picks 1..=K pending txs whose write-sets are pairwise
///               disjoint and none of which is stale (no symbol it writes was committed on `main`
///               after its `baseSeq`); the batch is ordered linearly (TX_LIST order). Only one
///               batch is in flight at a time (the queue drains before the next one forms).
///   rebase    : a stale pending tx is rebased by its agent onto the current `main`.
///   process   : the head of the work queue is merged into an EPHEMERAL speculative snapshot
///               (`main` does NOT move) and `validate(main ++ batch)` runs:
///                 valid          -> ALL its txs land on `main` atomically, one commit record each,
///                                   in linear order;
///                 invalid, n = 1 -> the tx is rejected, `main` unchanged;
///                 invalid, n > 1 -> bisect: the left half and the right half are enqueued in
///                                   front of the queue; each half is validated against `main`
///                                   AS IT IS when that half is processed (after the left half
///                                   landed, the right half re-validates on the new `main`).
///
/// Invariants (all exhaustive via TLC on `gcb_real`):
///   invNeverCommitsInvalid       : no individually invalid tx and no mutually incompatible pair
///                                  is ever on `main`.
///   invNoReverts                 : `main` only grows: the longest `main` ever published is a
///                                  prefix of the current `main` (no slot is ever rewritten), and
///                                  each tx owns at most one commit record.
///   invNoLostUpdates             : no committed tx overwrote a write to one of its symbols that
///                                  landed on `main` after its `baseSeq` (an unseen concurrent write).
///   invValidNotDroppedByBadPeer  : a rejected tx is individually invalid or incompatible with a
///                                  tx already on `main`: a valid, non-conflicting tx is never
///                                  rejected just because it shared a batch with a bad peer.
///   invAll                       : the conjunction of the four.
///
/// Reachability witnesses (TLC: `quint verify --main gcb_real --invariants notObs... --backend tlc`
/// -> [violation] = reached; the `notObs*` vals below negate each witness):
///   obsBatchLandedMulti, obsBisectIsolatedBadAndLandedGood, obsPairwiseConflictIsolated,
///   obsStaleRebasedLanded.
///
/// Planted bugs (each a TLC [violation] of its target invariant):
///   gcb_bug_commit_before_validate          `main` advances optimistically BEFORE validation and
///                                           is truncated when validation fails
///                                           (invNeverCommitsInvalid, invNoReverts)
///   gcb_bug_reject_whole_batch              a failed batch is rejected whole instead of bisected
///                                           (invValidNotDroppedByBadPeer)
///   gcb_bug_skip_recheck_after_left_commit  the right half validates against the pre-left
///                                           snapshot instead of the new `main`
///                                           (invNeverCommitsInvalid: incompatible pair lands)
///
/// Size: txs {a, b, c, d, e}; a writes {x}, b {y}, c {z}, d {x}, e {w} (d overlaps a: never
/// co-batched with it, and goes stale once a lands); c is individually invalid; (a, b) is a hidden
/// incompatible pair; K = 4 (so a full batch bisects twice: [a, b, c, e] -> [a, b] | [c, e]).
module group_commit_bisect {

  const TX_LIST: List[str]           // all txs, in the linear order batches are committed in
  const WRITES: str -> Set[str]      // write-set of each tx
  const BAD: Set[str]                // individually invalid txs (ground truth, hidden)
  const INCOMPAT: Set[(str, str)]    // mutually incompatible pairs (ground truth, hidden)
  const K: int                       // maximum batch size
  const BUG: str                     // "none" for the real protocol

  /// A work item of the group-commit queue: a (sub-)batch, the length of `main` when it was
  /// enqueued (what a buggy implementation validates against), and whether `main` was already
  /// advanced speculatively with it (bug only).
  type Item = { txs: List[str], snap: int, spec: bool }

  // ── State ────────────────────────────────────────────────────────────────

  var status: str -> str          // "pending" | "batched" | "committed" | "rejected"
  var baseSeq: str -> int         // length of `main` the tx was staged / rebased against
  var main: List[str]             // `main`'s commit records, one per landed tx, in order
  var queue: List[Item]           // the in-flight batch and its pending bisected halves
  var mainHighWater: List[str]    // ghost: the longest `main` ever published
  var lastBatch: Set[str]         // ghost: txs of the most recently formed batch
  var landedMulti: bool           // ghost: a batch of >= 2 txs landed in one validated step

  // ── Helpers ──────────────────────────────────────────────────────────────

  pure def elems(l: List[str]): Set[str] = l.indices().map(i => l[i])

  pure val TXS = elems(TX_LIST)

  pure def incompat(t: str, u: str): bool = INCOMPAT.contains((t, u)) or INCOMPAT.contains((u, t))

  pure def disjoint(t: str, u: str): bool = WRITES.get(t).intersect(WRITES.get(u)) == Set()

  /// A symbol `t` writes was committed on `m` after `t`'s base: committing `t` would silently
  /// overwrite a write it never saw.
  def isStale(t: str, m: List[str]): bool =
    m.indices().exists(i => i >= baseSeq.get(t) and not(disjoint(t, m[i])))

  /// `validate(base ++ batch)` on the ephemeral merged snapshot: every tx is individually valid,
  /// not stale against `base`, and compatible with every other tx of the merged snapshot.
  def mergedValid(base: List[str], batch: List[str]): bool = {
    val bs = elems(batch)
    val merged = elems(base).union(bs)
    bs.forall(t => all {
      not(BAD.contains(t)),
      not(isStale(t, base)),
      merged.forall(u => u == t or not(incompat(t, u))),
    })
  }

  /// Every write to `main` goes through here so the high-water ghost tracks the longest `main`.
  action setMain(m: List[str]): bool = all {
    main' = m,
    mainHighWater' = if (m.length() >= mainHighWater.length()) m else mainHighWater,
  }

  action init = all {
    status' = TXS.mapBy(_ => "pending"),
    baseSeq' = TXS.mapBy(_ => 0),
    main' = [],
    queue' = [],
    mainHighWater' = [],
    lastBatch' = Set(),
    landedMulti' = false,
  }

  // ── Actions ──────────────────────────────────────────────────────────────

  /// Group-commit batching with the MVCC pre-filter: pairwise disjoint write-sets, no stale tx.
  action formBatch(s: Set[str]): bool = all {
    queue == [],
    s.size() >= 1,
    s.size() <= K,
    s.forall(t => status.get(t) == "pending" and not(isStale(t, main))),
    s.forall(t => s.forall(u => t == u or disjoint(t, u))),
    status' = TXS.mapBy(t => if (s.contains(t)) "batched" else status.get(t)),
    baseSeq' = baseSeq,
    main' = main, mainHighWater' = mainHighWater,
    queue' = [{ txs: TX_LIST.select(t => s.contains(t)), snap: main.length(), spec: false }],
    lastBatch' = s,
    landedMulti' = landedMulti,
  }

  /// The agent of a stale pending tx rebases it onto the current `main`.
  action rebase(t: str): bool = all {
    status.get(t) == "pending",
    isStale(t, main),
    status' = status,
    baseSeq' = baseSeq.set(t, main.length()),
    main' = main, mainHighWater' = mainHighWater, queue' = queue,
    lastBatch' = lastBatch, landedMulti' = landedMulti,
  }

  /// Validate the head work item on an ephemeral merged snapshot, then land / reject / bisect it.
  action process: bool = all {
    queue.length() > 0,
    val work = queue.head()
    val rest = queue.tail()
    val n = work.txs.length()
    val its = elems(work.txs)
    if (BUG == "commit_before_validate" and not(work.spec)) all {
      // Planted bug: `main` advances optimistically BEFORE validation runs.
      setMain(main.concat(work.txs)),
      queue' = [{ ...work, spec: true }].concat(rest),
      status' = status, baseSeq' = baseSeq,
      lastBatch' = lastBatch, landedMulti' = landedMulti,
    } else {
      // `main` without the item (only differs from `main` under the speculative bug).
      val pre = if (work.spec) main.slice(0, main.length() - n) else main
      // Real: the CURRENT `main`. Planted bug: the snapshot taken when the item was enqueued
      // (for a right half: `main` BEFORE its left half landed).
      val base = if (BUG == "skip_recheck_after_left_commit") pre.slice(0, work.snap) else pre
      if (mergedValid(base, work.txs)) all {
        // All txs of the item land atomically, one commit record each, in linear order.
        setMain(pre.concat(work.txs)),
        queue' = rest,
        status' = TXS.mapBy(t => if (its.contains(t)) "committed" else status.get(t)),
        baseSeq' = baseSeq,
        lastBatch' = lastBatch,
        landedMulti' = (landedMulti or n >= 2),
      } else if (n == 1 or BUG == "reject_whole_batch") all {
        // A single invalid tx is rejected (planted bug: the whole failed batch is).
        setMain(pre),
        queue' = rest,
        status' = TXS.mapBy(t => if (its.contains(t)) "rejected" else status.get(t)),
        baseSeq' = baseSeq,
        lastBatch' = lastBatch, landedMulti' = landedMulti,
      } else all {
        // Bisect: left half first, then right half, both ahead of the rest of the queue.
        setMain(pre),
        queue' = [
          { txs: work.txs.slice(0, n / 2), snap: pre.length(), spec: false },
          { txs: work.txs.slice(n / 2, n), snap: pre.length(), spec: false },
        ].concat(rest),
        status' = status, baseSeq' = baseSeq,
        lastBatch' = lastBatch, landedMulti' = landedMulti,
      }
    },
  }

  /// Nothing to do (all txs decided, or only blocked ones left): the scheduler idles.
  action idle = all {
    status' = status, baseSeq' = baseSeq, main' = main, queue' = queue,
    mainHighWater' = mainHighWater, lastBatch' = lastBatch, landedMulti' = landedMulti,
  }

  action step = {
    nondet s = TXS.powerset().oneOf()
    nondet t = TXS.oneOf()
    any {
      formBatch(s),
      rebase(t),
      process,
      idle,
    }
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invNeverCommitsInvalid = {
    val m = elems(main)
    m.forall(t => not(BAD.contains(t)) and m.forall(u => not(incompat(t, u))))
  }

  val invNoReverts = all {
    mainHighWater.length() <= main.length(),
    mainHighWater.indices().forall(i => i < main.length() and mainHighWater[i] == main[i]),
    main.indices().forall(i => main.indices().forall(j => i == j or main[i] != main[j])),
  }

  val invNoLostUpdates = main.indices().forall(i => main.indices().forall(j =>
    (baseSeq.get(main[i]) <= j and j < i) implies disjoint(main[i], main[j])))

  val invValidNotDroppedByBadPeer = TXS.forall(t => status.get(t) == "rejected" implies
    (BAD.contains(t) or elems(main).exists(u => incompat(t, u))))

  val invAll = all {
    invNeverCommitsInvalid, invNoReverts, invNoLostUpdates, invValidNotDroppedByBadPeer,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  /// A batch of >= 2 txs validated once and landed in one step.
  val obsBatchLandedMulti = landedMulti

  /// A batch holding an invalid tx was bisected: the bad tx was rejected and a good peer landed.
  val obsBisectIsolatedBadAndLandedGood = all {
    queue == [],
    lastBatch.size() >= 2,
    lastBatch.exists(t => BAD.contains(t) and status.get(t) == "rejected"),
    lastBatch.exists(u => not(BAD.contains(u)) and status.get(u) == "committed"),
  }

  /// A batch holding a hidden incompatible pair (both valid alone) was bisected: the left one
  /// landed, the right one re-validated against the new `main` and was rejected.
  val obsPairwiseConflictIsolated = all {
    queue == [],
    lastBatch.exists(t => lastBatch.exists(u => all {
      incompat(t, u), not(BAD.contains(t)), not(BAD.contains(u)),
      status.get(t) == "committed", status.get(u) == "rejected",
    })),
  }

  /// A tx that went stale (a write-overlapping tx landed first) was rebased and then landed.
  val obsStaleRebasedLanded = TXS.exists(t => status.get(t) == "committed" and baseSeq.get(t) > 0)

  val notObsBatchLandedMulti = not(obsBatchLandedMulti)
  val notObsBisectIsolatedBadAndLandedGood = not(obsBisectIsolatedBadAndLandedGood)
  val notObsPairwiseConflictIsolated = not(obsPairwiseConflictIsolated)
  val notObsStaleRebasedLanded = not(obsStaleRebasedLanded)
}

module gcb_real {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), K = 4, BUG = "none").*
}

module gcb_bug_commit_before_validate {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), K = 4, BUG = "commit_before_validate").*
}

module gcb_bug_reject_whole_batch {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), K = 4, BUG = "reject_whole_batch").*
}

module gcb_bug_skip_recheck_after_left_commit {
  import group_commit_bisect(TX_LIST = ["a", "b", "c", "d", "e"],
    WRITES = Map("a" -> Set("x"), "b" -> Set("y"), "c" -> Set("z"), "d" -> Set("x"), "e" -> Set("w")),
    BAD = Set("c"), INCOMPAT = Set(("a", "b")), K = 4, BUG = "skip_recheck_after_left_commit").*
}

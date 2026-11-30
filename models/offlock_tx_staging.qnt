// -*- mode: Bluespec; -*-
// SACE — Model 24: Off-Lock Transaction Staging & Preview (issue #64, Part 3)
//
// Scenario:
//   Many agents drive transactions on ONE shared repository runtime. The runtime's inner
//   mutex is held only for BRIEF critical sections; the expensive work (adapter parsing,
//   derived writes, `preview_tx` projection, Phase-1 commit validation) runs OFF the lock on
//   a snapshot. Every tx-scoped operation is therefore split into two atomic halves:
//
//     begin_tx               lock: allocate tx (status Open, version 0)
//     start_stage(tx)        lock: refuse (TxBusy) unless tx Open, not Mutating, not
//                                  Committing; mark Mutating; snapshot (version, staged); unlock
//     finish_stage(tx)       lock: re-check tx still Open (not aborted / reaped); install
//                                  snapshot + write, version += 1, clear Mutating; unlock.
//                                  A tx that died off-lock gets NO write and NO ack.
//     start_preview(tx)      lock: refuse (TxBusy) while Committing; clone snapshot; unlock
//     finish_preview(tx)     off-lock: read-only, never writes back
//     start_commit(tx)       lock: refuse (TxBusy) unless Open, not Mutating, not
//                                  Committing; mark Committing; snapshot staged; unlock
//     finish_commit(tx, ok)  lock: ok  -> head += snapshot, tx Committed (closed)
//                                  !ok -> tx survives Open with its staged writes intact
//     abort_tx(tx) / reap_tx(tx)
//                            lock: refuse (TxBusy) while Committing (the reaper retries next
//                                  tick); otherwise close the tx — even while it is Mutating
//                                  or Previewing off-lock.
//
//   No lock is ever held BETWEEN two atomic halves: `lock` is the holder of the repo-wide
//   runtime mutex as observed between steps, and every guard reads only the acting tx's own
//   record plus `lock`.
//
// Invariants (invAll):
//   invNoLostStagedWrites       every acknowledged write of an Open tx is in its staged set;
//                               every acknowledged write of a Committed tx is in the head
//   invNoMutatingAndCommitting  no tx is both Mutating and Committing
//   invAbortedNeverResurrects   an aborted / reaped / committed tx stays closed and never
//                               accepts a late finish_stage / finish_commit
//   invCrossTxIndependence      while tx1 is Mutating or Previewing, every other tx can still
//                               begin_tx / start_stage / finish_stage / abort / commit
//   invPreviewPurity            preview never changes any staged set or the head
//
// Planted bugs (each MUST be a [violation]):
//   offlock_tx_bug_no_mutating_guard       start_stage skips the Mutating/Committing guard:
//                                          two stages (or a stage and a commit) race on one
//                                          tx and an acknowledged write is lost
//   offlock_tx_bug_resurrect_after_abort   finish_stage does not re-check the tx after the
//                                          off-lock work: an aborted tx is resurrected
//   offlock_tx_bug_hold_lock_offlock       start_stage keeps the runtime mutex across the
//                                          off-lock work: every other tx blocks
//   offlock_tx_bug_preview_writeback      finish_preview writes its cloned snapshot back:
//                                          a concurrent staged write is clobbered
//
// Designed for fast exhaustive TLC checking (real: 3 txs, ~5s; bugs: 2 txs, <1s each).

module offlock_tx_staging_core {
  const TXS: Set[int]
  const MAX_W: int
  const BUG_NO_MUTATING_GUARD: bool
  const BUG_RESURRECT_AFTER_ABORT: bool
  const BUG_HOLD_LOCK_OFFLOCK: bool
  const BUG_PREVIEW_WRITEBACK: bool

  pure val NOBODY = 0

  // In-flight off-lock stage: write `w` of `tx`, computed on the snapshot taken at start.
  type StageOp = { tx: int, w: int, ver: int, base: Set[int] }

  // ── State ───────────────────────────────────────────────────────────────
  var status: int -> str           // "None" | "Open" | "Aborted" | "Committed"
  var version: int -> int          // per-tx staged version
  var issued: int -> int           // writes issued so far per tx (bounds the model)
  var staged: int -> Set[int]      // per-tx staged writes (the tx overlay)
  var stageOps: Set[StageOp]       // in-flight off-lock stages (Mutating == has an op)
  var committing: int -> bool      // Committing marker
  var commitSnap: int -> Set[int]  // snapshot taken by start_commit
  var previewing: int -> bool      // Previewing marker
  var previewSnap: int -> Set[int] // snapshot taken by start_preview
  var repoHead: Set[int]               // committed repo head
  var lock: int                    // holder of the runtime mutex between steps (NOBODY)
  // ghosts
  var acked: int -> Set[int]       // writes acknowledged to the client by finish_stage
  var terminated: Set[int]         // txs ever aborted / reaped / committed
  var lateAccepted: bool           // a finish_* applied to a terminated tx
  var previewTouched: bool         // a preview step changed a staged set or the head
  var lastEvent: str               // last outcome, for reachability witnesses

  pure def wid(t: int, k: int): int = t * 10 + k
  def mutating(t: int): bool = stageOps.exists(op => op.tx == t)
  def lockFree(t: int): bool = lock == NOBODY or lock == t

  // Enabling conditions of the brief critical sections: ONLY the acting tx's record + lock.
  def canBegin(t: int): bool = status.get(t) == "None" and lockFree(t)
  def canStartStage(t: int): bool = all {
    status.get(t) == "Open", lockFree(t), issued.get(t) < MAX_W,
    BUG_NO_MUTATING_GUARD or (not(mutating(t)) and not(committing.get(t))),
  }
  def canFinishStage(op: StageOp): bool = stageOps.contains(op) and lockFree(op.tx)
  def canStartPreview(t: int): bool = all {
    status.get(t) == "Open", lockFree(t), not(committing.get(t)), not(previewing.get(t)),
  }
  def canStartCommit(t: int): bool = all {
    status.get(t) == "Open", lockFree(t), not(mutating(t)), not(committing.get(t)),
  }
  def canAbort(t: int): bool = status.get(t) == "Open" and lockFree(t) and not(committing.get(t))

  action init = all {
    status' = TXS.mapBy(t => "None"),
    version' = TXS.mapBy(t => 0),
    issued' = TXS.mapBy(t => 0),
    staged' = TXS.mapBy(t => Set()),
    stageOps' = Set(),
    committing' = TXS.mapBy(t => false),
    commitSnap' = TXS.mapBy(t => Set()),
    previewing' = TXS.mapBy(t => false),
    previewSnap' = TXS.mapBy(t => Set()),
    repoHead' = Set(),
    lock' = NOBODY,
    acked' = TXS.mapBy(t => Set()),
    terminated' = Set(),
    lateAccepted' = false,
    previewTouched' = false,
    lastEvent' = "init",
  }

  action beginTx(t: int): bool = all {
    canBegin(t),
    status' = status.set(t, "Open"),
    version' = version.set(t, 0),
    staged' = staged.set(t, Set()),
    acked' = acked.set(t, Set()),
    lastEvent' = "begin",
    issued' = issued, stageOps' = stageOps, committing' = committing, commitSnap' = commitSnap,
    previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead, lock' = lock,
    terminated' = terminated, lateAccepted' = lateAccepted, previewTouched' = previewTouched,
  }

  // Any tx-scoped call on a Mutating / Committing tx that the guard refuses (TxBusy).
  action refuseBusy(t: int): bool = all {
    status.get(t) == "Open",
    mutating(t) or committing.get(t),
    lastEvent' = "txBusy",
    status' = status, version' = version, issued' = issued, staged' = staged,
    stageOps' = stageOps, committing' = committing, commitSnap' = commitSnap,
    previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead, lock' = lock,
    acked' = acked, terminated' = terminated, lateAccepted' = lateAccepted,
    previewTouched' = previewTouched,
  }

  action startStage(t: int): bool = all {
    canStartStage(t),
    val k = issued.get(t) + 1
    all {
      stageOps' = stageOps.union(Set({ tx: t, w: wid(t, k), ver: version.get(t), base: staged.get(t) })),
      issued' = issued.set(t, k),
    },
    lock' = if (BUG_HOLD_LOCK_OFFLOCK) t else lock,
    lastEvent' = "startStage",
    status' = status, version' = version, staged' = staged, committing' = committing,
    commitSnap' = commitSnap, previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead,
    acked' = acked, terminated' = terminated, lateAccepted' = lateAccepted,
    previewTouched' = previewTouched,
  }

  action finishStage(op: StageOp): bool = all {
    canFinishStage(op),
    val alive = status.get(op.tx) == "Open"
    val apply = alive or BUG_RESURRECT_AFTER_ABORT
    all {
      stageOps' = stageOps.exclude(Set(op)),
      lock' = if (lock == op.tx) NOBODY else lock,
      if (apply) all {
        status' = status.set(op.tx, "Open"),
        staged' = staged.set(op.tx, op.base.union(Set(op.w))),
        version' = version.set(op.tx, op.ver + 1),
        acked' = acked.set(op.tx, acked.get(op.tx).union(Set(op.w))),
        lateAccepted' = (lateAccepted or terminated.contains(op.tx)),
        lastEvent' = "stageApplied",
      } else all {
        status' = status, staged' = staged, version' = version, acked' = acked,
        lateAccepted' = lateAccepted,
        lastEvent' = "lateStageRejected",
      },
    },
    issued' = issued, committing' = committing, commitSnap' = commitSnap,
    previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead,
    terminated' = terminated, previewTouched' = previewTouched,
  }

  action startPreview(t: int): bool = all {
    canStartPreview(t),
    previewing' = previewing.set(t, true),
    previewSnap' = previewSnap.set(t, staged.get(t)),
    lastEvent' = if (TXS.exists(o => o != t and mutating(o))) "previewWhileOtherMutating" else "startPreview",
    status' = status, version' = version, issued' = issued, staged' = staged,
    stageOps' = stageOps, committing' = committing, commitSnap' = commitSnap, repoHead' = repoHead,
    lock' = lock, acked' = acked, terminated' = terminated, lateAccepted' = lateAccepted,
    previewTouched' = previewTouched,
  }

  action finishPreview(t: int): bool = all {
    previewing.get(t), lockFree(t),
    val writeBack = BUG_PREVIEW_WRITEBACK and status.get(t) == "Open"
    val newStaged = if (writeBack) staged.set(t, previewSnap.get(t)) else staged
    all {
      staged' = newStaged,
      previewTouched' = (previewTouched or newStaged != staged),
    },
    previewing' = previewing.set(t, false),
    previewSnap' = previewSnap.set(t, Set()),
    lastEvent' = "finishPreview",
    status' = status, version' = version, issued' = issued, stageOps' = stageOps,
    committing' = committing, commitSnap' = commitSnap, repoHead' = repoHead, lock' = lock,
    acked' = acked, terminated' = terminated, lateAccepted' = lateAccepted,
  }

  action startCommit(t: int): bool = all {
    canStartCommit(t),
    committing' = committing.set(t, true),
    commitSnap' = commitSnap.set(t, staged.get(t)),
    lastEvent' = "startCommit",
    status' = status, version' = version, issued' = issued, staged' = staged,
    stageOps' = stageOps, previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead,
    lock' = lock, acked' = acked, terminated' = terminated, lateAccepted' = lateAccepted,
    previewTouched' = previewTouched,
  }

  action finishCommit(t: int, ok: bool): bool = all {
    committing.get(t), lockFree(t),
    committing' = committing.set(t, false),
    commitSnap' = commitSnap.set(t, Set()),
    val alive = status.get(t) == "Open"
    if (ok and alive) all {
      repoHead' = repoHead.union(commitSnap.get(t)),
      status' = status.set(t, "Committed"),
      staged' = staged.set(t, Set()),
      terminated' = terminated.union(Set(t)),
      lateAccepted' = (lateAccepted or terminated.contains(t)),
      lastEvent' = "commitLanded",
    } else all {
      // failed Phase 1/2 (or tx gone): the tx survives with its staged writes intact
      repoHead' = repoHead, status' = status, staged' = staged, terminated' = terminated,
      lateAccepted' = lateAccepted,
      lastEvent' = "commitFailed",
    },
    version' = version, issued' = issued, stageOps' = stageOps, previewing' = previewing,
    previewSnap' = previewSnap, lock' = lock, acked' = acked, previewTouched' = previewTouched,
  }

  // abort_tx (agent) and reap_tx (lease reaper) share the same brief critical section.
  action closeTx(t: int, why: str): bool = all {
    canAbort(t),
    status' = status.set(t, "Aborted"),
    staged' = staged.set(t, Set()),
    terminated' = terminated.union(Set(t)),
    lastEvent' = if (mutating(t)) (if (why == "abort") "abortDuringOffLockStage" else "reapDuringOffLockStage") else why,
    version' = version, issued' = issued, stageOps' = stageOps, committing' = committing,
    commitSnap' = commitSnap, previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead,
    lock' = lock, acked' = acked, lateAccepted' = lateAccepted, previewTouched' = previewTouched,
  }

  action stutter: bool = all {
    lastEvent' = "stutter",
    status' = status, version' = version, issued' = issued, staged' = staged,
    stageOps' = stageOps, committing' = committing, commitSnap' = commitSnap,
    previewing' = previewing, previewSnap' = previewSnap, repoHead' = repoHead, lock' = lock,
    acked' = acked, terminated' = terminated, lateAccepted' = lateAccepted,
    previewTouched' = previewTouched,
  }

  action step = any {
    nondet t = TXS.oneOf()
    any {
      beginTx(t), refuseBusy(t), startStage(t), startPreview(t), finishPreview(t),
      startCommit(t), closeTx(t, "abort"), closeTx(t, "reap"),
      nondet ok = Set(true, false).oneOf()
      finishCommit(t, ok),
    },
    nondet op = stageOps.oneOf()
    finishStage(op),
    stutter,
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  val invNoLostStagedWrites: bool = TXS.forall(t => all {
    status.get(t) == "Open" implies acked.get(t).subseteq(staged.get(t)),
    status.get(t) == "Committed" implies acked.get(t).subseteq(repoHead),
  })

  val invNoMutatingAndCommitting: bool = TXS.forall(t => not(mutating(t) and committing.get(t)))

  val invAbortedNeverResurrects: bool = all {
    not(lateAccepted),
    terminated.forall(t => status.get(t) == "Aborted" or status.get(t) == "Committed"),
  }

  // While t1 runs off-lock, every OTHER tx's brief critical sections stay enabled exactly as
  // its own record allows: nothing about t1 (in particular no held lock) can block it.
  val invCrossTxIndependence: bool = TXS.forall(t1 =>
    (mutating(t1) or previewing.get(t1)) implies TXS.forall(t2 => t2 != t1 implies all {
      status.get(t2) == "None" implies canBegin(t2),
      (status.get(t2) == "Open" and not(committing.get(t2))) implies canAbort(t2),
      (status.get(t2) == "Open" and not(mutating(t2)) and not(committing.get(t2))) implies
        (canStartCommit(t2) and (issued.get(t2) < MAX_W implies canStartStage(t2))),
      stageOps.forall(op => op.tx == t2 implies canFinishStage(op)),
    }))

  val invPreviewPurity: bool = not(previewTouched)

  val invAll: bool = all {
    invNoLostStagedWrites,
    invNoMutatingAndCommitting,
    invAbortedNeverResurrects,
    invCrossTxIndependence,
    invPreviewPurity,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  // A second tx commits while the first is still staging off-lock.
  val obsCommitWhileOtherMutating: bool =
    lastEvent == "commitLanded" and TXS.exists(t => mutating(t))
  // abort / reap lands while the tx's own stage is still off-lock ...
  val obsAbortDuringOffLockStage: bool =
    lastEvent == "abortDuringOffLockStage" or lastEvent == "reapDuringOffLockStage"
  // ... and the late finish_stage is rejected (no write, no ack).
  val obsLateStageRejected: bool = lastEvent == "lateStageRejected"
  // same-tx collision refused with TxBusy
  val obsTxBusy: bool = lastEvent == "txBusy"
  // preview starts on one tx while another is Mutating
  val obsPreviewWhileOtherMutating: bool = lastEvent == "previewWhileOtherMutating"
  // a failed commit leaves the tx Open with its writes
  val obsCommitFailedSurvives: bool =
    lastEvent == "commitFailed" and TXS.exists(t => status.get(t) == "Open" and staged.get(t) != Set())
}

// 3 concurrent txs, exhaustive (~860k distinct states).
module offlock_tx_staging_real {
  import offlock_tx_staging_core(
    TXS = Set(1, 2, 3), MAX_W = 2,
    BUG_NO_MUTATING_GUARD = false, BUG_RESURRECT_AFTER_ABORT = false,
    BUG_HOLD_LOCK_OFFLOCK = false, BUG_PREVIEW_WRITEBACK = false,
  ).*
}

// 4 concurrent txs x 3 writes each, randomized stress via `quint run`.
module offlock_tx_staging_sim {
  import offlock_tx_staging_core(
    TXS = Set(1, 2, 3, 4), MAX_W = 3,
    BUG_NO_MUTATING_GUARD = false, BUG_RESURRECT_AFTER_ABORT = false,
    BUG_HOLD_LOCK_OFFLOCK = false, BUG_PREVIEW_WRITEBACK = false,
  ).*
}

// Planted bugs: 2 txs suffice for every counterexample.
module offlock_tx_bug_no_mutating_guard {
  import offlock_tx_staging_core(
    TXS = Set(1, 2), MAX_W = 2,
    BUG_NO_MUTATING_GUARD = true, BUG_RESURRECT_AFTER_ABORT = false,
    BUG_HOLD_LOCK_OFFLOCK = false, BUG_PREVIEW_WRITEBACK = false,
  ).*
}

module offlock_tx_bug_resurrect_after_abort {
  import offlock_tx_staging_core(
    TXS = Set(1, 2), MAX_W = 2,
    BUG_NO_MUTATING_GUARD = false, BUG_RESURRECT_AFTER_ABORT = true,
    BUG_HOLD_LOCK_OFFLOCK = false, BUG_PREVIEW_WRITEBACK = false,
  ).*
}

module offlock_tx_bug_hold_lock_offlock {
  import offlock_tx_staging_core(
    TXS = Set(1, 2), MAX_W = 2,
    BUG_NO_MUTATING_GUARD = false, BUG_RESURRECT_AFTER_ABORT = false,
    BUG_HOLD_LOCK_OFFLOCK = true, BUG_PREVIEW_WRITEBACK = false,
  ).*
}

module offlock_tx_bug_preview_writeback {
  import offlock_tx_staging_core(
    TXS = Set(1, 2), MAX_W = 2,
    BUG_NO_MUTATING_GUARD = false, BUG_RESURRECT_AFTER_ABORT = false,
    BUG_HOLD_LOCK_OFFLOCK = false, BUG_PREVIEW_WRITEBACK = true,
  ).*
}

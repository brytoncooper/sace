// -*- mode: Bluespec; -*-

/// SACE model 25: rebase_tx mid-container insertion rank-shift & body
/// conflict safety (issue #63).
///
/// The question this model answers:
///   Tx A inserts a new symbol in the middle of a container. That re-ranks the
///   later siblings WITHOUT touching their bodies, but the tx still stages a
///   snapshot record for each shifted sibling. Meanwhile Tx B edits a sibling's
///   body (or the same symbol A edits) and commits to HEAD. A then runs
///   rebase_tx onto the new HEAD and commits. Can a rank-only sibling snapshot
///   ever revert HEAD's newer body? Can a same-symbol body edit ever slip
///   through rebase_tx without a conflict? Does the insert land where intended?
///
/// What is abstracted away:
///   - One container, three ordered siblings s1 < s2 < s3, one inserted symbol n.
///   - Bodies are tokens: 0 = base, 1 = B's committed edit, 2 = A's edit.
///   - Tx B is a short tx based on HEAD, so its commit always lands; it is
///     modelled as one atomic HEAD edit per sibling.
///   - A staged entry carries `parent`: the body A's write was derived from.
///     A commit that replaces a HEAD body other than `parent` silently
///     overwrote HEAD.
///   - commit requires A's base to equal HEAD (Phase 2 needs_rebase guard);
///     a rejected commit just leaves the tx open, so it is not modelled.
///
/// Run every check with ./check.sh rebase_tx_rank_shift
module rebase_tx_rank_shift {

  pure val SIBS = Set("s1", "s2", "s3")
  pure val NEW = "n"
  pure val BASE_BODY = 0
  pure val HEAD_EDIT = 1 // body produced by Tx B's committed edit
  pure val A_EDIT = 2    // body produced by Tx A's staged edit / insert

  /// Which rule to break. "none" is the real protocol.
  const BUG: str

  type Sym = { body: int, rank: int }
  type Staged = { body: int, rank: int, parent: int }

  pure val INIT_HEAD: str -> Sym = Map(
    "s1" -> { body: BASE_BODY, rank: 1 },
    "s2" -> { body: BASE_BODY, rank: 2 },
    "s3" -> { body: BASE_BODY, rank: 3 },
  )

  // ── State ────────────────────────────────────────────────────────────────

  /// The committed container on HEAD.
  var headSyms: str -> Sym
  /// Bumped by every commit to HEAD.
  var headVer: int
  /// Tx A's pinned base snapshot and the HEAD version it was taken at.
  var aBase: str -> Sym
  var aBaseVer: int
  /// Tx A's staged records (inserted symbol, rank-shifted siblings, body edits).
  var staged: str -> Staged
  /// Existing symbols whose BODY Tx A actually edited.
  var aBodyWrites: Set[str]
  /// "open" | "conflicted" | "committed"
  var aStatus: str

  // Bookkeeping for the properties. The protocol never reads these.
  var bEdited: Set[str]
  var preHead: str -> Sym
  var rebaseSawOverlap: bool

  action init = all {
    headSyms' = INIT_HEAD,
    headVer' = 0,
    aBase' = INIT_HEAD,
    aBaseVer' = 0,
    staged' = Map(),
    aBodyWrites' = Set(),
    aStatus' = "open",
    bEdited' = Set(),
    preHead' = Map(),
    rebaseSawOverlap' = false,
  }

  // ── Helpers ──────────────────────────────────────────────────────────────

  /// What Tx A sees for an existing symbol: its staged record, else its base.
  def aView(s: str): Staged =
    if (staged.keys().contains(s)) staged.get(s)
    else { body: aBase.get(s).body, rank: aBase.get(s).rank, parent: aBase.get(s).body }

  /// Siblings Tx A staged only because the insert shifted their rank.
  val rankOnly: Set[str] = staged.keys().exclude(aBodyWrites).exclude(Set(NEW))

  // ── Actions ──────────────────────────────────────────────────────────────

  /// Tx B edits sibling `s`'s body and commits to HEAD.
  action bCommitEdit(s: str): bool = all {
    aStatus == "open",
    not(bEdited.contains(s)),
    headSyms' = headSyms.set(s, { ...headSyms.get(s), body: HEAD_EDIT }),
    headVer' = headVer + 1,
    bEdited' = bEdited.union(Set(s)),
    aBase' = aBase, aBaseVer' = aBaseVer, staged' = staged,
    aBodyWrites' = aBodyWrites, aStatus' = aStatus,
    preHead' = preHead, rebaseSawOverlap' = rebaseSawOverlap,
  }

  /// Tx A inserts `n` right after s1: every sibling at or past the new rank is
  /// re-ranked by +1 and staged as a snapshot record; its body is NOT edited.
  action aInsertMid: bool = {
    val newRank = aView("s1").rank + 1
    val shifted = SIBS.filter(s => aView(s).rank >= newRank)
    all {
      aStatus == "open",
      not(staged.keys().contains(NEW)),
      staged' = shifted
        .fold(staged, (m, s) => m.put(s, { ...aView(s), rank: aView(s).rank + 1 }))
        .put(NEW, { body: A_EDIT, rank: newRank, parent: BASE_BODY }),
      headSyms' = headSyms, headVer' = headVer, aBase' = aBase, aBaseVer' = aBaseVer,
      aBodyWrites' = aBodyWrites, aStatus' = aStatus, bEdited' = bEdited,
      preHead' = preHead, rebaseSawOverlap' = rebaseSawOverlap,
    }
  }

  /// Tx A edits existing sibling `s`'s body on top of what it currently sees.
  action aEditBody(s: str): bool = all {
    aStatus == "open",
    SIBS.contains(s),
    not(aBodyWrites.contains(s)),
    staged' = staged.put(s, { ...aView(s), body: A_EDIT, parent: aView(s).body }),
    aBodyWrites' = aBodyWrites.union(Set(s)),
    headSyms' = headSyms, headVer' = headVer, aBase' = aBase, aBaseVer' = aBaseVer,
    aStatus' = aStatus, bEdited' = bEdited,
    preHead' = preHead, rebaseSawOverlap' = rebaseSawOverlap,
  }

  /// rebase_tx: move Tx A onto the current HEAD.
  ///   - A body write whose parent is no longer HEAD's body is a conflict
  ///     (fail closed: the tx is not moved, the conflict is reported).
  ///   - A rank-only sibling is not a body write: its record takes HEAD's
  ///     latest body and keeps only A's new rank.
  action aRebase: bool = {
    val overlap = aBodyWrites.filter(s => headSyms.get(s).body != staged.get(s).parent)
    val conflict = overlap != Set() and BUG != "silent_drop_body_conflict"
    val refreshed = staged.keys().mapBy(s =>
      if (rankOnly.contains(s) and BUG != "keep_stale_shifted_body")
        { ...staged.get(s), body: headSyms.get(s).body, parent: headSyms.get(s).body }
      else staged.get(s))
    all {
      aStatus == "open",
      aBaseVer != headVer,
      rebaseSawOverlap' = overlap != Set(),
      if (conflict) all {
        aStatus' = "conflicted", staged' = staged, aBase' = aBase, aBaseVer' = aBaseVer,
      } else all {
        aStatus' = "open", staged' = refreshed, aBase' = headSyms, aBaseVer' = headVer,
      },
      headSyms' = headSyms, headVer' = headVer, aBodyWrites' = aBodyWrites,
      bEdited' = bEdited, preHead' = preHead,
    }
  }

  /// Tx A commits its staged records verbatim. Phase 2 refuses a stale base.
  action aCommit: bool = all {
    aStatus == "open",
    staged.keys() != Set(),
    aBaseVer == headVer,
    headSyms' = staged.keys().fold(headSyms, (m, s) =>
      m.put(s, { body: staged.get(s).body, rank: staged.get(s).rank })),
    headVer' = headVer + 1,
    preHead' = headSyms,
    aStatus' = "committed",
    aBase' = aBase, aBaseVer' = aBaseVer, staged' = staged,
    aBodyWrites' = aBodyWrites, bEdited' = bEdited,
    rebaseSawOverlap' = rebaseSawOverlap,
  }

  action stutter: bool = all {
    headSyms' = headSyms, headVer' = headVer, aBase' = aBase, aBaseVer' = aBaseVer,
    staged' = staged, aBodyWrites' = aBodyWrites, aStatus' = aStatus,
    bEdited' = bEdited, preHead' = preHead, rebaseSawOverlap' = rebaseSawOverlap,
  }

  action step = {
    nondet s = SIBS.oneOf()
    any { bCommitEdit(s), aEditBody(s), aInsertMid, aRebase, aCommit, stutter }
  }

  // ── Properties ───────────────────────────────────────────────────────────

  /// 1. A rank-only shifted sibling always carries HEAD's latest body: right
  ///    after rebase_tx (while A's base is HEAD) and after A's commit (it never
  ///    reverts the body HEAD had just before the commit).
  val invRankShiftFreshAfterRebase =
    (aStatus == "open" and aBaseVer == headVer) implies
      rankOnly.forall(s => staged.get(s).body == headSyms.get(s).body)
  val invRankShiftNoRevertOnCommit =
    (aStatus == "committed") implies
      rankOnly.forall(s => headSyms.get(s).body == preHead.get(s).body)
  val invNoStaleBodyOnRankShift = and {
    invRankShiftFreshAfterRebase,
    invRankShiftNoRevertOnCommit,
  }

  /// 2. If A and HEAD both changed the same symbol's body, rebase_tx reports a
  ///    conflict; and no commit ever replaces a HEAD body A's edit was not
  ///    derived from (never a silent overwrite of HEAD).
  val invOverlapReportsConflict =
    rebaseSawOverlap implies aStatus == "conflicted"
  val invNoSilentOverwrite =
    (aStatus == "committed") implies
      aBodyWrites.forall(s => preHead.get(s).body == staged.get(s).parent)
  val invBodyConflictFailClosed = and {
    invOverlapReportsConflict,
    invNoSilentOverwrite,
  }

  /// 3. HEAD ranks are distinct and valid, sibling order is kept, and the
  ///    inserted symbol sits exactly between s1 and s2.
  def rk(s: str): int = headSyms.get(s).rank
  val invRankOrderPreserved = and {
    headSyms.keys().forall(x => rk(x) >= 1),
    headSyms.keys().forall(x => headSyms.keys().forall(y => x != y implies rk(x) != rk(y))),
    rk("s1") < rk("s2"),
    rk("s2") < rk("s3"),
    headSyms.keys().contains(NEW) implies (rk("s1") < rk(NEW) and rk(NEW) < rk("s2")),
    (aStatus == "committed") implies
      (headSyms.keys().contains(NEW) == staged.keys().contains(NEW)),
  }

  val invAll = and {
    invNoStaleBodyOnRankShift,
    invBodyConflictFailClosed,
    invRankOrderPreserved,
  }

  // ── Reachability witnesses (each must be REACHED on the real protocol) ──

  /// A's mid-container insert was rebased over B's edit of a shifted sibling
  /// and committed: both A's insert and B's body edit survive on HEAD.
  val obsMidInsertRebasedOverSiblingEdit = and {
    aStatus == "committed",
    headSyms.keys().contains(NEW),
    headSyms.get(NEW).body == A_EDIT,
    rankOnly.exists(s => bEdited.contains(s) and headSyms.get(s).body == HEAD_EDIT),
  }

  /// A and B edited the same symbol's body; rebase_tx raised a conflict.
  val obsConcurrentBodyEditConflicted = and {
    aStatus == "conflicted",
    aBodyWrites.intersect(bEdited) != Set(),
  }
}


module rtr_real { import rebase_tx_rank_shift(BUG = "none").* 
}

module rtr_bug_keep_stale_shifted_body { import rebase_tx_rank_shift(BUG = "keep_stale_shifted_body").* 
}

module rtr_bug_silent_drop_body_conflict { import rebase_tx_rank_shift(BUG = "silent_drop_body_conflict").* 
}

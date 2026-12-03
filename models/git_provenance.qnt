// -*- mode: Bluespec; -*-
// SACE — Model 21: Export → GitHub Squash/Rebase Merge → Incremental Re-Import
//                  Provenance Continuity (issue #56)
//
// Scenario:
//   * Local SACE `main` sits at commit C_EXP. `export_git` writes symbols X, Y with
//     version hashes h(X)=hx1, h(Y)=hy1 and records an export receipt
//     (sym, version_hash) -> P_EXP for each exported symbol.
//   * Before GitHub merges the PR, local agents keep advancing symbols on `main`
//     (fresh local commits L1 < L2, both descending from C_EXP).
//   * A human reviewer MAY edit any symbol on GitHub before the merge.
//   * GitHub merges (squash / rebase / merge commit — the tree is what matters, the
//     GitHub commit graph is unrelated to SACE's DAG).
//   * `sync_from_git` re-imports the GitHub tree onto the tracking ref `origin-main`:
//       - re-imported version_hash == receipt hash  ->  restore receipt provenance P_EXP
//       - otherwise (receipt miss, fail-closed)     ->  mint fresh provenance C_SYNC,
//         causally incomparable with every local commit after C_EXP.
//   * `MergeEngine` causally merges `main` ⊔ `origin-main` (per-symbol dominance):
//       Case A (unchanged): P_EXP < L*, local version wins, ZERO false self-conflict.
//       Case B (reviewer edit + local edit): C_SYNC ∥ L*  ->  SymbolConflict (fail-closed).
//       Case C (direct sync onto diverged main, no tracking ref): clobbers local edits.
//
// Planted bugs:
//   BUG_TRUST_UNVERIFIED_RECEIPT : restore P_EXP on receipt lookup by symbol only,
//                                  without checking version_hash == receipt.hash
//                                  -> violates invFailClosedOnHumanEdit
//   BUG_DIRECT_SYNC_CLOBBER      : sync_from_git writes the GitHub tree straight onto
//                                  diverged `main` (no tracking ref, no merge)
//                                  -> violates invNoLocalClobber
//
// Designed for fast exhaustive TLC checking (< 10s).

module git_provenance_core {
  const SYMS: Set[str]
  const BUG_TRUST_UNVERIFIED_RECEIPT: bool
  const BUG_DIRECT_SYNC_CLOBBER: bool

  // version_hash is content-addressed: (symbol, revision) with 0 = exported,
  // -1 = reviewer edit on GitHub, l >= 2 = local commit l.
  type Hash = (str, int)
  type Entry = { hash: Hash, prov: int }

  // ── Commit DAG (provenance ids) ─────────────────────────────────────────
  //   C_EXP(1) ── L1(2) ── L2(3)          local `main` lineage
  //        └───── C_SYNC(9)               `origin-main` re-import (fail-closed mint)
  pure val C_EXP = 1
  pure val L_MAX = 3
  pure val C_SYNC = 9

  // Strict causal precedence `a ≺ b` in the DAG above.
  pure def before(a: int, b: int): bool =
    if (a == C_EXP) b != C_EXP
    else if (a == 2) b == 3
    else false

  // Hash written by local commit `l` for symbol `s` (content-addressed, distinct per edit).
  pure def localHash(s: str, l: int): Hash = (s, l)
  pure def exportHash(s: str): Hash = (s, 0)
  pure def reviewHash(s: str): Hash = (s, -1)

  // Per-symbol causal merge (MergeEngine dominance rule).
  pure def mergeSym(a: Entry, b: Entry): { conflict: bool, e: Entry } =
    if (a.hash == b.hash) { conflict: false, e: if (before(a.prov, b.prov)) b else a }
    else if (before(a.prov, b.prov)) { conflict: false, e: b }
    else if (before(b.prov, a.prov)) { conflict: false, e: a }
    else { conflict: true, e: a }

  // ── State ───────────────────────────────────────────────────────────────
  var main: str -> Entry              // local SACE `main`
  var originMain: str -> Entry        // tracking ref (empty until sync)
  var receipt: str -> Entry           // export receipt: sym -> (hash, P_EXP)
  var ghTree: str -> Hash             // GitHub tree: sym -> version_hash
  var localTip: int                   // latest local commit id on `main`
  var phase: str                      // "pr_open" | "gh_merged" | "synced" | "done"
  var conflicts: Set[str]             // SymbolConflict set reported by the last merge
  // ghosts
  var reviewerEdited: Set[str]
  var localEdits: str -> Hash         // sym -> latest locally-authored hash (post-export)

  action init = all {
    main' = SYMS.mapBy(s => { hash: exportHash(s), prov: C_EXP }),
    originMain' = Map(),
    receipt' = SYMS.mapBy(s => { hash: exportHash(s), prov: C_EXP }),
    ghTree' = SYMS.mapBy(s => exportHash(s)),
    localTip' = C_EXP,
    phase' = "pr_open",
    conflicts' = Set(),
    reviewerEdited' = Set(),
    localEdits' = Map(),
  }

  // Local agent commits a new version of `s` on `main` (allowed until the merge lands).
  action localAdvance(s: str): bool = all {
    phase != "done",
    localTip < L_MAX,
    val l = localTip + 1
    all {
      main' = main.set(s, { hash: localHash(s, l), prov: l }),
      localTip' = l,
      localEdits' = localEdits.put(s, localHash(s, l)),
    },
    originMain' = originMain,
    receipt' = receipt,
    ghTree' = ghTree,
    phase' = phase,
    conflicts' = conflicts,
    reviewerEdited' = reviewerEdited,
  }

  // Human reviewer edits `s` on the PR branch before GitHub merges it.
  action reviewerEdit(s: str): bool = all {
    phase == "pr_open",
    not(reviewerEdited.contains(s)),
    ghTree' = ghTree.set(s, reviewHash(s)),
    reviewerEdited' = reviewerEdited.union(Set(s)),
    main' = main,
    originMain' = originMain,
    receipt' = receipt,
    localTip' = localTip,
    phase' = phase,
    conflicts' = conflicts,
    localEdits' = localEdits,
  }

  // GitHub squash/rebase/merge-commit lands the PR: the tree is frozen as-is.
  action githubMerge: bool = all {
    phase == "pr_open",
    phase' = "gh_merged",
    main' = main,
    originMain' = originMain,
    receipt' = receipt,
    ghTree' = ghTree,
    localTip' = localTip,
    conflicts' = conflicts,
    reviewerEdited' = reviewerEdited,
    localEdits' = localEdits,
  }

  // Re-import of one symbol from the GitHub tree, with receipt-based provenance restore.
  pure def reimport(rcpt: str -> Entry, tree: str -> Hash, s: str): Entry = {
    val h = tree.get(s)
    val hit =
      if (BUG_TRUST_UNVERIFIED_RECEIPT) rcpt.keys().contains(s)       // BUG: hash unchecked!
      else rcpt.keys().contains(s) and rcpt.get(s).hash == h
    if (hit) { hash: h, prov: rcpt.get(s).prov } else { hash: h, prov: C_SYNC }
  }

  // `sync_from_git`: import the merged GitHub tree.
  action syncFromGit: bool = all {
    phase == "gh_merged",
    val imported = SYMS.mapBy(s => reimport(receipt, ghTree, s))
    if (BUG_DIRECT_SYNC_CLOBBER) all {
      // BUG: overwrite diverged `main` directly, no tracking ref, no causal merge.
      main' = imported,
      originMain' = imported,
      phase' = "done",
    } else all {
      main' = main,
      originMain' = imported,
      phase' = "synced",
    },
    receipt' = receipt,
    ghTree' = ghTree,
    localTip' = localTip,
    conflicts' = conflicts,
    reviewerEdited' = reviewerEdited,
    localEdits' = localEdits,
  }

  // `merge_branches(main, origin-main)`: atomic — on any SymbolConflict, `main` is untouched.
  action mergeOrigin: bool = all {
    phase == "synced",
    val results = SYMS.mapBy(s => mergeSym(main.get(s), originMain.get(s)))
    val cs = SYMS.filter(s => results.get(s).conflict)
    all {
      conflicts' = cs,
      main' = if (cs == Set()) SYMS.mapBy(s => results.get(s).e) else main,
    },
    phase' = "done",
    originMain' = originMain,
    receipt' = receipt,
    ghTree' = ghTree,
    localTip' = localTip,
    reviewerEdited' = reviewerEdited,
    localEdits' = localEdits,
  }

  action stutter: bool = all {
    phase == "done",
    main' = main,
    originMain' = originMain,
    receipt' = receipt,
    ghTree' = ghTree,
    localTip' = localTip,
    phase' = phase,
    conflicts' = conflicts,
    reviewerEdited' = reviewerEdited,
    localEdits' = localEdits,
  }

  action step = any {
    nondet s = SYMS.oneOf()
    any { localAdvance(s), reviewerEdit(s) },
    githubMerge,
    syncFromGit,
    mergeOrigin,
    stutter,
  }

  // ── Invariants ──────────────────────────────────────────────────────────

  pure def mergeDone(p: str, ref: str -> Entry): bool = p == "done" and ref.keys() != Set()

  // Case A: a symbol nobody edited on GitHub never produces a SymbolConflict, and when the
  // merge lands every unchanged-on-GitHub symbol keeps its local `main` version.
  val invNoFalseSelfConflict: bool =
    conflicts.subseteq(reviewerEdited)

  // Case B: a reviewer-edited symbol is
  //   (1) re-imported with fresh provenance, never the export receipt's;
  //   (2) reported as SymbolConflict whenever it was ALSO edited locally;
  //   (3) never silently dropped: after the merge it is on `main`, or the (atomic) merge
  //       aborted with a SymbolConflict and `origin-main` still carries the reviewer's code.
  val invFailClosedOnHumanEdit: bool = all {
    originMain.keys().forall(s =>
      reviewerEdited.contains(s) implies originMain.get(s).prov != receipt.get(s).prov),
    mergeDone(phase, originMain) implies reviewerEdited.forall(s => all {
      localEdits.keys().contains(s) implies conflicts.contains(s),
      main.get(s).hash == reviewHash(s) or
        (conflicts != Set() and originMain.get(s).hash == reviewHash(s)),
    }),
  }

  // Case C: every local edit made after the export survives the re-import.
  val invNoLocalClobber: bool =
    localEdits.keys().forall(s => main.get(s).hash == localEdits.get(s))

  val invAll: bool = all {
    invNoFalseSelfConflict,
    invFailClosedOnHumanEdit,
    invNoLocalClobber,
  }

  // ── Reachability witnesses ──────────────────────────────────────────────

  // Case A reached: X advanced locally, unchanged on GitHub, merge lands with local v2.
  val obsCleanConvergence: bool =
    phase == "done" and conflicts == Set() and originMain.keys() != Set() and
    SYMS.exists(s => localEdits.keys().contains(s) and not(reviewerEdited.contains(s)) and
                     originMain.get(s).prov == C_EXP and main.get(s).hash == localEdits.get(s))

  // Case B reached: reviewer + local edits on the same symbol -> SymbolConflict.
  val obsFailClosedConflict: bool =
    phase == "done" and
    SYMS.exists(s => conflicts.contains(s) and localEdits.keys().contains(s) and
                     reviewerEdited.contains(s) and originMain.get(s).prov == C_SYNC)

  // Reviewer-only edit (no local edit) cleanly fast-forwards `main` to the review hash.
  val obsReviewerEditAdopted: bool =
    phase == "done" and conflicts == Set() and
    SYMS.exists(s => reviewerEdited.contains(s) and not(localEdits.keys().contains(s)) and
                     main.get(s).hash == reviewHash(s))
}

module git_provenance_real {
  import git_provenance_core(
    SYMS = Set("X", "Y"),
    BUG_TRUST_UNVERIFIED_RECEIPT = false,
    BUG_DIRECT_SYNC_CLOBBER = false,
  ).*
}

module git_provenance_bug_trust_unverified_receipt {
  import git_provenance_core(
    SYMS = Set("X", "Y"),
    BUG_TRUST_UNVERIFIED_RECEIPT = true,
    BUG_DIRECT_SYNC_CLOBBER = false,
  ).*
}

module git_provenance_bug_direct_sync_clobber {
  import git_provenance_core(
    SYMS = Set("X", "Y"),
    BUG_TRUST_UNVERIFIED_RECEIPT = false,
    BUG_DIRECT_SYNC_CLOBBER = true,
  ).*
}

// A merge with an unrelated branch inherits the symbol's exact version and provenance.
// An older export can then still be recognized as causally prior to the inherited version.
module merge_receipt_stamp {
  const RESTAMP_INHERITED: bool
  pure val exportCommit = 1
  pure val inheritedCommit = 2
  pure val mergeCommit = 3
  var merged: { kind: str, version: int, last: int }

  action init = merged' = { kind: "pending", version: 2, last: inheritedCommit }
  action step = {
    nondet kind = Set("inherited", "synthesized", "resolved").oneOf()
    val last =
      if (kind == "inherited" and not(RESTAMP_INHERITED)) inheritedCommit else mergeCommit
    merged' = { kind: kind, version: 2, last: last }
  }

  // When re-import restores the exact pre-merge receipt, its provenance is the
  // original inherited commit. An unchanged merge output must agree with it.
  val invInheritedReceipt =
    merged.kind != "inherited" or
      (merged.version == 2 and merged.last == inheritedCommit and exportCommit < merged.last)
  val invNewOutputStamped =
    (merged.kind == "synthesized" or merged.kind == "resolved") implies merged.last == mergeCommit
}

module merge_receipt_stamp_real {
  import merge_receipt_stamp(RESTAMP_INHERITED = false).*
}

module merge_receipt_stamp_bug_restamp_inherited {
  import merge_receipt_stamp(RESTAMP_INHERITED = true).*
}

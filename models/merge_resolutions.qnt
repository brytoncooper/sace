// -*- mode: Bluespec; -*-
// SACE v3 — Model 21: N-way merge with manual conflict resolutions (issue #57)
//
// `merge_commits_with_resolutions` / `merge_into_ref_with_resolutions` (the `resolutions`
// argument of `merge_branches`): an agent may hand the merge an explicit `resolutions` map
// (`sym -> body`) to settle the merge's genuine `SymbolConflict`s, and name a `target_ref` that
// receives the merge commit.
//
// Per-symbol causal merge (against the common base, as in Model 2 for body edits):
//   edits(s) = { snap_p(s) | p ∈ parents } \ { base(s) }
//     |edits(s)| = 0  -> clean, base(s)
//     |edits(s)| = 1  -> clean, the one edited body (orthogonal edit, or identical edits)
//     |edits(s)| >= 2 -> genuine SymbolConflict
//
// Resolution protocol (real):
//   1. reject if some resolution key is NOT a genuine conflict   (no extraneous override)
//   2. reject if some genuine conflict has no resolution         (no silent conflict drop)
//   3. merged(s) = resolutions(s) for conflicts, clean value otherwise
//   4. reject unless the semantic validator accepts the WHOLE merged snapshot (resolved bodies
//      included)
//   5. otherwise write the merge commit to `target_ref` (target ∈ parents)
//
// Sizes: refs {main, b1, b2} (each a parent / target candidate), symbols {f, g, h}, bodies
// {0 (= base), 1, 2}, <= 3 validated edits across refs, resolutions = any partial map
// SYMS -> {1, 2}. The validator is a cross-symbol contract: `f = 2` (f calls g's v2 contract)
// requires `g = 2`. Every ref only ever holds valid snapshots (the commit protocol of Model 1).
// A committed merge is terminal (the next merge would need a new base: Model 2's job).
//
//   1. invNoSilentConflictDrop  a committed merge has a resolution for every genuine conflict
//   2. invNoExtraneousOverride  a committed merge has no resolution key outside the conflict set,
//                               and every non-conflicting symbol holds its causal-merge value
//   3. invResolvedValid         a committed merge's snapshot passes the validator and is
//                               exactly what `target_ref` now holds
//   4. invPreservesOrthogonal   every non-conflicting edit of every parent survives verbatim
//
// Planted bugs (each a TLC [violation] of its target invariant):
//   merge_res_bug_allow_extraneous   applies `resolutions` to non-conflicting symbols too
//                                    -> invNoExtraneousOverride, invPreservesOrthogonal
//   merge_res_bug_skip_validation    validates only when no resolution was supplied
//                                    -> invResolvedValid
//   merge_res_bug_drop_unresolved    an unresolved conflict silently keeps target_ref's body
//                                    -> invNoSilentConflictDrop

module merge_res_core {
  const BUG_ALLOW_EXTRANEOUS: bool
  const BUG_SKIP_VALIDATION: bool
  const BUG_DROP_UNRESOLVED: bool

  pure val REFS = Set("main", "b1", "b2")
  pure val SYMS = Set("f", "g", "h")
  pure val EDIT_BODIES = Set(1, 2)
  pure val MAX_EDITS = 3

  type Snapshot = str -> int

  type MergeRec = {
    parents: Set[str],
    target: str,
    resolutions: str -> int,
    parentSnaps: str -> Snapshot,
    conflicts: Set[str],
    clean: Snapshot,     // causal-merge value of every non-conflicting symbol
    snap: Snapshot,      // what was committed
  }

  pure val BASE: Snapshot = SYMS.mapBy(_ => 0)

  // Semantic validator: f's body written against g's v2 contract requires g at v2.
  pure def valid(snap: Snapshot): bool = snap.get("f") == 2 implies snap.get("g") == 2

  // ── Pure causal merge ──────────────────────────────────────────────────

  pure def edits(refs: str -> Snapshot, parents: Set[str], s: str): Set[int] =
    parents.map(p => refs.get(p).get(s)).exclude(Set(BASE.get(s)))

  pure def isConflict(refs: str -> Snapshot, parents: Set[str], s: str): bool =
    edits(refs, parents, s).size() >= 2

  pure def conflictSet(refs: str -> Snapshot, parents: Set[str]): Set[str] =
    SYMS.filter(s => isConflict(refs, parents, s))

  // causal value of a non-conflicting symbol (the unique edit, else base)
  pure def cleanValue(refs: str -> Snapshot, parents: Set[str], s: str): int =
    val e = edits(refs, parents, s)
    if (e.size() == 1) e.fold(0, (_, b) => b) else BASE.get(s)

  // ── State ──────────────────────────────────────────────────────────────

  var refs: str -> Snapshot
  var editCount: int
  var merged: Set[MergeRec]          // empty, or the single committed merge
  var outcome: str                   // last merge verdict (for reachability witnesses)

  action init = all {
    refs' = REFS.mapBy(_ => BASE),
    editCount' = 0,
    merged' = Set(),
    outcome' = "none",
  }

  // A validated single-symbol commit on one ref (Model 1 guarantees valid refs).
  action edit = nondet r = REFS.oneOf()
    nondet s = SYMS.oneOf()
    nondet v = EDIT_BODIES.oneOf()
    val nextSnap = refs.get(r).set(s, v)
    all {
      merged == Set(),
      editCount < MAX_EDITS,
      refs.get(r).get(s) != v,
      valid(nextSnap),
      refs' = refs.set(r, nextSnap),
      editCount' = editCount + 1,
      merged' = merged,
      outcome' = outcome,
    }

  // `merge_into_ref_with_resolutions(parents, resolutions, target_ref)`
  action mergeWithResolutions = nondet parents = REFS.powerset().filter(P => P.size() >= 2).oneOf()
    nondet target = parents.oneOf()
    nondet resKeys = SYMS.powerset().oneOf()
    nondet resolutions = resKeys.setOfMaps(EDIT_BODIES).oneOf()
    val conflicts = conflictSet(refs, parents)
    val extraneous = resKeys.exclude(conflicts)
    val unresolved = conflicts.exclude(resKeys)
    val clean = SYMS.mapBy(s => cleanValue(refs, parents, s))
    val snap = SYMS.mapBy(s =>
      if (resKeys.contains(s) and (conflicts.contains(s) or BUG_ALLOW_EXTRANEOUS)) resolutions.get(s)
      else if (conflicts.contains(s)) refs.get(target).get(s)   // only reachable under BUG_DROP_UNRESOLVED
      else clean.get(s))
    val verdict =
      if (extraneous != Set() and not(BUG_ALLOW_EXTRANEOUS)) "rej_extraneous"
      else if (unresolved != Set() and not(BUG_DROP_UNRESOLVED)) "rej_unresolved"
      else if (not(valid(snap)) and not(BUG_SKIP_VALIDATION and resKeys != Set())) "rej_invalid"
      else "committed"
    all {
      merged == Set(),
      outcome' = verdict,
      editCount' = editCount,
      if (verdict == "committed") all {
        refs' = refs.set(target, snap),
        merged' = Set({
          parents: parents, target: target, resolutions: resolutions,
          parentSnaps: parents.mapBy(p => refs.get(p)),
          conflicts: conflicts, clean: clean, snap: snap,
        }),
      } else all {
        refs' = refs,
        merged' = merged,
      },
    }

  action step = any { edit, mergeWithResolutions }

  // ── Invariants ─────────────────────────────────────────────────────────

  val invNoSilentConflictDrop: bool = merged.forall(m =>
    m.conflicts.subseteq(m.resolutions.keys()))

  val invNoExtraneousOverride: bool = merged.forall(m => all {
    m.resolutions.keys().subseteq(m.conflicts),
    SYMS.exclude(m.conflicts).forall(s => m.snap.get(s) == m.clean.get(s)),
  })

  val invResolvedValid: bool = merged.forall(m => all {
    valid(m.snap),
    refs.get(m.target) == m.snap,
  })

  val invPreservesOrthogonal: bool = merged.forall(m =>
    m.parents.forall(p => SYMS.exclude(m.conflicts).forall(s =>
      m.parentSnaps.get(p).get(s) != BASE.get(s) implies m.snap.get(s) == m.parentSnaps.get(p).get(s))))

  val invAll: bool = all {
    invNoSilentConflictDrop, invNoExtraneousOverride, invResolvedValid, invPreservesOrthogonal,
  }

  // ── Reachability witnesses ─────────────────────────────────────────────

  // a genuine conflict was resolved and the merge committed cleanly
  val obsResolvedCommitted: bool = merged.exists(m => m.conflicts != Set())
  // resolved merge that also carried an orthogonal edit from another parent
  val obsResolvedWithOrthogonal: bool = merged.exists(m => m.conflicts != Set() and
    SYMS.exclude(m.conflicts).exists(s => m.snap.get(s) != BASE.get(s)))
  // 3-way resolved merge into a non-main target
  val obsThreeWayResolvedIntoBranch: bool = merged.exists(m =>
    m.conflicts != Set() and m.parents.size() == 3 and m.target != "main")
  val obsExtraneousRejected: bool = outcome == "rej_extraneous"
  val obsUnresolvedRejected: bool = outcome == "rej_unresolved"
  val obsInvalidResolutionRejected: bool = outcome == "rej_invalid"
}

module merge_res_real {
  import merge_res_core(BUG_ALLOW_EXTRANEOUS = false, BUG_SKIP_VALIDATION = false, BUG_DROP_UNRESOLVED = false).*
}

module merge_res_bug_allow_extraneous {
  import merge_res_core(BUG_ALLOW_EXTRANEOUS = true, BUG_SKIP_VALIDATION = false, BUG_DROP_UNRESOLVED = false).*
}

module merge_res_bug_skip_validation {
  import merge_res_core(BUG_ALLOW_EXTRANEOUS = false, BUG_SKIP_VALIDATION = true, BUG_DROP_UNRESOLVED = false).*
}

module merge_res_bug_drop_unresolved {
  import merge_res_core(BUG_ALLOW_EXTRANEOUS = false, BUG_SKIP_VALIDATION = false, BUG_DROP_UNRESOLVED = true).*
}

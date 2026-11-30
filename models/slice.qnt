// -*- mode: Bluespec; -*-
// SACE v3 — Model 8: PR-Ready Git Bridge (stacked PR slicing + surgical export)
//
// Mirrors `crates/sace-engine/src/slice.rs` (`slice_pr`) + `crates/sace-git/src/lib.rs` (`export_surgical`) and is proven
// unbounded in `proofs/SACE/Slice.lean`. Exhaustively verifies, over EVERY grouping of the
// edits into up to 3 user/auto groups and EVERY choice of modified symbols:
//
//   1. Slice soundness: every cumulative stacked slice is dependency-closed (no dangling
//      references / broken transitive deps), including the 2-hop chain caller -> helper -> type.
//   2. Stacked partition completeness: emitted slices are non-empty, pairwise disjoint, and their
//      ordered union reaches the target (every edit lands, none dropped or duplicated).
//   3. Stack order: each materialized branch i builds on branch i-1 and is itself closed.
//   4. Surgical export equivalence: splicing ONLY modified symbols into the base file keeps every
//      trivia segment (comments/formatting) and untouched symbol verbatim, and the spliced file's
//      semantic projection equals the target.
//
// Planted bugs (each must be caught as a TLC [violation]):
//   bugUnderClosedSlice     closure follows only 1 hop of the dependency graph
//   bugDropUntouchedSymbol  surgical export rewrites the file with only the modified symbols
//   bugReverseStackOrder    slices are materialized as branches in reverse order

module slice_core {
  const BUG_UNDER_CLOSED: bool
  const BUG_DROP_UNTOUCHED: bool
  const BUG_REVERSE_STACK: bool

  // ── Stacked PR slicing ────────────────────────────────────────────────

  // Changed symbols between base_commit and target_commit (the edit units of `slice_pr`).
  pure val EDITS: Set[str] = Set("type", "helper", "caller", "doc")
  // edit -> edits it requires (target refs to other edited symbols). Note caller does NOT
  // reference `type` directly: soundness needs the transitive closure.
  pure val DEPS: str -> Set[str] = Map(
    "type" -> Set(),
    "helper" -> Set("type"),
    "caller" -> Set("helper"),
    "doc" -> Set(),
  )
  pure val NGROUPS: int = 3
  pure val GROUP_IDS: Set[int] = 0.to(NGROUPS - 1)

  pure def oneHop(s: Set[str]): Set[str] =
    s.union(s.fold(Set(), (acc, e) => acc.union(DEPS.get(e))))

  // Reflexive-transitive closure, unrolled to |EDITS| hops (Quint has no recursion).
  pure def closure(s: Set[str]): Set[str] =
    if (BUG_UNDER_CLOSED) oneHop(s) // BUG: follows only direct deps
    else oneHop(oneHop(oneHop(oneHop(s))))

  pure def isClosed(s: Set[str]): bool = s.forall(e => DEPS.get(e).subseteq(s))

  pure def groupMembers(g: str -> int, k: int): Set[str] = EDITS.filter(e => g.get(e) == k)

  pure def cumulativeOf(l: List[Set[str]]): Set[str] = l.foldl(Set(), (acc, s) => acc.union(s))

  var grp: str -> int              // group assignment (user `groups` or auto clustering)
  var k: int                       // next group index to slice
  var applied: Set[str]            // closure of groups 0..k-1
  var slices: List[Set[str]]       // emitted stacked slices (effective edit sets), in order
  var branches: List[Set[str]]     // cumulative edit set materialized on each stacked branch
  var materialized: bool

  // ── Surgical export ──────────────────────────────────────────────────

  // A base source file: trivia (comments / blank lines) interleaved with symbol declarations.
  type Segment = { isSym: bool, name: str, ver: int }
  pure val BASE_FILE: int -> Segment = Map(
    0 -> { isSym: false, name: "c0", ver: 0 },
    1 -> { isSym: true, name: "A", ver: 0 },
    2 -> { isSym: false, name: "c1", ver: 0 },
    3 -> { isSym: true, name: "B", ver: 0 },
    4 -> { isSym: false, name: "c2", ver: 0 },
    5 -> { isSym: true, name: "C", ver: 0 },
  )
  pure val POSITIONS: Set[int] = 0.to(5)
  pure val SYMS: Set[str] = Set("A", "B", "C")
  pure val DROPPED: Segment = { isSym: false, name: "", ver: -1 }

  var targetVer: str -> int        // target snapshot version per symbol (0 = untouched)
  var exported: int -> Segment     // file written by export_surgical
  var exportDone: bool

  // Splice one segment: replace ONLY modified symbol declarations in place.
  pure def splice(tv: str -> int, seg: Segment): Segment =
    if (not(seg.isSym)) seg
    else if (tv.get(seg.name) != seg.ver) { isSym: true, name: seg.name, ver: tv.get(seg.name) }
    else if (BUG_DROP_UNTOUCHED) DROPPED // BUG: rewrites file with only modified symbols
    else seg

  action init = all {
    nondet g = EDITS.setOfMaps(GROUP_IDS).oneOf()
    nondet tv = SYMS.setOfMaps(0.to(1)).oneOf()
    all {
      grp' = g,
      targetVer' = tv,
    },
    k' = 0,
    applied' = Set(),
    slices' = List(),
    branches' = List(),
    materialized' = false,
    exported' = BASE_FILE,
    exportDone' = false,
  }

  // slice_pr: slice i = closure(groups 0..i) \ closure(groups 0..i-1); empty slices are skipped.
  action emitSlice = all {
    k < NGROUPS,
    val cum = closure(applied.union(groupMembers(grp, k)))
    val eff = cum.exclude(applied)
    all {
      applied' = cum,
      slices' = if (eff.size() > 0) slices.append(eff) else slices,
    },
    k' = k + 1,
    grp' = grp,
    branches' = branches,
    materialized' = materialized,
    targetVer' = targetVer,
    exported' = exported,
    exportDone' = exportDone,
  }

  // Materialize the stack: branch i = branch i-1 + slice i.
  action materialize = all {
    k == NGROUPS,
    not(materialized),
    val n = slices.length()
    val ordered = range(0, n).foldl(List(), (acc, i) =>
      acc.append(if (BUG_REVERSE_STACK) slices[n - 1 - i] else slices[i])) // BUG: reversed stack
    branches' = range(0, n).foldl(List(), (acc, i) =>
      acc.append(cumulativeOf(ordered.slice(0, i + 1)))),
    materialized' = true,
    grp' = grp,
    k' = k,
    applied' = applied,
    slices' = slices,
    targetVer' = targetVer,
    exported' = exported,
    exportDone' = exportDone,
  }

  action exportSurgical = all {
    not(exportDone),
    exported' = POSITIONS.mapBy(p => splice(targetVer, BASE_FILE.get(p))),
    exportDone' = true,
    grp' = grp,
    k' = k,
    applied' = applied,
    slices' = slices,
    branches' = branches,
    materialized' = materialized,
    targetVer' = targetVer,
  }

  action stutter = all {
    grp' = grp,
    k' = k,
    applied' = applied,
    slices' = slices,
    branches' = branches,
    materialized' = materialized,
    targetVer' = targetVer,
    exported' = exported,
    exportDone' = exportDone,
  }

  action step = any { emitSlice, materialize, exportSurgical, stutter }

  // ── Safety invariants ──────────────────────────────────────────────

  // 1. Soundness: every cumulative slice prefix is dependency-closed (never dangling).
  val invSliceClosed: bool = all {
    isClosed(applied),
    slices.indices().forall(i => isClosed(cumulativeOf(slices.slice(0, i + 1)))),
  }

  // 2. Completeness: once all groups are sliced, slices partition EDITS exactly.
  val invStackComplete: bool =
    k < NGROUPS or all {
      cumulativeOf(slices) == EDITS,
      slices.indices().forall(i => slices[i].size() > 0),
      slices.indices().forall(i => slices.indices().forall(j =>
        i == j or slices[i].intersect(slices[j]) == Set())),
    }

  // 3. Stack order: each materialized branch builds on the previous one and is itself closed;
  //    the top of the stack equals the target.
  val invStackOrder: bool =
    not(materialized) or all {
      branches.indices().forall(i => isClosed(branches[i])),
      branches.indices().forall(i => i == 0 or branches[i - 1].subseteq(branches[i])),
      branches.length() == 0 or branches[branches.length() - 1] == EDITS,
    }

  // 4. Surgical export equivalence: untouched segments verbatim, projection == target.
  val invSurgicalEquiv: bool =
    not(exportDone) or all {
      POSITIONS.forall(p => {
        val b = BASE_FILE.get(p)
        val e = exported.get(p)
        if (not(b.isSym)) e == b
        else e.isSym and e.name == b.name and e.ver == targetVer.get(b.name)
      }),
      SYMS.forall(s => POSITIONS.exists(p => exported.get(p).isSym and exported.get(p).name == s)),
    }

  val invAll: bool = all { invSliceClosed, invStackComplete, invStackOrder, invSurgicalEquiv }

  // Reachability witness: a genuine multi-slice stack (>= 2 slices) is materialized.
  val obsMultiSliceStack: bool = materialized and slices.length() >= 2
}

module slice_real {
  import slice_core(BUG_UNDER_CLOSED = false, BUG_DROP_UNTOUCHED = false, BUG_REVERSE_STACK = false).*
}

module bugUnderClosedSlice {
  import slice_core(BUG_UNDER_CLOSED = true, BUG_DROP_UNTOUCHED = false, BUG_REVERSE_STACK = false).*
}

module bugDropUntouchedSymbol {
  import slice_core(BUG_UNDER_CLOSED = false, BUG_DROP_UNTOUCHED = true, BUG_REVERSE_STACK = false).*
}

module bugReverseStackOrder {
  import slice_core(BUG_UNDER_CLOSED = false, BUG_DROP_UNTOUCHED = false, BUG_REVERSE_STACK = true).*
}

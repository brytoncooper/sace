// -*- mode: Bluespec; -*-

/// SACE Model 2: N-Way Causal DAG Branch Merge (spec §5.4).
///
/// Models arbitrary N-way branch merges (N >= 2, e.g. 3-way, 4-way, 6-way, N-way)
/// over a real multi-parent commit DAG (including criss-cross merges!).
///
/// State-space discipline:
///   - Zero no-op commits, zero stuttering merges, zero ghost history counters
///   - Exact branch-initialization symmetry breaking (6x–24x smaller state space, zero lost behaviors)
///   - Exhaustive TLC runs in seconds; high-N (6-way+) verified via `quint run`
module merge {

  // ── Configuration ────────────────────────────────────────────────────────

  const BRANCHES: Set[str]
  const MAX_COMMITS: int
  const BUG: str  // "none" for real protocol

  pure val SYMS = Set("f", "g", "h")
  pure val CONTAINERS = Set("m1", "m2")
  pure val NAMESPACES = Set("val", "typ")

  // ── Data types ───────────────────────────────────────────────────────────

  type Sym = str
  type CommitId = int

  type Entry = {
    alive: bool,
    name: str,
    ns: str,
    ctr: str,
    bodyVer: int,           // commitId that last changed body/calls/contract
    metaVer: int,           // commitId that last changed name/ns/ctr/alive
    lastCommit: CommitId,   // commitId that last touched this symbol at all
    contract: int,          // major contract version
    calls: Sym -> int,      // callee -> contract version written against
    locals: Set[str],
  }

  type Snapshot = Sym -> Entry

  type Commit = {
    parents: Set[CommitId],
    ancestors: Set[CommitId],
    snap: Snapshot,
  }

  type MergeResult = {
    ok: bool,
    structuralConflict: bool,
    semanticConflict: bool,
    snap: Snapshot,
  }

  pure val gone0: Entry = {
    alive: false, name: "", ns: "val", ctr: "m1",
    bodyVer: 0, metaVer: 0, lastCommit: 0, contract: 0, calls: Map(), locals: Set(),
  }

  // ── Adapter validity on a snapshot ───────────────────────────────────────

  pure def callValid(s: Snapshot, caller: Sym, callee: Sym): bool = {
    val b = s.get(caller)
    val t = s.get(callee)
    val sameScope = b.ctr == t.ctr and b.ns == t.ns
    and {
      t.alive,
      b.calls.get(callee) == t.contract,
      not(sameScope and b.locals.contains(t.name)),
    }
  }

  pure def scopeUnique(s: Snapshot, x: Sym): bool = {
    val ex = s.get(x)
    SYMS.forall(y =>
      (x != y and s.get(y).alive) implies
        not(ex.ctr == s.get(y).ctr and ex.ns == s.get(y).ns and ex.name == s.get(y).name))
  }

  pure def snapshotValid(s: Snapshot): bool =
    SYMS.filter(x => s.get(x).alive).forall(x => and {
      s.get(x).calls.keys().forall(c => callValid(s, x, c)),
      scopeUnique(s, x),
    })

  // ── N-way causal merge (pure function of a SET of commit IDs) ────────────

  pure def strictlyBefore(dag: CommitId -> Commit, a: CommitId, b: CommitId): bool =
    a != b and dag.get(b).ancestors.contains(a)

  pure def maximalEntries(dag: CommitId -> Commit, cids: Set[CommitId], s: Sym): Set[Entry] = {
    val entries = cids.map(cid => dag.get(cid).snap.get(s))
    if (BUG == "ignore dominance") entries
    else entries.filter(e =>
      not(entries.exists(other => strictlyBefore(dag, e.lastCommit, other.lastCommit))))
  }

  pure def maxBodyVers(dag: CommitId -> Commit, es: Set[Entry]): Set[CommitId] = {
    val bvs = es.map(e => e.bodyVer)
    bvs.filter(v => not(bvs.exists(o => strictlyBefore(dag, v, o))))
  }

  pure def maxMetaVers(dag: CommitId -> Commit, es: Set[Entry]): Set[CommitId] = {
    val mvs = es.map(e => e.metaVer)
    mvs.filter(v => not(mvs.exists(o => strictlyBefore(dag, v, o))))
  }

  /// Merge one symbol across an arbitrary set of N commits.
  pure def mergeOneSym(dag: CommitId -> Commit, cids: Set[CommitId], s: Sym): { ok: bool, entry: Entry } = {
    val maxE = maximalEntries(dag, cids, s)
    if (maxE.size() == 1) {
      val winner = maxE.fold(gone0, (_, e) => e)
      { ok: true, entry: winner }
    } else if (BUG == "last writer wins") {
      val winner = maxE.fold(gone0, (acc, e) => if (e.lastCommit >= acc.lastCommit) e else acc)
      { ok: true, entry: winner }
    } else {
      // Orthogonal body vs. metadata merge:
      // 1 maximal body lineage + 1 maximal metadata lineage -> combine cleanly!
      val allAlive = maxE.forall(e => e.alive)
      val maxB = maxBodyVers(dag, maxE)
      val maxM = maxMetaVers(dag, maxE)
      if (BUG != "disable orthogonal merge" and allAlive and maxB.size() == 1 and maxM.size() == 1) {
        val bv = maxB.fold(0, (_, v) => v)
        val mv = maxM.fold(0, (_, v) => v)
        val bw = maxE.filter(e => e.bodyVer == bv).fold(gone0, (_, e) => e)
        val mw = maxE.filter(e => e.metaVer == mv).fold(gone0, (_, e) => e)
        {
          ok: true,
          entry: {
            ...bw,
            name: mw.name,
            ns: mw.ns,
            ctr: mw.ctr,
            metaVer: mw.metaVer,
            lastCommit: if (bw.lastCommit >= mw.lastCommit) bw.lastCommit else mw.lastCommit,
          },
        }
      } else {
        { ok: false, entry: gone0 }
      }
    }
  }

  /// Pure N-way merge of any non-empty set of commits `cids`.
  pure def mergeCommits(dag: CommitId -> Commit, cids: Set[CommitId]): MergeResult = {
    val parents = if (BUG == "ignore dominance") cids else
      cids.filter(p => not(cids.exists(q => strictlyBefore(dag, p, q))))
    val perSym = SYMS.mapBy(s => mergeOneSym(dag, parents, s))
    val structOk = SYMS.forall(s => perSym.get(s).ok)
    val mergedSnap = SYMS.mapBy(s => perSym.get(s).entry)
    val semOk = BUG == "skip semantic check" or parents.size() == 1 or
      SYMS.filter(x => mergedSnap.get(x).alive).forall(x => and {
        mergedSnap.get(x).calls.keys().forall(callee =>
          callValid(mergedSnap, x, callee) or (
            not(mergedSnap.get(callee).alive) and
            parents.size() > 0 and parents.forall(p => {
              val parent = dag.get(p).snap
              parent.get(x).alive and parent.get(x).calls.keys().contains(callee) and
                not(parent.get(callee).alive)
            })
          )),
        scopeUnique(mergedSnap, x),
      })
    {
      ok: structOk and semOk,
      structuralConflict: not(structOk),
      semanticConflict: structOk and not(semOk),
      snap: mergedSnap,
    }
  }

  // ── State (minimal!) ─────────────────────────────────────────────────────

  var dag: CommitId -> Commit
  var heads: str -> CommitId
  var nextCid: CommitId
  var silentOverwrite: bool
  var falseConflict: bool

  action init = {
    val rootSnap: Snapshot = Map(
      "f" -> { ...gone0, alive: true, name: "f", ns: "val", ctr: "m1" },
      "g" -> { ...gone0, alive: true, name: "g", ns: "val", ctr: "m1", calls: Map("f" -> 0) },
      "h" -> gone0,
    )
    all {
      dag' = Map(0 -> { parents: Set(), ancestors: Set(0), snap: rootSnap }),
      heads' = BRANCHES.mapBy(_ => 0),
      nextCid' = 1,
      silentOverwrite' = false,
      falseConflict' = false,
    }
  }

  /// Exact symmetry breaking: initialize branches in order b1 -> b2 -> b3 -> b4...
  def symOrderOk(b: str): bool = and {
    (b == "b2" implies (not(BRANCHES.contains("b1")) or heads.get("b1") != 0)),
    (b == "b3" implies (not(BRANCHES.contains("b2")) or heads.get("b2") != 0)),
    (b == "b4" implies (not(BRANCHES.contains("b3")) or heads.get("b3") != 0)),
    (b == "b5" implies (not(BRANCHES.contains("b4")) or heads.get("b4") != 0)),
    (b == "b6" implies (not(BRANCHES.contains("b5")) or heads.get("b5") != 0)),
  }

  action commitOnBranch(b: str, newSnap: Snapshot): bool = {
    val parent = heads.get(b)
    val cid = nextCid
    val newCommit: Commit = {
      parents: Set(parent),
      ancestors: dag.get(parent).ancestors.union(Set(cid)),
      snap: newSnap,
    }
    all {
      nextCid <= MAX_COMMITS,
      symOrderOk(b),
      snapshotValid(newSnap),
      dag' = dag.put(cid, newCommit),
      heads' = heads.set(b, cid),
      nextCid' = cid + 1,
      silentOverwrite' = silentOverwrite,
      falseConflict' = falseConflict,
    }
  }

  // ── Focused branch edit actions (zero no-ops!) ───────────────────────────

  /// Edit g's body (toggle local "x" or toggle call to f).
  action editBody(b: str): bool = {
    val s0 = dag.get(heads.get(b)).snap
    val cid = nextCid
    val g0 = s0.get("g")
    nondet addLocal = Set(true, false).oneOf()
    val newLocals = if (addLocal) Set("x") else Set()
    val newCalls = if (addLocal) g0.calls else Map()
    all {
      newLocals != g0.locals or newCalls != g0.calls,
      commitOnBranch(b, s0.set("g", {
        ...g0, bodyVer: cid, lastCommit: cid, locals: newLocals, calls: newCalls,
      })),
    }
  }

  /// Breaking contract change on f (fixing all visible callers on this branch).
  action changeContractF(b: str): bool = {
    val s0 = dag.get(heads.get(b)).snap
    val cid = nextCid
    val callers = SYMS.filter(x => s0.get(x).alive and s0.get(x).calls.keys().contains("f"))
    val touched = callers.union(Set("f"))
    val newSnap = SYMS.mapBy(x =>
      if (not(touched.contains(x))) s0.get(x)
      else {
        val e = s0.get(x)
        { ...e,
          bodyVer: cid, lastCommit: cid,
          contract: if (x == "f") cid else e.contract,
          calls: if (e.calls.keys().contains("f")) e.calls.set("f", cid) else e.calls }
      })
    commitOnBranch(b, newSnap)
  }

  /// Rename f -> "x" or move f -> "m2" (tests orthogonal merge, shadowing, cross-container aliasing).
  action renameOrMoveF(b: str): bool = {
    val s0 = dag.get(heads.get(b)).snap
    val cid = nextCid
    val f0 = s0.get("f")
    nondet doRename = Set(true, false).oneOf()
    val updated =
      if (doRename) { ...f0, name: "x", metaVer: cid, lastCommit: cid }
      else { ...f0, ctr: "m2", metaVer: cid, lastCommit: cid }
    all {
      (doRename and f0.name != "x") or (not(doRename) and f0.ctr != "m2"),
      commitOnBranch(b, s0.set("f", updated)),
    }
  }

  /// Create symbol h (with optional call to f, and choice of name/namespace).
  action createH(b: str): bool = {
    val s0 = dag.get(heads.get(b)).snap
    val cid = nextCid
    nondet name = Set("x", "f").oneOf()
    nondet ns = NAMESPACES.oneOf()
    nondet callsF = Set(true, false).oneOf()
    val callsMap = if (callsF) Map("f" -> s0.get("f").contract) else Map()
    all {
      not(s0.get("h").alive),
      commitOnBranch(b, s0.set("h", {
        alive: true, name: name, ns: ns, ctr: "m1",
        bodyVer: cid, metaVer: cid, lastCommit: cid,
        contract: 0, calls: callsMap, locals: Set(),
      })),
    }
  }

  /// N-way merge of any subset `bs` (size >= 2) with >= 2 distinct commits onto `target`.
  action nWayMerge(target: str): bool = {
    nondet bs = BRANCHES.powerset().filter(s => s.size() >= 2).oneOf()
    val cids = bs.map(b => heads.get(b))
    val res = mergeCommits(dag, cids)
    val cid = nextCid
    val unionAnc = cids.fold(Set(cid), (acc, p) => acc.union(dag.get(p).ancestors))
    val hadTrueBodyConflict = SYMS.exists(s => {
      val es = cids.map(c => dag.get(c).snap.get(s))
      maxBodyVers(dag, es).size() >= 2
    })
    val allDominated = SYMS.forall(s => {
      val es = cids.map(c => dag.get(c).snap.get(s))
      val trueMax = es.filter(e =>
        not(es.exists(o => strictlyBefore(dag, e.lastCommit, o.lastCommit))))
      trueMax.size() == 1
    })
    val stampedSnap = SYMS.mapBy(s => {
      val e = res.snap.get(s)
      val maxE = maximalEntries(dag, cids, s)
      if (maxE.size() > 1) { ...e, lastCommit: cid } else e
    })
    val newCommit: Commit = {
      parents: cids,
      ancestors: unionAnc,
      snap: stampedSnap,
    }
    val nextSilent = silentOverwrite or (res.ok and hadTrueBodyConflict)
    val nextFalse = falseConflict or (res.structuralConflict and allDominated)
    all {
      nextCid <= MAX_COMMITS,
      bs.contains(target),
      cids.size() >= 2,
      // Only take the transition if it lands a merge OR surfaces an invariant flag (no stuttering!)
      res.ok or nextSilent != silentOverwrite or nextFalse != falseConflict,
      silentOverwrite' = nextSilent,
      falseConflict' = nextFalse,
      if (res.ok) all {
        dag' = dag.put(cid, newCommit),
        heads' = heads.set(target, cid),
        nextCid' = cid + 1,
      } else all {
        dag' = dag,
        heads' = heads,
        nextCid' = nextCid,
      },
    }
  }

  action step = {
    nondet b = BRANCHES.oneOf()
    any {
      editBody(b),
      changeContractF(b),
      renameOrMoveF(b),
      createH(b),
      nWayMerge(b),
    }
  }

  // ── Safety & Algebraic Invariants ────────────────────────────────────────

  val allBranchesSound = BRANCHES.forall(b => snapshotValid(dag.get(heads.get(b)).snap))
  val noSilentOverwrite = not(silentOverwrite)
  val dominanceNoFalseConflict = not(falseConflict)

  /// Idempotence: adding any ancestor of any branch to the N-way merge yields the exact same result.
  val mergeIsIdempotent = {
    val allCids = BRANCHES.map(b => heads.get(b))
    val baseRes = mergeCommits(dag, allCids)
    allCids.forall(c =>
      dag.get(c).ancestors.forall(anc =>
        mergeCommits(dag, allCids.union(Set(anc))) == baseRes))
  }
  // Imported snapshots can contain foreign provenance and already-dangling edges.
  pure val importedMergeRules = {
    val f = { ...gone0, alive: true, name: "f" }
    val g = { ...gone0, alive: true, name: "g" }
    val h = { ...gone0, alive: true, name: "h" }
    val root = Map("f" -> f, "g" -> g, "h" -> h)
    val restored = root.set("f", { ...f, bodyVer: 1, metaVer: 1, lastCommit: 1 })
    val tip = root.set("f", { ...f, bodyVer: 3, metaVer: 3, lastCommit: 3 })
    val imported = Map(
      0 -> { parents: Set(), ancestors: Set(0), snap: root },
      1 -> { parents: Set(0), ancestors: Set(0, 1), snap: restored },
      2 -> { parents: Set(0), ancestors: Set(0, 2), snap: restored },
      3 -> { parents: Set(2), ancestors: Set(0, 2, 3), snap: tip },
    )
    val caller = { ...h, bodyVer: 1, lastCommit: 1, calls: Map("g" -> 0) }
    val removed = { ...gone0, metaVer: 2, lastCommit: 2 }
    val baseline = root.set("h", caller).set("g", removed)
    val inherited = Map(
      0 -> { parents: Set(), ancestors: Set(0), snap: baseline },
      1 -> { parents: Set(0), ancestors: Set(0, 1), snap: baseline },
      2 -> { parents: Set(0), ancestors: Set(0, 2), snap: baseline },
    )
    val introduced = Map(
      0 -> { parents: Set(), ancestors: Set(0), snap: root },
      1 -> { parents: Set(0), ancestors: Set(0, 1), snap: root.set("h", caller) },
      2 -> { parents: Set(0), ancestors: Set(0, 2), snap: root.set("g", removed) },
    )
    val fastForward = mergeCommits(imported, Set(2, 3))
    and {
      fastForward.ok and fastForward.snap == tip,
      mergeCommits(inherited, Set(1, 2)).ok,
      mergeCommits(introduced, Set(1, 2)).semanticConflict,
    }
  }

  // ── DAG hardening (issue #26) ────────────────────────────────────────────
  //
  // `mergeDag` in `crates/sace-engine/src/dag.rs` + `merge.rs`. A commit id here is allocated by
  // `nextCid`, strictly above every parent, so it doubles as the commit `seq` (generation number)
  // that every store writer must stamp (`check_commit_seq`).

  /// `seq` strictly increases along every parent edge (the store-enforced commit generation).
  val seqMonotonic = dag.keys().forall(c => dag.get(c).parents.forall(p => p < c))

  /// `a ∈ ancestors(b)` answered by a walk from `b` that never expands a commit whose `seq` is
  /// below `seq(a)` (`CommitGraph::is_ancestor`): bounded by the commits above the floor, not
  /// by the whole history.
  pure def boundedReach(d: CommitId -> Commit, a: CommitId, b: CommitId): bool = {
    val floor = if (BUG == "prune off by one") a + 1 else a
    val reached = 0.to(MAX_COMMITS).fold(Set(b), (acc, _) =>
      acc.union(acc.filter(c => c > floor)
        .map(c => d.get(c).parents).flatten().filter(p => p >= floor)))
    a == b or reached.contains(a)
  }

  /// The pruned walk agrees with the full ancestor sets on every pair of commits.
  val boundedAncestryExact = dag.keys().forall(a => dag.keys().forall(b =>
    boundedReach(dag, a, b) == dag.get(b).ancestors.contains(a)))

  /// Merge bases: maximal common ancestors of `cids`, through the bounded walk.
  pure def mergeBases(d: CommitId -> Commit, cids: Set[CommitId]): Set[CommitId] = {
    val common = d.keys().filter(a => cids.forall(c => boundedReach(d, a, c)))
    common.filter(a => not(common.exists(o => a != o and boundedReach(d, a, o))))
  }

  /// 3-way `external_imports` merge against ONE base (`merge_container_against`): the base
  /// minus every branch's removals, plus every branch's additions.
  pure def mergeImports(base: Set[str], vs: Set[Set[str]]): Set[str] = {
    val removed = vs.fold(Set(), (acc, v) => acc.union(base.exclude(v)))
    val added = vs.fold(Set(), (acc, v) => acc.union(v.exclude(base)))
    base.exclude(removed).union(added)
  }

  /// `AllBasesAgree` (`merge_container_all_bases`): merge against EVERY base and accept only a
  /// result every base agrees on. The planted bug is the old lowest-commit-id tie-break.
  pure def mergeCtrAllBases(ctr: CommitId -> Set[str], bases: Set[CommitId],
                            vs: Set[Set[str]]): { ok: bool, imports: Set[str] } = {
    val results = bases.map(b => mergeImports(ctr.get(b), vs))
    if (BUG == "lowest base tie-break") {
      val lowest = bases.fold(MAX_COMMITS + 100, (m, b) => if (b < m) b else m)
      { ok: true, imports: mergeImports(ctr.get(lowest), vs) }
    } else if (results.size() == 1) {
      { ok: true, imports: results.fold(Set(), (_, r) => r) }
    } else {
      { ok: false, imports: Set() }
    }
  }

  /// Merge-commit parents (`target_first_parents`): the target HEAD first, then the others.
  pure def mergeParentList(target: CommitId, branches: Set[CommitId]): List[CommitId] = {
    val everyCid = branches.union(Set(target))
    if (BUG == "lowest id first parent") {
      val low = everyCid.fold(MAX_COMMITS + 100, (m, b) => if (b < m) b else m)
      everyCid.exclude(Set(low)).fold(List(low), (acc, c) => acc.append(c))
    } else {
      branches.exclude(Set(target)).fold(List(target), (acc, c) => acc.append(c))
    }
  }

  /// First-parent chain of `tip` (reflexive); `fp` maps a root to itself.
  pure def fpChain(fp: CommitId -> CommitId, tip: CommitId): Set[CommitId] =
    0.to(MAX_COMMITS + 4).fold(Set(tip), (acc, _) => acc.union(acc.map(c => fp.get(c))))

  /// `classify_fast_forward`: 0 UpToDate, 1 FirstParent, 2 NotFirstParent, 3 Diverged.
  pure def classifyFf(d: CommitId -> Commit, fp: CommitId -> CommitId,
                      target: CommitId, c: CommitId): int =
    if (d.get(target).ancestors.contains(c)) 0
    else if (BUG == "ancestor fast-forward" and d.get(c).ancestors.contains(target)) 1
    else if (fpChain(fp, c).contains(target)) 1
    else if (d.get(c).ancestors.contains(target)) 2
    else 3

  /// `CommitGraph::first_parent_merge_point`: the commit `m` on `target`'s first-parent chain
  /// that brought `lb` in (`lb` reaches `m` but not `m`'s first parent). Its first parent is
  /// the target's pre-merge HEAD.
  pure def mergePoint(d: CommitId -> Commit, fp: CommitId -> CommitId,
                      target: CommitId, lb: CommitId): CommitId =
    fpChain(fp, target).fold(target, (acc, m) =>
      if (d.get(m).ancestors.contains(lb) and
          (fp.get(m) == m or not(d.get(fp.get(m)).ancestors.contains(lb)))) m else acc)

  /// `PreviouslyUndoneMerge` (`undone_merges`) for one symbol with per-commit `body` and body
  /// provenance `bv`: the branch's body commit reached the target through a second parent, the
  /// target then restored the body it had BEFORE that merge (the merge point's first parent,
  /// issue #257: also after a multi-commit branch), and the branch has not seen that undo.
  /// Planted bug `lb first parent`: the old rule compared against `lb`'s own first parent.
  pure def undoneMerge(d: CommitId -> Commit, fp: CommitId -> CommitId,
                       body: CommitId -> int, bv: CommitId -> CommitId,
                       target: CommitId, branch: CommitId): bool = {
    val lb = bv.get(branch)
    val u = bv.get(target)
    val preMerge = if (BUG == "lb first parent") fp.get(lb) else fp.get(mergePoint(d, fp, target, lb))
    and {
      BUG != "silently keep undone",
      body.get(target) != body.get(branch),
      lb != u,
      d.get(u).ancestors.contains(lb),
      d.get(target).ancestors.contains(lb),
      not(d.get(branch).ancestors.contains(u)),
      not(fpChain(fp, target).contains(lb)),
      body.get(target) == body.get(preMerge),
    }
  }

  pure def node(parents: Set[CommitId], ancestors: Set[CommitId]): Commit =
    { parents: parents, ancestors: ancestors, snap: Map() }

  /// Concrete DAG hardening scenarios (criss-cross, second parent, revert-then-remerge).
  pure val dagHardeningRules = {
    // Criss-cross: A=1 and B=2 fork from 0; X=3 = merge(A, B), Y=4 = merge(B, A).
    val criss = Map(
      0 -> node(Set(), Set(0)),
      1 -> node(Set(0), Set(0, 1)),
      2 -> node(Set(0), Set(0, 2)),
      3 -> node(Set(1, 2), Set(0, 1, 2, 3)),
      4 -> node(Set(1, 2), Set(0, 1, 2, 4)),
    )
    val bases = mergeBases(criss, Set(3, 4))
    val ctr = Map(0 -> Set(), 1 -> Set("a"), 2 -> Set(), 3 -> Set("a"), 4 -> Set())
    val disagree = mergeCtrAllBases(ctr, bases, Set(ctr.get(3), ctr.get(4)))
    val agree = mergeCtrAllBases(ctr, bases, Set(Set("a")))
    // Second parent: side=2 merged a=1 through its SECOND parent (3); a2=4 extends a.
    val side = Map(
      0 -> node(Set(), Set(0)),
      1 -> node(Set(0), Set(0, 1)),
      2 -> node(Set(0), Set(0, 2)),
      3 -> node(Set(2, 1), Set(0, 1, 2, 3)),
      4 -> node(Set(1), Set(0, 1, 4)),
    )
    val sideFp = Map(0 -> 0, 1 -> 0, 2 -> 0, 3 -> 2, 4 -> 1)
    // Revert-then-remerge: feature=1 merged into main as 2 (first parent 0), main reverts it
    // in 3, the feature keeps going in 4. `own`: main's own change 1, reverted in 3.
    val rev = Map(
      0 -> node(Set(), Set(0)),
      1 -> node(Set(0), Set(0, 1)),
      2 -> node(Set(0, 1), Set(0, 1, 2)),
      3 -> node(Set(2), Set(0, 1, 2, 3)),
      4 -> node(Set(1), Set(0, 1, 4)),
    )
    val revFp = Map(0 -> 0, 1 -> 0, 2 -> 0, 3 -> 2, 4 -> 1)
    val own = Map(
      0 -> node(Set(), Set(0)),
      1 -> node(Set(0), Set(0, 1)),
      2 -> node(Set(1), Set(0, 1, 2)),
      3 -> node(Set(1), Set(0, 1, 3)),
    )
    val ownFp = Map(0 -> 0, 1 -> 0, 2 -> 1, 3 -> 1)
    val body = Map(0 -> 0, 1 -> 1, 2 -> 1, 3 -> 0, 4 -> 1)
    val bv = Map(0 -> 0, 1 -> 1, 2 -> 1, 3 -> 3, 4 -> 1)
    // Multi-commit revert (issue #257): the feature edits the symbol in 1 and again in 2, main
    // merges 2 as 3 (first parent 0), reverts to 0's body in 4, the feature goes on in 5.
    val multi = Map(
      0 -> node(Set(), Set(0)),
      1 -> node(Set(0), Set(0, 1)),
      2 -> node(Set(1), Set(0, 1, 2)),
      3 -> node(Set(0, 2), Set(0, 1, 2, 3)),
      4 -> node(Set(3), Set(0, 1, 2, 3, 4)),
      5 -> node(Set(2), Set(0, 1, 2, 5)),
    )
    val multiFp = Map(0 -> 0, 1 -> 0, 2 -> 1, 3 -> 0, 4 -> 3, 5 -> 2)
    val multiBody = Map(0 -> 0, 1 -> 1, 2 -> 2, 3 -> 2, 4 -> 0, 5 -> 2)
    val multiBv = Map(0 -> 0, 1 -> 1, 2 -> 2, 3 -> 2, 4 -> 4, 5 -> 2)
    and {
      bases == Set(1, 2),
      not(disagree.ok),
      agree.ok and agree.imports == Set("a"),
      mergeParentList(3, Set(1)).head() == 3,
      mergeParentList(3, Set(1)).length() == 2,
      classifyFf(side, sideFp, 1, 0) == 0,
      classifyFf(side, sideFp, 1, 4) == 1,
      classifyFf(side, sideFp, 1, 3) == 2,
      classifyFf(side, sideFp, 4, 3) == 3,
      undoneMerge(rev, revFp, body, bv, 3, 4),
      not(undoneMerge(own, ownFp, body, bv, 3, 2)),
      mergePoint(multi, multiFp, 4, 2) == 3,
      undoneMerge(multi, multiFp, multiBody, multiBv, 4, 5),
    }
  }

  // ── Issue #280: layout vs content, intra-body line merge, deletion & container merges ──
  //
  // `merge.rs` `three_way_symbol` / `merge_rank` / `merge3` / `merge_container_against`. A
  // symbol version is split into semantic content (`alive` + a body of `REGIONS` aligned line
  // regions, the abstraction of a `diff3` alignment) and layout (`rank`). Every property below
  // is checked EXHAUSTIVELY over the small domains (each pure val quantifies over all inputs).

  pure val REGIONS = 0.to(1)
  pure val VALS = 0.to(2)
  pure val RANKS = 0.to(2)

  type SymV = { alive: bool, body: int -> int, rank: int }
  type SymMerge = { ok: bool, sym: SymV }

  pure val BODIES: Set[int -> int] = REGIONS.setOfMaps(VALS)

  /// 3-way pick of one value: one side changed it -> that side; both identically -> it; two
  /// different changes -> conflict.
  pure def pick3(base: int, a: int, b: int): { ok: bool, v: int } =
    if (a == base) { ok: true, v: b }
    else if (b == base or a == b) { ok: true, v: a }
    else { ok: false, v: base }

  /// `merge_rank`: layout is merged on its own and never conflicts.
  pure def mergeRank(base: int, a: int, b: int): int =
    if (a == base) b else if (b == base) a else if (a > b) a else b

  /// `merge_text` abstraction: region-wise `pick3` (non-overlapping line edits combine).
  /// Planted `no line merge`: the body is one opaque value (any dual edit conflicts).
  pure def mergeBody(base: int -> int, a: int -> int, b: int -> int): { ok: bool, body: int -> int } =
    if (BUG == "no line merge") {
      if (a == base) { ok: true, body: b }
      else if (b == base or a == b) { ok: true, body: a }
      else { ok: false, body: base }
    } else {
      val picks = REGIONS.mapBy(r => pick3(base.get(r), a.get(r), b.get(r)))
      { ok: REGIONS.forall(r => picks.get(r).ok), body: REGIONS.mapBy(r => picks.get(r).v) }
    }

  /// `three_way_symbol` for an alive base. Planted `rank as content`: a rank difference is
  /// treated as a content change (the pre-#280 provenance stamping).
  pure def mergeSym(base: SymV, a: SymV, b: SymV): SymMerge = {
    val rank = mergeRank(base.rank, a.rank, b.rank)
    val rejected = { ok: false, sym: base }
    if (BUG == "rank as content" and a.rank != b.rank and a.rank != base.rank and b.rank != base.rank) rejected
    else if (not(a.alive) and not(b.alive)) { ok: true, sym: { ...a, rank: rank } }
    else if (not(a.alive)) (if (b.body == base.body) { ok: true, sym: { ...a, rank: rank } } else rejected)
    else if (not(b.alive)) (if (a.body == base.body) { ok: true, sym: { ...b, rank: rank } } else rejected)
    else {
      val m = mergeBody(base.body, a.body, b.body)
      if (m.ok) { ok: true, sym: { alive: true, body: m.body, rank: rank } } else rejected
    }
  }

  /// A manual resolution: `delete` -> tombstone; otherwise the given body. Planted
  /// `no delete resolution`: a deletion can only be expressed by resurrecting the body.
  pure def resolveSym(m: SymMerge, base: SymV, delete: bool, body: int -> int): SymV =
    if (m.ok) m.sym
    else if (delete and BUG != "no delete resolution") { ...base, alive: false }
    else { ...base, alive: true, body: body }

  /// `merge_container_against` for `external_imports`: `merge3` + `unordered_chunk_merge`
  /// (`merge3.rs`) over `(statement key, version)` lines, one chunk for the whole list (a finer
  /// `diff3` chunking only fails closed more often). The chunk keeps the base lines neither side
  /// removed plus both sides' additions, and fails closed when a base line BOTH sides removed is
  /// not replaced identically (issue #296). Planted `import delete drop`: the pre-#296 rule,
  /// which only failed when BOTH sides also added something, so delete vs. modify kept the edit
  /// and silently dropped the deletion. Planted `union imports`: no check at all (pre-#280).
  pure val KEYS = 0.to(1)
  pure def importVer(s: Set[(int, int)], k: int): int =
    s.fold(0, (acc, l) => if (l._1 == k) l._2 else acc)
  pure def mergeImports3(base: Set[(int, int)], a: Set[(int, int)], b: Set[(int, int)]): { ok: bool, lines: Set[(int, int)] } = {
    val removedA = base.exclude(a)
    val removedB = base.exclude(b)
    val addedA = a.exclude(base)
    val addedB = b.exclude(base)
    val bothRemoved = removedA.intersect(removedB).size() > 0
    val conflict =
      if (BUG == "union imports") false
      else if (BUG == "import delete drop") bothRemoved and addedA.size() > 0 and addedB.size() > 0 and addedA != addedB
      else bothRemoved and addedA != addedB
    { ok: not(conflict), lines: base.exclude(removedA.union(removedB)).union(addedA).union(addedB) }
  }
  /// What a clean import merge must hold, per BASE line `x` (statement key `x._1`): a side
  /// that dropped `x` replaced it by its new lines of that key (none: it deleted `x`). Kept by
  /// both: kept. Dropped by one side: gone, that side's replacement present. Dropped by both: the
  /// two replacements agree (else one side's edit or deletion would be silently lost). The result
  /// holds nothing else, and every line either side added.
  pure def importSpecOk(base: Set[(int, int)], a: Set[(int, int)], b: Set[(int, int)], m: Set[(int, int)]): bool = {
    val addedA = a.exclude(base)
    val addedB = b.exclude(base)
    and {
      base.forall(x => {
        val ra = addedA.filter(l => l._1 == x._1)
        val rb = addedB.filter(l => l._1 == x._1)
        if (a.contains(x) and b.contains(x)) m.contains(x)
        else if (a.contains(x)) not(m.contains(x)) and rb.subseteq(m)
        else if (b.contains(x)) not(m.contains(x)) and ra.subseteq(m)
        else ra == rb and not(m.contains(x))
      }),
      addedA.union(addedB).subseteq(m),
      m.forall(l => (a.contains(l) and b.contains(l)) or addedA.contains(l) or addedB.contains(l)),
    }
  }
  /// Import sets with at most one version per statement key.
  pure val IMPORTS: Set[Set[(int, int)]] =
    KEYS.setOfMaps(0.to(2)).map(m => KEYS.filter(k => m.get(k) != 0).map(k => (k, m.get(k))))

  pure def live(body: int -> int, rank: int): SymV = { alive: true, body: body, rank: rank }

  pure val contentRankRules = and {
    // (1) Layout-only divergence never conflicts and keeps the content.
    BODIES.forall(body => RANKS.forall(r0 => RANKS.forall(ra => RANKS.forall(rb => {
      val m = mergeSym(live(body, r0), live(body, ra), live(body, rb))
      m.ok and m.sym.body == body and m.sym.rank == mergeRank(r0, ra, rb)
    })))),
    // (2) One-sided content changes win, whatever the layout did.
    BODIES.forall(b0 => BODIES.forall(b1 => RANKS.forall(ra => RANKS.forall(rb => {
      val m = mergeSym(live(b0, 0), live(b1, ra), live(b0, rb))
      m.ok and m.sym.body == b1
    })))),
    // (3) Deleting a symbol the other side only moved deletes it; delete vs modify conflicts.
    BODIES.forall(b0 => BODIES.forall(b1 => RANKS.forall(rb => {
      val m = mergeSym(live(b0, 0), { alive: false, body: b0, rank: 0 }, live(b1, rb))
      if (b1 == b0) m.ok and not(m.sym.alive) else not(m.ok)
    }))),
    // (4) Non-overlapping dual body edits line-merge; overlapping ones conflict (no silent
    //     overwrite); and the merge is commutative.
    BODIES.forall(b0 => BODIES.forall(ba => BODIES.forall(bb => {
      val m = mergeSym(live(b0, 0), live(ba, 0), live(bb, 0))
      val clean = REGIONS.forall(r => ba.get(r) == b0.get(r) or bb.get(r) == b0.get(r) or ba.get(r) == bb.get(r))
      and {
        m.ok == clean,
        m.ok implies REGIONS.forall(r => m.sym.body.get(r) == (if (ba.get(r) != b0.get(r)) ba.get(r) else bb.get(r))),
        m == mergeSym(live(b0, 0), live(bb, 0), live(ba, 0)),
      }
    }))),
    // (5) A deletion resolution deletes (never forces a resurrection).
    BODIES.forall(b1 => BODIES.forall(b2 => {
      val base = live(REGIONS.mapBy(_ => 0), 0)
      val m = mergeSym(base, { alive: false, body: base.body, rank: 0 }, live(b1, 0))
      m.ok or not(resolveSym(m, base, true, b2).alive)
    })),
    // (6) Imports: a clean merge keeps each base statement at its 3-way pick (never two
    //     versions, never a lost edit or deletion) and every new line; commutative.
    IMPORTS.forall(i0 => IMPORTS.forall(ia => IMPORTS.forall(ib => {
      val m = mergeImports3(i0, ia, ib)
      and {
        m.ok implies importSpecOk(i0, ia, ib, m.lines),
        m == mergeImports3(i0, ib, ia),
        // Edits of different base statements always combine.
        (i0.exclude(ia).intersect(i0.exclude(ib)).size() == 0) implies m.ok,
      }
    }))),
    // (7) Delete vs. modify of one import statement conflicts, in either order (issue #296).
    IMPORTS.forall(i0 => KEYS.forall(k => 1.to(2).forall(v => {
      val edited = i0.filter(l => l._1 != k).union(Set((k, v)))
      val deleted = i0.filter(l => l._1 != k)
      (importVer(i0, k) != 0 and importVer(i0, k) != v) implies and {
        not(mergeImports3(i0, edited, deleted).ok),
        not(mergeImports3(i0, deleted, edited).ok),
      }
    }))),
  }

  /// The reference 3-way symbol merge (no planted bug): what `three_way_symbol` must decide.
  pure def symSpec(base: SymV, a: SymV, b: SymV): SymMerge = {
    val rank = mergeRank(base.rank, a.rank, b.rank)
    val rejected = { ok: false, sym: base }
    if (not(a.alive) and not(b.alive)) { ok: true, sym: { ...a, rank: rank } }
    else if (not(a.alive)) (if (b.body == base.body) { ok: true, sym: { ...a, rank: rank } } else rejected)
    else if (not(b.alive)) (if (a.body == base.body) { ok: true, sym: { ...b, rank: rank } } else rejected)
    else {
      val picks = REGIONS.mapBy(r => pick3(base.body.get(r), a.body.get(r), b.body.get(r)))
      if (REGIONS.forall(r => picks.get(r).ok))
        { ok: true, sym: { alive: true, body: REGIONS.mapBy(r => picks.get(r).v), rank: rank } }
      else rejected
    }
  }

  // ── Observations (reachability) ──────────────────────────────────────────

  val obsMerged = dag.keys().exists(c => dag.get(c).parents.size() >= 2)
  val obsThreeWayMerge = dag.keys().exists(c => dag.get(c).parents.size() >= 3)
  val obsFourWayMerge = dag.keys().exists(c => dag.get(c).parents.size() >= 4)
  val obsOrthogonalMerged = dag.keys().exists(c =>
    dag.get(c).parents.size() >= 2 and
    dag.get(c).snap.get("f").name == "x" and
    dag.get(c).snap.get("f").contract > 0)
}

// ── Configurations ───────────────────────────────────────────────────────────

module real3 {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "none").*
}

module real4 {
  import merge(BRANCHES = Set("b1", "b2", "b3", "b4"), MAX_COMMITS = 4, BUG = "none").*
}

module sim6 {
  import merge(BRANCHES = Set("b1", "b2", "b3", "b4", "b5", "b6"), MAX_COMMITS = 10, BUG = "none").*
}

// ── Planted bugs (each MUST fail!) ───────────────────────────────────────────

module bugSkipSemantic   { import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "skip semantic check").* }
module bugLastWriterWins { import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "last writer wins").* }
module bugIgnoreDom      { import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "ignore dominance").* }


// Issue #26 DAG hardening: each planted bug MUST violate `boundedAncestryExact` or `dagHardeningRules`.
module bugPruneOffByOne {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "prune off by one").*
}

module bugLowestBase {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "lowest base tie-break").*
}

module bugLowestFirstParent {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "lowest id first parent").*
}

module bugAncestorFf {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "ancestor fast-forward").*
}

module bugKeepUndone {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "silently keep undone").*
}

// Issue #257: comparing against the branch commit's own first parent misses the revert of a
// multi-commit branch.
module bugLbFirstParent {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "lb first parent").*
}

// Issue #280: each planted bug MUST violate `contentRankRules`.
module bugRankAsContent {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "rank as content").*
}

module bugNoLineMerge {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "no line merge").*
}

module bugUnionImports {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "union imports").*
}

module bugNoDeleteResolution {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "no delete resolution").*
}

// ── Issue #296: content / layout / import merges INSIDE the DAG state machine ────────────
//
// `contentRankRules` checks the merge functions pointwise. Here the same functions decide real
// merges of the commit DAG above over many steps: branches commit content edits (a symbol's
// body regions, its rank, its deletion) and import-statement edits (edit, delete, add) on top
// of each other, then merge against their merge base; a merge lands only when the symbol AND
// the import merge are clean. After every step:
//   - `contentNoSilentLoss`: every landed merge equals the per-statement / per-region 3-way
//     reference (`symSpec`, `importSpecOk`): no edit or deletion silently dropped;
//   - `contentNoFalseConflict`: a symbol merge the reference accepts never conflicts.
module contentMachine {
  const CBUG: str
  import merge(BRANCHES = Set("b1", "b2"), MAX_COMMITS = 6, BUG = CBUG).*

  var content: CommitId -> SymV
  var imports: CommitId -> Set[(int, int)]
  var contentLost: bool
  var contentFalseConflict: bool

  action cInit = all {
    init,
    content' = Map(0 -> live(REGIONS.mapBy(_ => 0), 0)),
    imports' = Map(0 -> Set((0, 1))),
    contentLost' = false,
    contentFalseConflict' = false,
  }

  /// A content-only commit on `b` (its DAG symbols unchanged).
  action contentCommit(b: str, sym: SymV, lines: Set[(int, int)]): bool = all {
    commitOnBranch(b, dag.get(heads.get(b)).snap),
    content' = content.put(nextCid, sym),
    imports' = imports.put(nextCid, lines),
    contentLost' = contentLost,
    contentFalseConflict' = contentFalseConflict,
  }

  /// Edit one body region, move the symbol (rank), or delete it.
  action editSym(b: str): bool = {
    val cur = content.get(heads.get(b))
    nondet kind = Set("body", "rank", "delete").oneOf()
    nondet r = REGIONS.oneOf()
    nondet v = VALS.oneOf()
    nondet rank = RANKS.oneOf()
    val edited =
      if (kind == "body") { ...cur, body: cur.body.set(r, v) }
      else if (kind == "rank") { ...cur, rank: rank }
      else { ...cur, alive: false }
    all { cur.alive, edited != cur, contentCommit(b, edited, imports.get(heads.get(b))) }
  }

  /// Edit (re-version), delete or add one import statement.
  action editImports(b: str): bool = {
    val cur = imports.get(heads.get(b))
    nondet kind = Set("edit", "delete", "add").oneOf()
    nondet k = KEYS.oneOf()
    nondet v = 1.to(2).oneOf()
    val present = importVer(cur, k) != 0
    val others = cur.filter(l => l._1 != k)
    val edited = if (kind == "delete") others else others.union(Set((k, v)))
    all {
      if (kind == "add") not(present) else present,
      edited != cur,
      contentCommit(b, content.get(heads.get(b)), edited),
    }
  }

  /// Merge the two (forked) branch heads into `target` against their merge base.
  action mergeContent(target: str): bool = {
    val c1 = heads.get("b1")
    val c2 = heads.get("b2")
    val common = dag.get(c1).ancestors.intersect(dag.get(c2).ancestors)
    val bases = common.filter(c => not(common.exists(o => strictlyBefore(dag, c, o))))
    val base = bases.fold(0, (acc, c) => if (c > acc) c else acc)
    val sm = mergeSym(content.get(base), content.get(c1), content.get(c2))
    val im = mergeImports3(imports.get(base), imports.get(c1), imports.get(c2))
    val spec = symSpec(content.get(base), content.get(c1), content.get(c2))
    val lost = not(spec.ok and sm.sym == spec.sym and
      importSpecOk(imports.get(base), imports.get(c1), imports.get(c2), im.lines))
    all {
      c1 != c2,
      not(strictlyBefore(dag, c1, c2)),
      not(strictlyBefore(dag, c2, c1)),
      bases.size() == 1,
      if (sm.ok and im.ok) all {
        nWayMerge(target),
        content' = content.put(nextCid, sm.sym),
        imports' = imports.put(nextCid, im.lines),
        contentLost' = (contentLost or lost),
        contentFalseConflict' = contentFalseConflict,
      } else all {
        // A conflict lands nothing; only surfacing a false conflict is a transition.
        not(contentFalseConflict),
        not(sm.ok) and spec.ok,
        dag' = dag,
        heads' = heads,
        nextCid' = nextCid,
        silentOverwrite' = silentOverwrite,
        falseConflict' = falseConflict,
        content' = content,
        imports' = imports,
        contentLost' = contentLost,
        contentFalseConflict' = true,
      },
    }
  }

  action cStep = {
    nondet b = BRANCHES.oneOf()
    any { editSym(b), editImports(b), mergeContent(b) }
  }

  val contentNoSilentLoss = not(contentLost)
  val contentNoFalseConflict = not(contentFalseConflict)
  val contentMachineRules = contentNoSilentLoss and contentNoFalseConflict
  /// Reachability: a merge lands after both branches edited content or imports.
  val obsContentMerged = dag.keys().exists(c =>
    dag.get(c).parents.size() >= 2 and
    dag.get(c).parents.forall(p => content.get(p) != content.get(0) or imports.get(p) != imports.get(0)))
}

module contentReal          { import contentMachine(CBUG = "none").* }
module contentBugDeleteDrop { import contentMachine(CBUG = "import delete drop").* }
module contentBugUnion      { import contentMachine(CBUG = "union imports").* }
module contentBugRank       { import contentMachine(CBUG = "rank as content").* }
module contentBugNoLine     { import contentMachine(CBUG = "no line merge").* }

// Issue #296: the pure rules catch the pre-#296 import chunk rule too.
module bugImportDeleteDrop {
  import merge(BRANCHES = Set("b1", "b2", "b3"), MAX_COMMITS = 3, BUG = "import delete drop").*
}

module mergeConformance {
  import merge(BRANCHES = Set("b1", "b2"), MAX_COMMITS = 8, BUG = "none").*

  var traceStep: int
  var traceOp: (str, str, str, str)
  var traceOutcome: str

  action traceInit = all {
    init,
    traceStep' = 0,
    traceOp' = ("init", "", "", ""),
    traceOutcome' = "Ok",
  }

  action record(op: (str, str, str, str), outcome: str): bool = all {
    traceStep' = traceStep + 1,
    traceOp' = op,
    traceOutcome' = outcome,
  }

  action localEdit(b: str, local: str): bool = {
    val snap = dag.get(heads.get(b)).snap
    val entry = { ...snap.get("g"), locals: Set(local), bodyVer: nextCid, lastCommit: nextCid }
    all {
      commitOnBranch(b, snap.set("g", entry)),
      record(("local", b, "g", local), "Ok"),
    }
  }

  action rename(b: str, sym: str, name: str): bool = {
    val snap = dag.get(heads.get(b)).snap
    val entry = { ...snap.get(sym), name: name, metaVer: nextCid, lastCommit: nextCid }
    all {
      commitOnBranch(b, snap.set(sym, entry)),
      record(("rename", b, sym, name), "Ok"),
    }
  }

  // Only successful merges (or invariant failures) advance the full model.
  // Observe conflict classes from the same pure merge decision.
  action attemptMerge: bool = {
    val result = mergeCommits(dag, Set(heads.get("b1"), heads.get("b2")))
    all {
      if (result.ok) nWayMerge("b1")
      else all {
        dag' = dag, heads' = heads, nextCid' = nextCid,
        silentOverwrite' = silentOverwrite, falseConflict' = falseConflict,
      },
      record(("merge", "b1", "b2", ""),
        if (result.ok) "Ok"
        else if (result.structuralConflict) "SymbolConflict"
        else "SemanticConflict"),
    }
  }

  action traceNext =
    if (traceStep == 0) localEdit("b1", "left")
    else if (traceStep == 1) rename("b2", "g", "x")
    else if (traceStep == 2) attemptMerge
    else if (traceStep == 3) rename("b2", "f", "x0")
    else if (traceStep == 4) rename("b1", "g", "x0")
    else if (traceStep == 5) attemptMerge
    else if (traceStep == 6) localEdit("b2", "right")
    else all { traceStep == 7, attemptMerge }
}

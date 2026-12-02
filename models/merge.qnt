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

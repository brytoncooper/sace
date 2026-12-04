// -*- mode: Bluespec; -*-

/// SACE Model 1 (v2): Language-Agnostic Core Commit Protocol (spec §3, §4.3, §5.1–§5.3).
///
/// Covers every core mechanism while staying fast in exhaustive TLC (seconds, not 30 minutes):
///   - Generic containers/scopes (`m1`, `m2`) and `move_symbol`
///   - Adapter-defined namespaces (`val`, `typ`) so value+type pairs legally coexist
///   - Parent-aware scope keys `(ctr, parent, ns, name)`: same-named members of distinct
///     structural parents legally coexist; same-named members of ONE parent collide (#278)
///   - Two distinct creatable symbols (`c1`, `c2`) to genuinely test concurrent-create name skew
///   - Same-container shadowing vs. cross-container auto-aliasing
///   - Interactive `rebase_tx` (solving the piggybacked-warning deadlock)
///   - Structural parent/child edges & intra-container derived contract updates
///   - Order-sensitive containers (concurrent reorder forces Phase 1 re-check)
///   - Sound static adapter vs. weak/dynamic adapter mode (proving unconditional core guarantees)
module commit {

  // ── Configuration ────────────────────────────────────────────────────────

  const AGENTS: Set[str]
  const ADAPTER_SOUND: bool  // true = static sound adapter; false = dynamic/partial adapter
  const MAX_COMMITS: int
  const MAX_RETRIES: int
  const BUG: str             // "none" for real protocol; any other value plants one bug

  pure val SYMS = Set("f", "g", "c1", "c2")
  pure val CONTAINERS = Set("m1", "m2")
  pure val NAMESPACES = Set("val", "typ")

  // ── Data types ───────────────────────────────────────────────────────────

  type Sym = str
  type Container = str
  type Namespace = str
  type Contract = { major: int, minor: int }

  type Entry = {
    alive: bool,
    name: str,
    ns: Namespace,
    ctr: Container,
    ver: int,               // commit seq that last wrote this symbol (0 = initial/uncreated)
    contract: Contract,     // public contract (may be inferred if derivesFrom != "")
    calls: Sym -> Contract, // resolved outgoing references and the contract written against
    fragile: bool,          // breaks on ANY contract change (even minor/compatible)
    locals: Set[str],       // local names (can shadow same-container same-namespace callees)
    parent: str,            // "" or structural parent symbol_id (e.g. class owning a method)
    needsChild: str,        // "" or required child symbol_id (e.g. class implements interface)
    derivesFrom: str,       // "" or same-container symbol whose contract this symbol inherits
    orderRank: int,         // position rank in container; must be > orderRank of any initDep
    initDep: str,           // "" or same-container symbol that must precede this symbol in order
  }

  type ContainerState = {
    orderVer: int,
    orderingSensitive: bool,
  }

  type Snapshot = {
    syms: Sym -> Entry,
    ctrs: Container -> ContainerState,
  }

  type Writes = Sym -> Entry

  type Phase = Idle | NeedsCheck | Checked

  type Tx = {
    phase: Phase,
    base: Snapshot,
    checked: Snapshot,
    writes: Writes,
    derivedWrites: Writes,
    orderTouched: Set[Container],
    retries: int,
  }

  pure val v0: Contract = { major: 0, minor: 0 }

  pure def gone(v: int): Entry = {
    alive: false, name: "", ns: "val", ctr: "m1", ver: v,
    contract: v0, calls: Map(), fragile: false, locals: Set(),
    parent: "", needsChild: "", derivesFrom: "", orderRank: 0, initDep: "",
  }

  pure def face(e: Entry): {
    alive: bool, name: str, ns: Namespace, ctr: Container,
    parent: str, contract: Contract
  } = {
    alive: e.alive, name: e.name, ns: e.ns, ctr: e.ctr,
    parent: e.parent, contract: e.contract,
  }

  pure def calleeFace(e: Entry): {
    alive: bool, name: str, ns: Namespace, ctr: Container,
    parent: str, contract: Contract
  } =
    if (BUG == "callee check ignores name and ctr")
      { ...face(e), name: "", ctr: "" }
    else face(e)

  // ── LanguageAdapter abstract rules ───────────────────────────────────────

  /// Scope key `(ctr, parent, ns, name)` (Rust `ScopeKey`, issue #278).
  pure def sameScopeKey(a: Entry, b: Entry): bool =
    a.ctr == b.ctr and a.parent == b.parent and a.ns == b.ns and a.name == b.name

  pure def scopeUnique(s: Snapshot, x: Sym): bool = {
    val ex = s.syms.get(x)
    SYMS.forall(y =>
      (x != y and s.syms.get(y).alive) implies not(sameScopeKey(ex, s.syms.get(y))))
  }

  pure def refsAlive(s: Snapshot, x: Sym): bool = {
    val ex = s.syms.get(x)
    and {
      ex.calls.keys().forall(callee => s.syms.get(callee).alive),
      ex.parent == "" or s.syms.get(ex.parent).alive,
      ex.derivesFrom == "" or s.syms.get(ex.derivesFrom).alive,
    }
  }

  pure def callValid(s: Snapshot, caller: Sym, callee: Sym): bool = {
    val body = s.syms.get(caller)
    val target = s.syms.get(callee)
    val writtenAgainst = body.calls.get(callee)
    val sameScope = body.ctr == target.ctr and body.ns == target.ns
    and {
      target.alive,
      if (not(ADAPTER_SOUND)) true
      else if (body.fragile) writtenAgainst == target.contract
      else writtenAgainst.major == target.contract.major,
      // Same-container same-namespace refs cannot be aliased -> local shadowing is illegal.
      // Cross-container refs are auto-aliased by projection.
      not(sameScope and body.locals.contains(target.name)),
    }
  }

  pure def symbolValid(s: Snapshot, x: Sym): bool = {
    val ex = s.syms.get(x)
    and {
      refsAlive(s, x),
      scopeUnique(s, x),
      ex.calls.keys().forall(callee => callValid(s, x, callee)),
      not(ADAPTER_SOUND) or ex.needsChild == "" or
        (s.syms.get(ex.needsChild).alive and s.syms.get(ex.needsChild).parent == x),
      not(ADAPTER_SOUND) or ex.derivesFrom == "" or
        ex.contract == s.syms.get(ex.derivesFrom).contract,
      not(ADAPTER_SOUND) or ex.initDep == "" or not(s.ctrs.get(ex.ctr).orderingSensitive) or
        (s.syms.get(ex.initDep).alive and
         (s.syms.get(ex.initDep).ctr != ex.ctr or s.syms.get(ex.initDep).orderRank < ex.orderRank)),
    }
  }

  pure def coreValid(s: Snapshot): bool =
    SYMS.filter(x => s.syms.get(x).alive).forall(x => and {
      refsAlive(s, x),
      scopeUnique(s, x),
    })

  pure def fullValid(s: Snapshot): bool =
    SYMS.filter(x => s.syms.get(x).alive).forall(x => symbolValid(s, x))

  // ── Impact & Overlay computation (Phase 1) ───────────────────────────────

  pure def applyWrites(s: Snapshot, w: Writes, dw: Writes, touchedCtrs: Set[Container], newVer: int): Snapshot = {
    val merged = SYMS.mapBy(x =>
      if (w.keys().contains(x)) w.get(x)
      else if (dw.keys().contains(x)) dw.get(x)
      else s.syms.get(x))
    val ctrs2 = CONTAINERS.mapBy(c =>
      if (touchedCtrs.contains(c)) { ...s.ctrs.get(c), orderVer: newVer }
      else s.ctrs.get(c))
    { syms: merged, ctrs: ctrs2 }
  }

  pure def computeDerived(s: Snapshot, w: Writes): Writes =
    if (BUG == "skip derived contract propagation") Map()
    else {
      val derivedSyms = SYMS.filter(x => and {
        not(w.keys().contains(x)),
        s.syms.get(x).alive,
        s.syms.get(x).derivesFrom != "",
        w.keys().contains(s.syms.get(x).derivesFrom),
        w.get(s.syms.get(x).derivesFrom).alive,
        w.get(s.syms.get(x).derivesFrom).contract != s.syms.get(x).contract,
      })
      derivedSyms.mapBy(x => {
        val src = w.get(s.syms.get(x).derivesFrom)
        { ...s.syms.get(x), contract: src.contract }
      })
    }

  pure def impactedBy(s: Snapshot, target: Sym): Set[Sym] =
    SYMS.filter(x => s.syms.get(x).alive and or {
      s.syms.get(x).calls.keys().contains(target),
      BUG != "skip structural parent impact" and s.syms.get(x).needsChild == target,
      // A structural member depends on its owner (e.g. a method on its class / impl block).
      s.syms.get(x).parent == target,
      s.syms.get(x).derivesFrom == target,
      s.syms.get(x).initDep == target,
    })

  pure def txValidate(s: Snapshot, w: Writes, dw: Writes, touchedCtrs: Set[Container]): bool = {
    val after = applyWrites(s, w, dw, touchedCtrs, 999)
    val allWritten = w.keys().union(dw.keys())
    val changedFace = allWritten.filter(x => face(after.syms.get(x)) != face(s.syms.get(x)))
    val impacted = changedFace.fold(Set(), (acc, x) => acc.union(impactedBy(after, x)))
    val orderMembers =
      if (BUG == "skip container order check") Set()
      else SYMS.filter(x => after.syms.get(x).alive and touchedCtrs.contains(after.syms.get(x).ctr))
    val toCheck =
      if (BUG == "skip impacted-dependent check") allWritten.union(orderMembers)
      else allWritten.union(impacted).union(orderMembers)
    toCheck.filter(x => after.syms.get(x).alive).forall(x => symbolValid(after, x))
  }

  // ── State (minimal: zero history sets!) ──────────────────────────────────

  var main: Snapshot
  var tx: str -> Tx
  var commitSeq: int
  var lostUpdate: bool
  var badReject: bool
  var rebased: bool
  // One-step witness: the agent whose commit/check was rejected by the last step ("" = none).
  var lastRejected: str

  pure val emptySnap: Snapshot = { syms: Map(), ctrs: Map() }
  pure val noTx: Tx = {
    phase: Idle, base: emptySnap, checked: emptySnap,
    writes: Map(), derivedWrites: Map(), orderTouched: Set(), retries: 0,
  }

  action init = {
    // f in m1 (val, rank 1), g in m1 (val, rank 2, calls f, initDep f, parent f, derivesFrom f)
    // c1 (A's fresh slot) and c2 (B's fresh slot) start uncreated.
    val initMain: Snapshot = {
      syms: Map(
        "f"  -> { ...gone(0), alive: true, name: "f", ns: "val", ctr: "m1", orderRank: 1 },
        "g"  -> { ...gone(0), alive: true, name: "g", ns: "val", ctr: "m1",
                  calls: Map("f" -> v0), parent: "f", derivesFrom: "f",
                  orderRank: 3, initDep: "f" },
        "c1" -> gone(0),
        "c2" -> gone(0),
      ),
      ctrs: Map(
        "m1" -> { orderVer: 0, orderingSensitive: true },
        "m2" -> { orderVer: 0, orderingSensitive: true },
      ),
    }
    all {
      main' = initMain,
      tx' = AGENTS.mapBy(_ => noTx),
      commitSeq' = 0,
      lostUpdate' = false,
      badReject' = false,
      rebased' = false,
      lastRejected' = "",
    }
  }

  // ── Focused actions (zero no-ops, exact symmetry cut at commitSeq == 0) ──

  pure def freshSlot(a: str): Sym = if (a == "A") "c1" else "c2"

  action begin(a: str, w: Writes, touchedCtrs: Set[Container]): bool = all {
    tx.get(a).phase == Idle,
    commitSeq < MAX_COMMITS,
    tx' = tx.set(a, {
      phase: NeedsCheck, base: main, checked: main,
      writes: w, derivedWrites: Map(), orderTouched: touchedCtrs, retries: 0,
    }),
    main' = main, commitSeq' = commitSeq, lostUpdate' = lostUpdate,
    badReject' = badReject, rebased' = rebased, lastRejected' = "",
  }

  /// Edit g's body: fragile/normal, add local "x", or drop/keep call to f.
  action beginEditG(a: str): bool = {
    val g0 = main.syms.get("g")
    nondet fragile = Set(true, false).oneOf()
    nondet hasLocalX = Set(true, false).oneOf()
    val locals2 = if (hasLocalX) Set("x") else Set()
    val calls2 = if (main.syms.get("f").alive) Map("f" -> main.syms.get("f").contract) else Map()
    all {
      g0.alive,
      fragile != g0.fragile or locals2 != g0.locals or calls2 != g0.calls,
      begin(a, Map("g" -> { ...g0, fragile: fragile, locals: locals2, calls: calls2 }), Set()),
    }
  }

  /// Change f's contract (breaking or compatible; with or without fixing callers).
  action beginContractChangeF(a: str): bool = {
    val f0 = main.syms.get("f")
    nondet breaking = Set(true, false).oneOf()
    nondet fixCallers = Set(true, false).oneOf()
    val nw = if (breaking) { major: commitSeq + 1, minor: 0 }
             else { major: f0.contract.major, minor: commitSeq + 1 }
    val callers = SYMS.filter(x => main.syms.get(x).alive and main.syms.get(x).calls.keys().contains("f"))
    val touched = if (fixCallers) callers.union(Set("f")) else Set("f")
    val w = touched.mapBy(x => {
      val e = main.syms.get(x)
      { ...e,
        contract: if (x == "f") nw else e.contract,
        calls: if (e.calls.keys().contains("f")) e.calls.set("f", nw) else e.calls }
    })
    all { f0.alive, begin(a, w, Set()) }
  }

  /// Rename top-level f, or f's member g, to "x", "f" or "g". A rename touches no container
  /// order, so only the Phase 2 scope guard stops a member renamed onto a sibling that a
  /// concurrent create just added under the same parent (#278, `bugScopeSkipsMembers`).
  action beginRename(a: str): bool = {
    nondet sym = Set("f", "g").oneOf()
    val e0 = main.syms.get(sym)
    nondet name = Set("x", "f", "g").oneOf()
    all {
      e0.alive,
      e0.name != name,
      begin(a, Map(sym -> { ...e0, name: name }), Set()),
    }
  }

  /// Move f or g to the other container.
  action beginMove(a: str): bool = {
    nondet sym = Set("f", "g").oneOf()
    val e0 = main.syms.get(sym)
    val dst = if (e0.ctr == "m1") "m2" else "m1"
    all {
      e0.alive,
      begin(a, Map(sym -> { ...e0, ctr: dst }), Set(e0.ctr, dst)),
    }
  }

  /// Create fresh symbol (c1 for A, c2 for B) — truly tests concurrent-create name skew!
  /// The new symbol is top-level (`parent: ""`) or a member of `f` (like `g`), so creating
  /// `g` top-level is a legal same-name sibling of member `g`, while two concurrent creates of
  /// the same name under the same parent must collide (#278).
  action beginCreate(a: str): bool = {
    val sym = freshSlot(a)
    nondet name = Set("x", "f", "g").oneOf()
    nondet ns = NAMESPACES.oneOf()
    nondet parent = Set("", "f").oneOf()
    nondet calleeChoice = Set("none", "f", "g").oneOf()
    val calls2 =
      if (calleeChoice == "f" and main.syms.get("f").alive) Map("f" -> main.syms.get("f").contract)
      else if (calleeChoice == "g" and main.syms.get("g").alive) Map("g" -> main.syms.get("g").contract)
      else Map()
    all {
      not(main.syms.get(sym).alive),
      main.syms.get(sym).ver == 0,
      if (parent == "") true else main.syms.get(parent).alive,
      begin(a, Map(sym -> {
        alive: true, name: name, ns: ns, ctr: "m1", ver: 0,
        contract: v0, calls: calls2, fragile: calleeChoice == "g", locals: Set(),
        parent: parent, needsChild: "", derivesFrom: "", orderRank: 2, initDep: "",
      }), Set("m1")),
    }
  }

  /// Delete g (child of f, tests structural parent impact!) or f (with/without fixing callers).
  action beginDelete(a: str): bool = {
    nondet sym = Set("f", "g").oneOf()
    nondet fixCallers = Set(true, false).oneOf()
    val callers = SYMS.filter(x => main.syms.get(x).alive and main.syms.get(x).calls.keys().contains(sym))
    val touched = if (fixCallers) callers.union(Set(sym)) else Set(sym)
    val w = touched.mapBy(x => {
      val e = main.syms.get(x)
      if (x == sym) gone(e.ver)
      else { ...e, calls: e.calls.keys().exclude(Set(sym)).mapBy(c => e.calls.get(c)) }
    })
    all {
      main.syms.get(sym).alive,
      begin(a, w, Set(main.syms.get(sym).ctr)),
    }
  }

  /// Structural requirement: f adds `implements` requiring child method `g`.
  action beginImplements(a: str): bool = {
    val f0 = main.syms.get("f")
    all {
      f0.alive,
      f0.needsChild == "",
      begin(a, Map("f" -> { ...f0, needsChild: "g" }), Set()),
    }
  }

  /// Container ordering edit: f (1 -> 2) and g (3 -> 2) each pass Phase 1 alone (2 < 3 and 1 < 2),
  /// but together violate f < g!
  action beginReorder(a: str): bool = {
    nondet sym = Set("f", "g").oneOf()
    val e0 = main.syms.get(sym)
    val newRank = 2
    all {
      e0.alive,
      e0.orderRank != newRank,
      begin(a, Map(sym -> { ...e0, orderRank: newRank }), Set(e0.ctr)),
    }
  }

  /// Interactive `rebase_tx`: while waiting to check, agent sees `main` moved and
  /// advances `tx.base` to `main`, adapting its calls to current callee contracts.
  action rebaseTx(a: str): bool = {
    val t = tx.get(a)
    val hasConflict = t.writes.keys().exists(s => main.syms.get(s).ver != t.base.syms.get(s).ver)
    val adapted = t.writes.keys().mapBy(s => {
      val e = t.writes.get(s)
      if (not(e.alive)) e
      else {
        val liveC = e.calls.keys().filter(c => main.syms.get(c).alive)
        { ...e, calls: liveC.mapBy(c => main.syms.get(c).contract) }
      }
    })
    all {
      t.phase == NeedsCheck,
      main != t.base,
      not(hasConflict),
      tx' = tx.set(a, { ...t, base: main, checked: main, writes: adapted, retries: 0 }),
      rebased' = true,
      main' = main, commitSeq' = commitSeq, lostUpdate' = lostUpdate, badReject' = badReject,
      lastRejected' = "",
    }
  }

  /// A rejected check or commit leaves the tx OPEN (Rust `CommitEngine::commit` tx survival):
  /// staged writes, base pin and checked snapshot stay; it returns to `NeedsCheck` with a fresh
  /// retry budget so the agent can fix, `rebase_tx`, retry, or `abort`.
  action reject(a: str, ownTypeError: bool): bool = {
    val t = tx.get(a)
    val hasCause = ownTypeError or main != t.base
    all {
      tx' = tx.set(a,
        if (BUG == "drop tx on reject") noTx
        else { ...t, phase: NeedsCheck, derivedWrites: Map(), retries: 0 }),
      badReject' = (badReject or not(hasCause)),
      main' = main, commitSeq' = commitSeq, lostUpdate' = lostUpdate, rebased' = rebased,
      lastRejected' = a,
    }
  }

  /// Explicit `abort`: the only way (besides a landed commit) to close an open tx.
  action abort(a: str): bool = all {
    tx.get(a).phase != Idle,
    tx' = tx.set(a, noTx),
    main' = main, commitSeq' = commitSeq, lostUpdate' = lostUpdate,
    badReject' = badReject, rebased' = rebased, lastRejected' = "",
  }

  /// Phase 1 (outside lock): compute derived contracts & run scoped adapter validation.
  action check(a: str): bool = {
    val t = tx.get(a)
    val dw = computeDerived(t.checked, t.writes)
    all {
      t.phase == NeedsCheck,
      if (BUG == "skip type-check" or txValidate(t.checked, t.writes, dw, t.orderTouched)) all {
        tx' = tx.set(a, { ...t, derivedWrites: dw, phase: Checked }),
        main' = main, commitSeq' = commitSeq, lostUpdate' = lostUpdate,
        badReject' = badReject, rebased' = rebased, lastRejected' = "",
      } else reject(a, t.retries == 0),
    }
  }

  // ── Phase 2 guards (inside single-writer critical section) ───────────────

  def hasWriteConflict(t: Tx): bool =
    t.writes.keys().exists(s => main.syms.get(s).ver != t.base.syms.get(s).ver)

  def hasDerivedConflict(t: Tx): bool =
    t.derivedWrites.keys().exists(s => main.syms.get(s).ver != t.checked.syms.get(s).ver)

  def hasScopeCollision(t: Tx): bool =
    t.writes.keys().exists(s => {
      val ws = t.writes.get(s)
      and {
        ws.alive,
        // Planted: members are "already scoped by their parent", so skip them.
        BUG != "scope check skips members" or ws.parent == "",
        SYMS.exists(other => and {
          BUG == "scope check counts own" or not(t.writes.keys().contains(other)),
          main.syms.get(other).alive,
          main.syms.get(other).ctr == ws.ctr,
          // Planted: the pre-#278 key `(ctr, ns, name)` without the structural parent.
          BUG == "scope check ignores parent" or main.syms.get(other).parent == ws.parent,
          main.syms.get(other).ns == ws.ns,
          main.syms.get(other).name == ws.name,
        }),
      }
    })

  def hasOrderConflict(t: Tx): bool =
    BUG != "blind phase2 reorder" and
      t.orderTouched.exists(c =>
        main.ctrs.get(c).orderingSensitive and
          main.ctrs.get(c).orderVer != t.checked.ctrs.get(c).orderVer)

  def isStale(t: Tx): bool = {
    val allWritten =
      if (BUG == "skip derived in phase2") t.writes.keys()
      else t.writes.keys().union(t.derivedWrites.keys())
    or {
      BUG != "skip derived in phase2" and hasDerivedConflict(t),
      hasOrderConflict(t),
      BUG != "skip callee check" and
        t.writes.keys().exists(s => {
          val ws = t.writes.get(s)
          ws.alive and or {
            ws.calls.keys().exists(callee =>
              calleeFace(main.syms.get(callee)) != calleeFace(t.checked.syms.get(callee))),
            ws.parent != "" and
              calleeFace(main.syms.get(ws.parent)) != calleeFace(t.checked.syms.get(ws.parent)),
            ws.needsChild != "" and
              calleeFace(main.syms.get(ws.needsChild)) != calleeFace(t.checked.syms.get(ws.needsChild)),
            ws.derivesFrom != "" and
              calleeFace(main.syms.get(ws.derivesFrom)) != calleeFace(t.checked.syms.get(ws.derivesFrom)),
            ws.initDep != "" and or {
              calleeFace(main.syms.get(ws.initDep)) != calleeFace(t.checked.syms.get(ws.initDep)),
              BUG != "blind phase2 reorder" and
                main.syms.get(ws.initDep).orderRank != t.checked.syms.get(ws.initDep).orderRank,
            },
          }
        }),
      BUG != "skip caller check" and
        allWritten.exists(s => {
          val eff = if (t.writes.keys().contains(s)) t.writes.get(s) else t.derivedWrites.get(s)
          and {
            face(eff) != face(t.checked.syms.get(s)),
            impactedBy(main, s).exists(dep =>
              not(allWritten.contains(dep)) and
                main.syms.get(dep).ver != t.checked.syms.get(dep).ver),
          }
        }),
    }
  }

  /// Phase 2 (atomic critical section).
  action commit(a: str): bool = {
    val t = tx.get(a)
    val nextSeq = commitSeq + 1
    val stampedWrites = t.writes.keys().mapBy(s => { ...t.writes.get(s), ver: nextSeq })
    val stampedDerived = t.derivedWrites.keys().mapBy(s => { ...t.derivedWrites.get(s), ver: nextSeq })
    val conflictNow = hasWriteConflict(t)
    all {
      t.phase == Checked,
      commitSeq < MAX_COMMITS,
      if (BUG != "skip conflict check" and conflictNow)
        reject(a, false)
      else if (BUG != "skip scope check" and hasScopeCollision(t))
        reject(a, false)
      else if (isStale(t))
        if (t.retries == MAX_RETRIES)
          reject(a, false)
        else all {
          tx' = tx.set(a, {
            ...t,
            checked: main,
            retries: t.retries + 1,
            phase: if (BUG == "trust old check") Checked else NeedsCheck,
          }),
          main' = main, commitSeq' = commitSeq, lostUpdate' = lostUpdate,
          badReject' = badReject, rebased' = rebased, lastRejected' = "",
        }
      else all {
        main' = applyWrites(main, stampedWrites, stampedDerived, t.orderTouched, nextSeq),
        tx' = tx.set(a, noTx),
        commitSeq' = nextSeq,
        lostUpdate' = (lostUpdate or conflictNow),
        badReject' = badReject,
        rebased' = rebased,
        lastRejected' = "",
      },
    }
  }

  action step = {
    nondet a = AGENTS.oneOf()
    any {
      beginEditG(a),
      beginContractChangeF(a),
      beginRename(a),
      beginMove(a),
      beginCreate(a),
      beginDelete(a),
      beginImplements(a),
      beginReorder(a),
      rebaseTx(a),
      check(a),
      commit(a),
      abort(a),
    }
  }

  // ── Safety Invariants ────────────────────────────────────────────────────

  val coreInvariants = and {
    coreValid(main),
    not(lostUpdate),
    not(badReject),
  }

  val mainIsSound = fullValid(main)

  /// Tx survival: a rejected tx is still open (`NeedsCheck`) with its staged writes.
  val rejectedTxSurvives =
    lastRejected == "" or and {
      tx.get(lastRejected).phase == NeedsCheck,
      tx.get(lastRejected).writes.keys().size() > 0,
    }

  // ── Observations (fast reachability checks) ──────────────────────────────

  val obsLanded = commitSeq > 0
  val obsBothCreated = main.syms.get("c1").alive and main.syms.get("c2").alive
  val obsSameNameDiffNs = and {
    main.syms.get("c1").alive,
    main.syms.get("c2").alive,
    main.syms.get("c1").ctr == main.syms.get("c2").ctr,
    main.syms.get("c1").name == main.syms.get("c2").name,
    main.syms.get("c1").ns != main.syms.get("c2").ns,
  }
  /// Two live same-named symbols in one container and namespace under distinct parents (#278).
  val obsSameNameDiffParent = SYMS.exists(x => SYMS.exists(y => and {
    x != y,
    main.syms.get(x).alive,
    main.syms.get(y).alive,
    main.syms.get(x).ctr == main.syms.get(y).ctr,
    main.syms.get(x).ns == main.syms.get(y).ns,
    main.syms.get(x).name == main.syms.get(y).name,
    main.syms.get(x).parent != main.syms.get(y).parent,
  }))
  val obsMoved = main.syms.get("f").ctr == "m2" or main.syms.get("g").ctr == "m2"
  val obsDerived = main.syms.get("g").alive and main.syms.get("g").contract != v0
  val obsRebased = rebased
}

// ── Configurations ───────────────────────────────────────────────────────────

module realSound {
  import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "none").*
}

module realDynamic {
  import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = false, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "none").*
}

module simLarge {
  import commit(AGENTS = Set("A", "B", "C", "D"), ADAPTER_SOUND = true, MAX_COMMITS = 6, MAX_RETRIES = 2, BUG = "none").*
}

// ── Planted bugs (each MUST violate its invariant!) ──────────────────────────

module bugSkipTypeCheck     { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip type-check").* }
module bugSkipImpacted      { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip impacted-dependent check").* }
module bugSkipConflict      { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip conflict check").* }
module bugSkipScope         { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip scope check").* }
module bugScopeCountsOwn    { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "scope check counts own").* }
module bugScopeIgnoresParent { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "scope check ignores parent").* }
module bugScopeSkipsMembers { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "scope check skips members").* }
module bugSkipCallee        { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip callee check").* }
module bugCalleeNoNameCtr   { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "callee check ignores name and ctr").* }
module bugSkipCaller        { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip caller check").* }
module bugTrustOldCheck     { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "trust old check").* }
module bugSkipDerived       { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip derived in phase2").* }
module bugSkipStructParent  { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "skip structural parent impact").* }
module bugBlindReorder      { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "blind phase2 reorder").* }
module bugDropTxOnReject    { import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 2, MAX_RETRIES = 1, BUG = "drop tx on reject").* }

/// Conformance harness replayed against the Rust `CommitEngine` (`crates/sace-sim/tests/it/
/// quint_conformance.rs`). Every step is ONE public API call with its observed outcome.
///
/// `MAX_RETRIES = 0`: the model splits Phase 1 (`check`) from one Phase 2 attempt (`commit`),
/// whereas Rust `CommitEngine::commit` runs Phase 1 + Phase 2 and its bounded stale-retry loop
/// internally. With a zero retry budget a model `commit` is exactly one Rust commit attempt
/// (`CommitEngine::new(0)`): a stale tx is rejected with `RetriesExhausted` and, like every
/// rejection, SURVIVES (still open, `NeedsCheck`) until an explicit `abort`. The retry loop itself
/// is covered by the core configurations above.
module commitConformance {
  import commit(AGENTS = Set("A", "B"), ADAPTER_SOUND = true, MAX_COMMITS = 12, MAX_RETRIES = 0, BUG = "none").*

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

  /// `begin_tx` + `stage_write` of g with one local variable.
  action localEdit(a: str, local: str): bool = all {
    begin(a, Map("g" -> { ...main.syms.get("g"), locals: Set(local) }), Set()),
    record(("local", a, "g", local), "Ok"),
  }

  /// `begin_tx` + `stage_write` renaming f.
  action renameEdit(a: str, name: str): bool = all {
    begin(a, Map("f" -> { ...main.syms.get("f"), name: name }), Set()),
    record(("rename", a, "f", name), "Ok"),
  }

  /// Phase 1 (`phase1_check_full`): a failed check is `ValidationFailed` and the tx survives.
  action checkEdit(a: str): bool = {
    val t = tx.get(a)
    val ok = txValidate(t.checked, t.writes, computeDerived(t.checked, t.writes), t.orderTouched)
    all {
      check(a),
      record(("check", a, "", ""), if (ok) "Ok" else "ValidationFailed"),
    }
  }

  /// One Rust commit attempt; Phase 2 guards in Rust's order.
  action commitEdit(a: str): bool = {
    val t = tx.get(a)
    val outcome =
      if (hasWriteConflict(t)) "WriteConflict"
      else if (hasScopeCollision(t)) "ScopeCollision"
      else if (isStale(t)) "RetriesExhausted"
      else "Ok"
    all {
      commit(a),
      record(("commit", a, "", ""), outcome),
    }
  }

  // The full model only enables successful rebases. Rust `rebase_tx` on a write conflict is
  // an observable API call that returns `WriteConflict` and leaves the tx untouched, so the
  // harness records it as that rejected call with every variable unchanged.
  action rebaseEdit(a: str): bool = {
    val conflict = hasWriteConflict(tx.get(a))
    all {
      if (conflict) all {
        main' = main, tx' = tx, commitSeq' = commitSeq,
        lostUpdate' = lostUpdate, badReject' = badReject, rebased' = rebased,
        lastRejected' = "",
      } else rebaseTx(a),
      record(("rebase", a, "", ""), if (conflict) "WriteConflict" else "Ok"),
    }
  }

  action abortEdit(a: str): bool = all {
    abort(a),
    record(("abort", a, "", ""), "Ok"),
  }

  /// Hand-scripted schedule behind the checked-in fixture `traces/commit_conformance.itf.json`.
  action traceNext =
    if (traceStep == 0) localEdit("A", "first")
    else if (traceStep == 1) renameEdit("B", "x")
    else if (traceStep == 2) checkEdit("B")
    else if (traceStep == 3) commitEdit("B")
    else if (traceStep == 4) rebaseEdit("A")
    else if (traceStep == 5) checkEdit("A")
    else if (traceStep == 6) commitEdit("A")
    else if (traceStep == 7) localEdit("A", "left")
    else if (traceStep == 8) localEdit("B", "right")
    else if (traceStep == 9) checkEdit("A")
    else if (traceStep == 10) checkEdit("B")
    else if (traceStep == 11) commitEdit("A")
    else if (traceStep == 12) rebaseEdit("B")
    // The rejected commit leaves B's tx open; only the explicit abort closes it.
    else if (traceStep == 13) commitEdit("B")
    else all { traceStep == 14, abortEdit("B") }

  /// Unscripted schedules (`./check.sh itf`): any interleaving of API calls by A and B whose
  /// Rust mapping is exact. Shadowing locals (`f`, `x` after a rename) drive
  /// `ValidationFailed`; renaming top-level f onto `g` is legal because g is a member of f
  /// (distinct parent, #278); concurrent edits drive `WriteConflict` and stale commits drive
  /// `RetriesExhausted`. Some call is always enabled (begin while idle, abort while open), so
  /// random runs never deadlock within `MAX_COMMITS`.
  action fuzzNext = {
    nondet a = AGENTS.oneOf()
    nondet local = Set("left", "x", "f").oneOf()
    nondet name = Set("x", "y", "g").oneOf()
    any {
      all { main.syms.get("g").locals != Set(local), localEdit(a, local) },
      all { main.syms.get("f").name != name, renameEdit(a, name) },
      checkEdit(a),
      commitEdit(a),
      all { tx.get(a).phase == NeedsCheck, main != tx.get(a).base, rebaseEdit(a) },
      abortEdit(a),
    }
  }
}

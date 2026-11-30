// -*- mode: Bluespec; -*-
// SACE v3 — Model 12: full authoring lifecycle + ephemeral sandboxed `run_tests`
//
// Proven unbounded in `proofs/SACE/Authoring.lean`.
//
// Authoring tools staged inside a transaction (all concurrent, all two-phase):
//   create_container(path, external_imports)   new file/module container
//   delete_container(C)                        only an EMPTY container (Phase 1 view + Phase 2 HEAD)
//   update_container_imports(C, imports)       toggle the external package `pkg` on C
//   create_symbol(C, name, body)               brand-new symbol in a LIVE container
//   write_symbol / move_symbol / delete_symbol body edit (toggles the `pkg` need), move, tombstone
//
// `container.members` is NOT part of the container's versioned record: a container write
// (create / delete / imports) bumps `ver`, a membership change does not. At Phase 2 the committed
// members of every container are rebuilt COMMUTATIVELY against HEAD:
//     members'(C) = (HEAD.members(C) \ written) ∪ { x written | x live in C }
// so two concurrent `create_symbol` calls in the same container never conflict and both land.
// Because members carry no version, write-write conflict no longer covers symbol/container races;
// each one gets an explicit Phase 2 check against HEAD in BOTH directions:
//   live-container guard   a written live symbol's container is live on HEAD-after-overlay
//   non-empty delete guard a deleted container has no live symbol on HEAD-after-overlay
//                          (catches a symbol concurrently created / moved in on HEAD)
//   path / scope guards    unique container paths, unique (container, name) scope keys
//   import staleness       (out) the container of a written symbol needing `pkg` changed its
//                          imports since Phase 1 -> retry;  (in) the tx rewrites C's imports and a
//                          symbol live in C on HEAD changed / arrived since Phase 1 -> retry.
//
// `run_tests(tx | ref)` projects either an open tx's staged overlay (its pinned base + its writes)
// or a retained `ref` snapshot into ONE ephemeral scratch sandbox: it pins the source snapshot for
// the whole projection/run, never writes `main`, and RAII-cleans the sandbox + pin on completion,
// failure, error or timeout. `gc_sweep` reclaims every snapshot that is not HEAD, not the base of an
// open tx, and not pinned.
//
// Sizes (exhaustive TLC in seconds): 2 agents, 3 symbol slots (s0 pre-existing in c0 + one fresh
// slot per agent), 1 package, <= 2 ops per tx, 2 txs, 1 Phase 2 retry, 1 sandbox. Two configs:
//   authoring_real       containers c0 (pre-existing) + one fresh slot per agent (cA, cB),
//                        names {n1, n2}. Every planted-bug module uses exactly this config, so its
//                        exhaustive run covers every race a planted bug exhibits.
//   authoring_real_move  containers c0 (holding s0) + c1 (pre-existing, live, EMPTY), names
//                        {n0, n1}, no create_container: covers the move-in races (a symbol moved
//                        into C concurrently with delete_container(C), update_container_imports(C),
//                        or a create_symbol whose scope name collides in C).
// `run_tests(tx)` is offered for agent A's tx only (A and B are symmetric); `run_tests(ref)` for
// every retained snapshot.
//
//   1. invNoGhostContainers     every live symbol on main is in a live container on main
//   2. invMembersExact          live C: C.members == { live x | x.ctr == C }
//   3. invUniquePathsAndScopes  unique live container paths; unique scope keys per container
//   4. invImportsSound          a live symbol needing `pkg` has `pkg` in its container's imports
//   5. invDeleteContainerEmpty  no commit ever deleted a container holding a live symbol
//   6. invTestSandboxSafe       pin held throughout, no reclaimed read, exact overlay tested, repo
//                               never mutated, no leaked pins / sandboxes, bounded sandboxes
//
// Planted bugs (each a TLC [violation] of its target invariant):
//   authoring_bug_skip_live_ctr_guard     create_symbol lands in a concurrently deleted container
//   authoring_bug_overwrite_members       members copied from tx.base, not merged against HEAD
//   authoring_bug_skip_path_uniqueness    two concurrent create_container land with the same path
//   authoring_bug_skip_import_staleness   symbol needing `pkg` lands after `pkg` was removed
//   authoring_bug_delete_nonempty_ctr     delete_container skips the Phase 2 HEAD non-empty check
//   authoring_bug_unpinned_test_sandbox   run_tests does not pin its source and leaks on timeout

module authoring_core {
  const BUG_SKIP_LIVE_CTR_GUARD: bool
  const BUG_OVERWRITE_MEMBERS: bool
  const BUG_SKIP_PATH_UNIQUENESS: bool
  const BUG_SKIP_IMPORT_STALENESS: bool
  const BUG_DELETE_NONEMPTY_CTR: bool
  const BUG_UNPINNED_TEST_SANDBOX: bool
  // Container slots, and the agents that own a fresh container slot.
  const CTRS: Set[str]
  const OWN_CTR: str -> str
  const NAMES: Set[str]

  // ── Sizes ───────────────────────────────────────────────────────────────

  pure val AGENTS: Set[str] = Set("A", "B")
  pure val SYMS: Set[str] = Set("s0", "sA", "sB")
  pure val OWN_SYM: str -> str = Map("A" -> "sA", "B" -> "sB")
  pure val NEW_PATH: str = "p1"
  pure val MAX_OPS: int = 2
  pure val MAX_TXS: int = 2
  pure val MAX_RETRIES: int = 1
  pure val MAX_SANDBOXES: int = 1
  pure val OUTCOMES: Set[str] = Set("pass", "fail", "error", "timeout")

  // ── Records ─────────────────────────────────────────────────────────────

  // `needs`: the body imports the external package `pkg`. `ver == 0 and not(live)`: fresh slot.
  type Sym = { live: bool, ctr: str, name: str, needs: bool, ver: int }
  // `members` is maintained commutatively at Phase 2 and is NOT covered by `ver`.
  type Ctr = { live: bool, path: str, imports: bool, members: Set[str], ver: int }
  type Snap = { syms: str -> Sym, ctrs: str -> Ctr }
  type Tx = {
    phase: str,             // "Idle" | "Open" | "NeedsCheck" | "Checked"
    base: Snap,
    baseSeq: int,           // snapshot id of `base` (pinned while the tx is not Idle)
    checked: Snap,          // snapshot Phase 1 validated against (HEAD at the last retry)
    ws: str -> Sym,         // staged symbol writes
    wc: str -> Ctr,         // staged container writes (their `members` field is ignored)
    ops: int,
    retries: int,
    importRetry: bool,      // the last Phase 2 retry was caused by an import-staleness guard
  }
  type Sandbox = {
    phase: str,             // "idle" | "active" (projecting / running)
    mode: str,              // "tx" | "ref"
    owner: str,             // tx owner (mode "tx")
    src: int,               // source snapshot id being projected
    pinned: bool,           // the sandbox holds a GC pin on `src`
  }

  pure val NO_SYM: Sym = { live: false, ctr: "c0", name: "", needs: false, ver: 0 }
  pure val NO_CTR: Ctr = { live: false, path: "", imports: false, members: Set(), ver: 0 }
  pure val SNAP0: Snap = {
    syms: SYMS.mapBy(x => if (x == "s0") { live: true, ctr: "c0", name: "n0", needs: false, ver: 0 } else NO_SYM),
    ctrs: CTRS.mapBy(c =>
      if (c == "c0") { live: true, path: "p0", imports: true, members: Set("s0"), ver: 0 }
      else if (c == "c1") { live: true, path: "p2", imports: false, members: Set(), ver: 0 }
      else NO_CTR),
  }
  pure val IDLE: Tx = {
    phase: "Idle", base: SNAP0, baseSeq: 0, checked: SNAP0, ws: Map(), wc: Map(),
    ops: 0, retries: 0, importRetry: false,
  }
  pure val NO_SB: Sandbox = { phase: "idle", mode: "tx", owner: "A", src: 0, pinned: false }

  // ── Snapshot algebra ────────────────────────────────────────────────────

  pure def has(ws: str -> Sym, x: str): bool = ws.keys().contains(x)
  pure def hasC(wc: str -> Ctr, c: str): bool = wc.keys().contains(c)

  // Commutative members merge: drop every written symbol, add the written ones now live in `c`.
  pure def mergeMembers(m: Set[str], c: str, ws: str -> Sym): Set[str] =
    m.filter(x => not(has(ws, x))).union(ws.keys().filter(x => ws.get(x).live and ws.get(x).ctr == c))

  // Overlay `ws`/`wc` on `s`; members are merged from `mb` (HEAD in the real engine).
  // `stamp > 0` stamps written records with the commit's version.
  pure def applyW(s: Snap, ws: str -> Sym, wc: str -> Ctr, mb: Snap, stamp: int): Snap = {
    syms: SYMS.mapBy(x =>
      if (has(ws, x)) { ...ws.get(x), ver: if (stamp > 0) stamp else ws.get(x).ver } else s.syms.get(x)),
    ctrs: CTRS.mapBy(c => {
      val r = if (hasC(wc, c)) { ...wc.get(c), ver: if (stamp > 0) stamp else wc.get(c).ver } else s.ctrs.get(c)
      { ...r, members: mergeMembers(mb.ctrs.get(c).members, c, ws) }
    }),
  }

  pure def liveIn(s: Snap, x: str, c: str): bool = s.syms.get(x).live and s.syms.get(x).ctr == c
  pure def exactMembers(s: Snap, c: str): Set[str] = SYMS.filter(x => liveIn(s, x, c))

  pure def noGhost(s: Snap): bool =
    SYMS.forall(x => s.syms.get(x).live implies s.ctrs.get(s.syms.get(x).ctr).live)
  pure def membersExact(s: Snap): bool =
    CTRS.forall(c => s.ctrs.get(c).live implies s.ctrs.get(c).members == exactMembers(s, c))
  pure def uniquePaths(s: Snap): bool =
    CTRS.forall(c => CTRS.forall(d =>
      (c != d and s.ctrs.get(c).live and s.ctrs.get(d).live) implies s.ctrs.get(c).path != s.ctrs.get(d).path))
  pure def uniqueScopes(s: Snap): bool =
    SYMS.forall(x => SYMS.forall(y =>
      (x != y and s.syms.get(x).live and s.syms.get(y).live and s.syms.get(x).ctr == s.syms.get(y).ctr)
        implies s.syms.get(x).name != s.syms.get(y).name))
  pure def importsSound(s: Snap): bool =
    SYMS.forall(x => (s.syms.get(x).live and s.syms.get(x).needs) implies s.ctrs.get(s.syms.get(x).ctr).imports)
  pure def wellFormed(s: Snap): bool =
    noGhost(s) and membersExact(s) and uniquePaths(s) and uniqueScopes(s) and importsSound(s)

  // ── State ───────────────────────────────────────────────────────────────

  var main: Snap
  var seq: int
  var txs: int
  var tx: str -> Tx
  var deletedNonEmpty: bool      // some commit deleted a container that still held a live symbol
  // reachability latches
  var concurrentCreatesLanded: bool
  var ctrAndSymAtomic: bool
  var ctrDeletedClean: bool
  var importStaleRejected: bool
  var moveInCaught: bool         // Phase 2 rejected / retried a tx because a symbol moved in on HEAD
  // run_tests / GC
  var retained: Set[int]         // snapshot ids still in the store
  var sb: Sandbox
  var activeSandboxes: int       // scratch dirs on disk
  var leakedPins: Set[int]       // pins never released (stay GC roots forever)
  var leakedSandboxes: int
  var readReclaimed: bool        // a projection read a GC-reclaimed snapshot
  var wrongOverlay: bool         // a test reported on something other than the exact projection
  var testMutatedRepo: bool      // a run_tests step changed `main`
  // Last run_tests event, reset by every other step (a witness that does not multiply the state
  // space): "none" | "stagedTxCleaned" | "timeoutCleaned".
  var testEvent: str

  action init = all {
    main' = SNAP0,
    seq' = 0,
    txs' = 0,
    tx' = AGENTS.mapBy(_ => IDLE),
    deletedNonEmpty' = false,
    concurrentCreatesLanded' = false,
    ctrAndSymAtomic' = false,
    ctrDeletedClean' = false,
    importStaleRejected' = false,
    moveInCaught' = false,
    retained' = Set(0),
    sb' = NO_SB,
    activeSandboxes' = 0,
    leakedPins' = Set(),
    leakedSandboxes' = 0,
    readReclaimed' = false,
    wrongOverlay' = false,
    testMutatedRepo' = false,
    testEvent' = "none",
  }

  action authoringLatchesUnchanged = all {
    moveInCaught' = moveInCaught,
    deletedNonEmpty' = deletedNonEmpty,
    concurrentCreatesLanded' = concurrentCreatesLanded,
    ctrAndSymAtomic' = ctrAndSymAtomic,
    ctrDeletedClean' = ctrDeletedClean,
  }

  action testsUnchanged = all {
    retained' = retained,
    sb' = sb,
    activeSandboxes' = activeSandboxes,
    leakedPins' = leakedPins,
    leakedSandboxes' = leakedSandboxes,
    readReclaimed' = readReclaimed,
    wrongOverlay' = wrongOverlay,
    testMutatedRepo' = testMutatedRepo,
    testEvent' = "none",
  }

  action onlyTxM(t: str -> Tx, moved: bool): bool = all {
    tx' = t,
    main' = main, seq' = seq, txs' = txs,
    importStaleRejected' = importStaleRejected,
    moveInCaught' = moved,
    deletedNonEmpty' = deletedNonEmpty,
    concurrentCreatesLanded' = concurrentCreatesLanded,
    ctrAndSymAtomic' = ctrAndSymAtomic,
    ctrDeletedClean' = ctrDeletedClean,
    testsUnchanged,
  }
  action onlyTx(t: str -> Tx): bool = onlyTxM(t, moveInCaught)

  // ── Authoring tools (staging) ───────────────────────────────────────────

  def view(a: str): Snap = applyW(tx.get(a).base, tx.get(a).ws, tx.get(a).wc, tx.get(a).base, 0)
  def openTx(a: str): bool = tx.get(a).phase == "Open" and tx.get(a).ops < MAX_OPS

  action stageSym(a: str, x: str, r: Sym): bool = onlyTx(tx.set(a, {
    ...tx.get(a), ws: tx.get(a).ws.put(x, r), ops: tx.get(a).ops + 1,
  }))
  action stageCtr(a: str, c: str, r: Ctr): bool = onlyTx(tx.set(a, {
    ...tx.get(a), wc: tx.get(a).wc.put(c, r), ops: tx.get(a).ops + 1,
  }))

  action beginTx(a: str): bool = all {
    tx.get(a).phase == "Idle",
    txs < MAX_TXS,
    tx' = tx.set(a, { ...IDLE, phase: "Open", base: main, baseSeq: seq, checked: main }),
    txs' = txs + 1,
    main' = main, seq' = seq,
    importStaleRejected' = importStaleRejected,
    authoringLatchesUnchanged,
    testsUnchanged,
  }

  action createOwnContainer(a: str, c: str, imports: bool): bool = {
    val r = view(a).ctrs.get(c)
    all {
      openTx(a),
      not(r.live), r.ver == 0, not(hasC(tx.get(a).wc, c)),
      stageCtr(a, c, { live: true, path: NEW_PATH, imports: imports, members: Set(), ver: 0 }),
    }
  }
  action createContainer(a: str, imports: bool): bool = all {
    OWN_CTR.keys().contains(a),
    createOwnContainer(a, OWN_CTR.get(a), imports),
  }

  action createSymbol(a: str, c: str, name: str, needs: bool): bool = {
    val x = OWN_SYM.get(a)
    val r = view(a).syms.get(x)
    all {
      openTx(a),
      not(r.live), r.ver == 0, not(has(tx.get(a).ws, x)),
      view(a).ctrs.get(c).live,
      stageSym(a, x, { live: true, ctr: c, name: name, needs: needs, ver: 0 }),
    }
  }

  // write_symbol: a body edit that adds / drops the use of the external package `pkg`.
  action writeSymbol(a: str, x: str): bool = {
    val r = view(a).syms.get(x)
    all { openTx(a), r.live, stageSym(a, x, { ...r, needs: not(r.needs) }) }
  }

  action moveSymbol(a: str, x: str, d: str): bool = {
    val r = view(a).syms.get(x)
    all { openTx(a), r.live, r.ctr != d, view(a).ctrs.get(d).live, stageSym(a, x, { ...r, ctr: d }) }
  }

  action deleteSymbol(a: str, x: str): bool = {
    val r = view(a).syms.get(x)
    all { openTx(a), r.live, stageSym(a, x, { ...r, live: false }) }
  }

  action updateImports(a: str, c: str): bool = {
    val r = view(a).ctrs.get(c)
    all { openTx(a), r.live, stageCtr(a, c, { ...r, imports: not(r.imports) }) }
  }

  // delete_container: the tool only accepts an empty container in the agent's view.
  action deleteContainer(a: str, c: str): bool = {
    val v = view(a)
    all { openTx(a), v.ctrs.get(c).live, exactMembers(v, c) == Set(), stageCtr(a, c, { ...v.ctrs.get(c), live: false }) }
  }

  // ── Commit: Phase 1 (outside the lock) ──────────────────────────────────

  action phase1(a: str): bool = {
    val t = tx.get(a)
    val after = applyW(t.checked, t.ws, t.wc, t.checked, 0)
    all {
      t.phase == "Open" or t.phase == "NeedsCheck",
      t.ops > 0,
      if (wellFormed(after)) onlyTx(tx.set(a, { ...t, phase: "Checked" }))
      else all {
        tx' = tx.set(a, IDLE),
        main' = main, seq' = seq, txs' = txs,
        importStaleRejected' = (importStaleRejected or (t.importRetry and not(importsSound(after)))),
        authoringLatchesUnchanged,
        testsUnchanged,
      },
    }
  }

  // ── Commit: Phase 2 (atomic, under the lock, against HEAD) ──────────────

  action phase2(a: str): bool = {
    val t = tx.get(a)
    val ws = t.ws
    val wc = t.wc
    val stamp = seq + 1
    // BUG_OVERWRITE_MEMBERS: a container whose membership this tx changes takes its members from
    // tx.base (merged with the tx's own writes) instead of HEAD.
    val memberBase: Snap = if (BUG_OVERWRITE_MEMBERS) {
      syms: main.syms,
      ctrs: CTRS.mapBy(c =>
        if (ws.keys().exists(x => ws.get(x).ctr == c or t.base.syms.get(x).ctr == c)) t.base.ctrs.get(c)
        else main.ctrs.get(c)),
    } else main
    val after = applyW(main, ws, wc, memberBase, stamp)
    val deleted = wc.keys().filter(c => not(wc.get(c).live))
    // write-write conflict on versioned records (members are NOT versioned)
    val conflict =
      ws.keys().exists(x => main.syms.get(x).ver != t.base.syms.get(x).ver) or
      wc.keys().exists(c => main.ctrs.get(c).ver != t.base.ctrs.get(c).ver)
    val liveCtrOk = BUG_SKIP_LIVE_CTR_GUARD or
      ws.keys().forall(x => ws.get(x).live implies after.ctrs.get(ws.get(x).ctr).live)
    val nonEmptyDeleteOk = BUG_DELETE_NONEMPTY_CTR or
      deleted.forall(c => exactMembers(after, c) == Set())
    val pathOk = BUG_SKIP_PATH_UNIQUENESS or
      wc.keys().forall(c => wc.get(c).live implies
        CTRS.forall(d => (d != c and after.ctrs.get(d).live) implies after.ctrs.get(d).path != wc.get(c).path))
    val scopeOk =
      ws.keys().forall(x => ws.get(x).live implies
        SYMS.forall(y => (y != x and liveIn(after, y, ws.get(x).ctr)) implies after.syms.get(y).name != ws.get(x).name))
    // (out) a written symbol needing `pkg` sits in a container whose imports moved since Phase 1
    val outImportStale = not(BUG_SKIP_IMPORT_STALENESS) and
      ws.keys().exists(x => ws.get(x).live and ws.get(x).needs and not(hasC(wc, ws.get(x).ctr)) and
        main.ctrs.get(ws.get(x).ctr).imports != t.checked.ctrs.get(ws.get(x).ctr).imports)
    // (in) the tx rewrites C's imports and a symbol live in C on HEAD changed / arrived since Phase 1
    val inImportStale =
      wc.keys().exists(c => wc.get(c).live and SYMS.exists(x =>
        not(has(ws, x)) and liveIn(main, x, c) and main.syms.get(x).ver != t.checked.syms.get(x).ver))
    // witnesses, latched at the event itself
    val createdHere = ws.keys().filter(x => ws.get(x).live and t.base.syms.get(x).ver == 0 and not(t.base.syms.get(x).live))
    val concCreates = createdHere.exists(x => SYMS.exists(y =>
      y != x and liveIn(after, y, ws.get(x).ctr) and main.syms.get(y).ver > t.baseSeq and
      t.base.syms.get(y).ver == 0 and after.ctrs.get(ws.get(x).ctr).members.contains(x) and
      after.ctrs.get(ws.get(x).ctr).members.contains(y)))
    val atomicNew = wc.keys().exists(c => wc.get(c).live and t.base.ctrs.get(c).ver == 0 and
      createdHere.exists(x => ws.get(x).ctr == c))
    val cleanDelete = deleted.exists(c => t.base.ctrs.get(c).members != Set() and exactMembers(after, c) == Set())
    // a symbol this tx did not write was moved INTO a container this tx deletes / re-imports /
    // creates into, on HEAD since the tx's base
    val touched = wc.keys().union(ws.keys().filter(x => ws.get(x).live).map(x => ws.get(x).ctr))
    val movedIn = touched.exists(c => SYMS.exists(x =>
      not(has(ws, x)) and liveIn(main, x, c) and t.base.syms.get(x).live and not(liveIn(t.base, x, c))))
    all {
      t.phase == "Checked",
      if (conflict or not(liveCtrOk and nonEmptyDeleteOk and pathOk and scopeOk))
        onlyTxM(tx.set(a, IDLE), moveInCaught or (not(conflict) and movedIn))
      else if (outImportStale or inImportStale) onlyTxM(tx.set(a,
        if (t.retries < MAX_RETRIES) { ...t, phase: "NeedsCheck", checked: main, retries: t.retries + 1, importRetry: outImportStale }
        else IDLE), moveInCaught or movedIn)
      else all {
        main' = after,
        seq' = stamp,
        tx' = tx.set(a, IDLE),
        txs' = txs,
        importStaleRejected' = importStaleRejected,
        moveInCaught' = moveInCaught,
        deletedNonEmpty' = (deletedNonEmpty or deleted.exists(c => exactMembers(after, c) != Set())),
        concurrentCreatesLanded' = (concurrentCreatesLanded or (concCreates and membersExact(after))),
        ctrAndSymAtomic' = (ctrAndSymAtomic or atomicNew),
        ctrDeletedClean' = (ctrDeletedClean or (cleanDelete and wellFormed(after))),
        retained' = retained.union(Set(stamp)),
        sb' = sb,
        activeSandboxes' = activeSandboxes,
        leakedPins' = leakedPins,
        leakedSandboxes' = leakedSandboxes,
        readReclaimed' = readReclaimed,
        wrongOverlay' = wrongOverlay,
        testMutatedRepo' = testMutatedRepo,
        testEvent' = "none",
      },
    }
  }

  // ── GC ──────────────────────────────────────────────────────────────────

  // GC roots: HEAD, every open tx's base, the live sandbox pin, and every leaked pin.
  def gcRoots: Set[int] =
    Set(seq)
      .union(AGENTS.filter(a => tx.get(a).phase != "Idle").map(a => tx.get(a).baseSeq))
      .union(if (sb.phase != "idle" and sb.pinned) Set(sb.src) else Set())
      .union(leakedPins)

  action gcSweep: bool = {
    val keep = retained.intersect(gcRoots)
    all {
      keep != retained,
      retained' = keep,
      main' = main, seq' = seq, txs' = txs, tx' = tx,
      importStaleRejected' = importStaleRejected,
      authoringLatchesUnchanged,
      sb' = sb, activeSandboxes' = activeSandboxes, leakedPins' = leakedPins,
      leakedSandboxes' = leakedSandboxes, readReclaimed' = readReclaimed,
      wrongOverlay' = wrongOverlay, testMutatedRepo' = testMutatedRepo, testEvent' = "none",
    }
  }

  // ── run_tests (ephemeral scratch sandbox) ───────────────────────────────

  // Every run_tests step frames `main`/`seq`/`tx`: the real repo is never written.
  action testStep(nsb: Sandbox, nActive: int, nLeakedPins: Set[int], nLeakedSb: int,
                  nRead: bool, nWrong: bool, nEvent: str): bool = {
    val nMain = main
    all {
    sb' = nsb,
    activeSandboxes' = nActive,
    leakedPins' = nLeakedPins,
    leakedSandboxes' = nLeakedSb,
    readReclaimed' = nRead,
    wrongOverlay' = nWrong,
    testEvent' = nEvent,
    main' = nMain, seq' = seq, txs' = txs, tx' = tx,
    testMutatedRepo' = (testMutatedRepo or nMain != main),
    retained' = retained,
    importStaleRejected' = importStaleRejected,
    authoringLatchesUnchanged,
    }
  }

  action testBegin(nsb: Sandbox): bool = all {
    sb.phase == "idle",
    activeSandboxes < MAX_SANDBOXES,
    retained.contains(nsb.src),
    testStep({ ...nsb, phase: "active", pinned: not(BUG_UNPINNED_TEST_SANDBOX) },
             activeSandboxes + 1, leakedPins, leakedSandboxes, readReclaimed, wrongOverlay, "none"),
  }

  // run_tests(tx): project the tx's pinned base + its staged writes (tx must be open with writes).
  action runTestsTx(a: str): bool = all {
    tx.get(a).phase == "Open",
    tx.get(a).ops > 0,
    testBegin({ ...NO_SB, mode: "tx", owner: a, src: tx.get(a).baseSeq }),
  }

  // run_tests(ref): project a retained, pinned snapshot `r`.
  action runTestsRef(r: int): bool = testBegin({ ...NO_SB, mode: "ref", src: r })

  // Projection + run + completion / failure / error / timeout, then the RAII drop (kill the
  // process group, rm -rf the scratch dir, release the pin). The projection reads `src` from the
  // store; a concurrent `gc_sweep` may run at any point between `testBegin` and here.
  action testFinish(outcome: str): bool = {
    val readOk = retained.contains(sb.src)
    val reported = outcome == "pass" or outcome == "fail"
    val leak = BUG_UNPINNED_TEST_SANDBOX and outcome == "timeout"
    val nActive = if (leak) activeSandboxes else activeSandboxes - 1
    val nLeakedPins = if (leak and sb.pinned) leakedPins.union(Set(sb.src)) else leakedPins
    val nLeakedSb = if (leak) leakedSandboxes + 1 else leakedSandboxes
    val clean = not(leak) and leakedPins == Set() and leakedSandboxes == 0
    all {
      sb.phase == "active",
      testStep(NO_SB, nActive, nLeakedPins, nLeakedSb,
               readReclaimed or not(readOk), wrongOverlay or (reported and not(readOk)),
               if (reported and clean and readOk and sb.mode == "tx" and tx.get(sb.owner).phase == "Open")
                 "stagedTxCleaned"
               else if (outcome == "timeout" and clean and readOk) "timeoutCleaned"
               else "none"),
    }
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = any {
    nondet a = AGENTS.oneOf()
    any {
      beginTx(a),
      nondet imp = Set(false, true).oneOf()
      createContainer(a, imp),
      nondet c = CTRS.oneOf()
      nondet n = NAMES.oneOf()
      nondet needs = Set(false, true).oneOf()
      createSymbol(a, c, n, needs),
      nondet x = SYMS.oneOf()
      writeSymbol(a, x),
      nondet x = SYMS.oneOf()
      nondet d = CTRS.oneOf()
      moveSymbol(a, x, d),
      nondet x = SYMS.oneOf()
      deleteSymbol(a, x),
      nondet c = CTRS.oneOf()
      updateImports(a, c),
      nondet c = CTRS.oneOf()
      deleteContainer(a, c),
      phase1(a),
      phase2(a),
    },
    nondet r = retained.oneOf()
    runTestsRef(r),
    runTestsTx("A"),
    nondet o = OUTCOMES.oneOf()
    testFinish(o),
    gcSweep,
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invNoGhostContainers: bool = noGhost(main)
  val invMembersExact: bool = membersExact(main)
  val invUniquePathsAndScopes: bool = uniquePaths(main) and uniqueScopes(main)
  val invImportsSound: bool = importsSound(main)
  val invDeleteContainerEmpty: bool = not(deletedNonEmpty)

  // run_tests sub-invariants (checked separately against the bug module)
  val invTestPinHeld: bool = sb.phase != "idle" implies (sb.pinned and retained.contains(sb.src))
  val invTestExactOverlay: bool = not(readReclaimed) and not(wrongOverlay)
  val invTestNoRepoMutation: bool = not(testMutatedRepo)
  val invTestNoLeaks: bool = all {
    leakedPins == Set(),
    leakedSandboxes == 0,
    activeSandboxes <= MAX_SANDBOXES,
    activeSandboxes == (if (sb.phase != "idle") 1 else 0),
  }
  val invTestSandboxSafe: bool =
    invTestPinHeld and invTestExactOverlay and invTestNoRepoMutation and invTestNoLeaks

  val invAll: bool = all {
    invNoGhostContainers,
    invMembersExact,
    invUniquePathsAndScopes,
    invImportsSound,
    invDeleteContainerEmpty,
    invTestSandboxSafe,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  val obsConcurrentCreatesSameContainer: bool = concurrentCreatesLanded and membersExact(main)
  val obsCreateContainerAndSymbolAtomic: bool = ctrAndSymAtomic
  val obsDeleteContainerClean: bool = ctrDeletedClean
  val obsImportRemovalRejectsStaleEdit: bool = importStaleRejected
  val obsRunTestsOnStagedTx: bool = testEvent == "stagedTxCleaned"
  val obsRunTestsTimeoutCleaned: bool = testEvent == "timeoutCleaned"
  // (authoring_real_move) a concurrent move-in on HEAD made Phase 2 reject / retry a delete,
  // import change or create in the destination container
  val obsMoveInCaught: bool = moveInCaught
}

module authoring_real {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

module authoring_real_move {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "c1"), OWN_CTR = Map(), NAMES = Set("n0", "n1"),
  ).*
}

module authoring_bug_skip_live_ctr_guard {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = true, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

module authoring_bug_overwrite_members {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = true, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

module authoring_bug_skip_path_uniqueness {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = true,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

module authoring_bug_skip_import_staleness {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = true, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

module authoring_bug_delete_nonempty_ctr {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = true, BUG_UNPINNED_TEST_SANDBOX = false,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

module authoring_bug_unpinned_test_sandbox {
  import authoring_core(
    BUG_SKIP_LIVE_CTR_GUARD = false, BUG_OVERWRITE_MEMBERS = false, BUG_SKIP_PATH_UNIQUENESS = false,
    BUG_SKIP_IMPORT_STALENESS = false, BUG_DELETE_NONEMPTY_CTR = false, BUG_UNPINNED_TEST_SANDBOX = true,
    CTRS = Set("c0", "cA", "cB"), OWN_CTR = Map("A" -> "cA", "B" -> "cB"), NAMES = Set("n1", "n2"),
  ).*
}

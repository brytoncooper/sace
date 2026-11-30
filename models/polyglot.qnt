// -*- mode: Bluespec; -*-
// SACE v3 — Model 13: multi-language polyglot router, cross-language contracts
// (`EdgeKind::CrossLangContract`) and the incremental O(k) body FTS5 index (`head_bodies_fts`)
//
// Proven unbounded in `proofs/SACE/Polyglot.lean`.
//
// Router (`RouterAdapter`):
//   * dispatches every impacted symbol to the adapter of its language; a symbol whose language has
//     NO registered adapter makes the whole validation fail closed (never silently approved);
//   * impacted(W) = W ∪ { live consumers C | some producer P ∈ W and C binds P's contract }
//     (the CrossLangContract dependents; intra-language edges are Model 1 / Model 9's business,
//     here every language's local verdict is per symbol);
//   * runs each language's local compiler (`rustc`, `tsgo`) on that language's slice AND the
//     cross-language structural contract checker over every producer/consumer pair it touches.
//
// Cross-language contracts: producer `P` (Rust struct, `@sace-contract User producer`) exposes the
// structural schema `schema(P)` (a set of fields); consumers `C1`, `C2` (TypeScript interfaces,
// `@sace-contract User consumer`) declare `expected(C)` and carry an automatic CrossLangContract
// edge `C -> P`. `compatible(schema, expected) = expected ⊆ schema` (structural subtyping). The
// local compilers only ever see their own language: renaming `email -> mail` in `P` is perfectly
// valid Rust and every TS file still type-checks, yet `C1` is broken.
//
// Phase 2 (atomic, under the lock, against HEAD) adds, on top of the write-write version check, the
// two CrossLangContract dependency guards:
//   (out) a written live consumer whose producer changed on HEAD since the tx's base -> reject
//   (in)  a written producer with a consumer (on HEAD, including one CREATED on HEAD after the base)
//         that changed since the base -> reject
// Versions are stamped by the committing seq and never reset (a deleted-then-recreated slot keeps
// a fresh, strictly larger version), so "same version" means "same record".
//
// Body FTS5 index: `fts` is the set of `(symbol_id, body_token)` rows of `head_bodies_fts` (a row
// set, not a map: a missed DELETE leaves a stale row behind even when the id is re-inserted). On
// every commit, in the same SQLite transaction, ONLY the k written ids are deleted and the live
// ones re-inserted.
//
// Sizes (exhaustive TLC in seconds): 2 agents, 4 symbol slots
//   P  rust   producer of `User`, live, schema {email}, body t1
//   C1 ts     consumer of `User`, live, expected {email}, body t2
//   C2 ts     consumer of `User`, fresh slot (created during the run)
//   X  python plain symbol, fresh slot; NO python adapter is registered
// schemas {email} / {mail} / {email, mail}, body tokens {t1, t2}, <= 2 ops per tx, 2 txs.
//
//   1. invRouterFailClosed        no live symbol on main has an unregistered language
//   2. invCrossLangSound          every live consumer has a live producer with a compatible schema
//   3. invCrossLangNoDangling     no live consumer binds a deleted / missing producer
//   4. invLocalSound              every live symbol passes its own language's local compiler
//   5. invBodyFtsExact            fts == { (s, body) | s live on main }, so
//                                 grep_fts(q) == grep_scan(main, q) for every query q
//   6. invBodyFtsIncrementalBound the last commit touched <= k ids and issued <= 2k FTS mutations
//
// Planted bugs (each a TLC [violation] of its target invariant):
//   polyglot_bug_unknown_lang_fail_open   router approves a symbol with no registered adapter
//   polyglot_bug_skip_cross_lang_check    only rustc / tsgo run, no cross-language contract check
//   polyglot_bug_skip_cross_lang_impact   Phase 2 guards use intra-language edges only (Phase 1 is
//                                         intact, so the counterexample is necessarily the
//                                         concurrent producer-upgrade vs consumer-edit race)
//   polyglot_bug_allow_producer_delete    a consumer with no live producer is "nothing to check"
//   polyglot_bug_fts_skip_delete          commit never DELETEs old rows -> ghost hits
//   polyglot_bug_fts_skip_update          commit skips body edits -> missed hits on new text
// Extra (beyond the six required):
//   polyglot_bug_fts_full_rebuild         commit rebuilds the whole FTS table (exact, but O(N))

module polyglot_core {
  const BUG_UNKNOWN_LANG_FAIL_OPEN: bool
  const BUG_SKIP_CROSS_LANG_CHECK: bool
  const BUG_SKIP_CROSS_LANG_IMPACT: bool
  const BUG_ALLOW_PRODUCER_DELETE: bool
  const BUG_FTS_SKIP_DELETE: bool
  const BUG_FTS_SKIP_UPDATE: bool
  const BUG_FTS_FULL_REBUILD: bool
  // The staging tools offered to agents. Every exhaustive check offers all six; a sub-alphabet
  // only restricts the step relation, so whatever it reaches is reachable in the full model too.
  const TOOLS: Set[str]

  // ── Sizes ───────────────────────────────────────────────────────────────

  pure val AGENTS: Set[str] = Set("A", "B")
  pure val SYMS: Set[str] = Set("P", "C1", "C2", "X")
  pure val LANG: str -> str = Map("P" -> "rust", "C1" -> "ts", "C2" -> "ts", "X" -> "python")
  pure val ROLE: str -> str = Map("P" -> "producer", "C1" -> "consumer", "C2" -> "consumer", "X" -> "plain")
  pure val CONTRACT: str -> str = Map("P" -> "User", "C1" -> "User", "C2" -> "User", "X" -> "")
  // The router's adapter registry: `python` has no adapter.
  pure val REGISTERED: Set[str] = Set("rust", "ts")
  pure val SCHEMAS: Set[Set[str]] = Set(Set("email"), Set("mail"), Set("email", "mail"))
  pure val TOKENS: Set[str] = Set("t1", "t2")
  pure val MAX_OPS: int = 2
  pure val MAX_TXS: int = 2

  // ── Records ─────────────────────────────────────────────────────────────

  // `schema`: schema(P) for a producer, expected(C) for a consumer. `ok`: the symbol passes its
  // own language's local compiler. `ver`: stamped with the committing seq, never reset.
  type Sym = { live: bool, schema: Set[str], ok: bool, body: str, ver: int }
  type Snap = str -> Sym
  type Tx = {
    phase: str,             // "Idle" | "Open" | "Checked"
    base: Snap,             // pinned HEAD at begin (Phase 1 validates the overlay on it)
    ws: str -> Sym,         // staged writes
    ops: int,
  }

  pure val FRESH: Sym = { live: false, schema: Set(), ok: true, body: "t1", ver: 0 }
  pure val MAIN0: Snap = SYMS.mapBy(x =>
    if (x == "P") { live: true, schema: Set("email"), ok: true, body: "t1", ver: 0 }
    else if (x == "C1") { live: true, schema: Set("email"), ok: true, body: "t2", ver: 0 }
    else FRESH)
  pure val IDLE: Tx = { phase: "Idle", base: MAIN0, ws: Map(), ops: 0 }

  // ── Snapshot algebra ────────────────────────────────────────────────────

  pure def has(ws: str -> Sym, x: str): bool = ws.keys().contains(x)
  pure def overlay(s: Snap, ws: str -> Sym): Snap =
    SYMS.mapBy(x => if (has(ws, x)) ws.get(x) else s.get(x))

  pure def isProducer(x: str): bool = ROLE.get(x) == "producer"
  pure def isConsumer(x: str): bool = ROLE.get(x) == "consumer"
  // The CrossLangContract edge `c -> p`.
  pure def binds(c: str, p: str): bool = isConsumer(c) and isProducer(p) and CONTRACT.get(c) == CONTRACT.get(p)

  pure def compatible(schema: Set[str], expected: Set[str]): bool = expected.subseteq(schema)
  pure def liveProducers(s: Snap, c: str): Set[str] = SYMS.filter(p => binds(c, p) and s.get(p).live)
  pure def bound(s: Snap, c: str): bool = liveProducers(s, c) != Set()
  pure def xlangOk(s: Snap, c: str): bool =
    liveProducers(s, c).exists(p => compatible(s.get(p).schema, s.get(c).schema))

  pure def failClosed(s: Snap): bool = SYMS.forall(x => s.get(x).live implies REGISTERED.contains(LANG.get(x)))
  pure def crossLangSound(s: Snap): bool = SYMS.forall(c => (isConsumer(c) and s.get(c).live) implies xlangOk(s, c))
  pure def noDangling(s: Snap): bool = SYMS.forall(c => (isConsumer(c) and s.get(c).live) implies bound(s, c))
  pure def localSound(s: Snap): bool =
    SYMS.forall(x => (s.get(x).live and REGISTERED.contains(LANG.get(x))) implies s.get(x).ok)

  // ── Router ──────────────────────────────────────────────────────────────

  // impacted(W): the written symbols plus their live CrossLangContract dependents in `s`.
  pure def impacted(s: Snap, w: Set[str]): Set[str] =
    SYMS.filter(y => w.contains(y) or (s.get(y).live and w.exists(x => binds(y, x))))

  // Dispatch: every impacted symbol needs a registered adapter (fail closed).
  pure def routed(s: Snap, w: Set[str]): bool =
    impacted(s, w).forall(x => REGISTERED.contains(LANG.get(x)))
  // Each registered language's local compiler on its slice of the impacted set.
  pure def localPass(s: Snap, w: Set[str]): bool =
    impacted(s, w).forall(x => (REGISTERED.contains(LANG.get(x)) and s.get(x).live) implies s.get(x).ok)
  // Cross-language structural contract checker over every impacted live consumer.
  pure def xlangPass(s: Snap, w: Set[str]): bool =
    impacted(s, w).forall(c => (isConsumer(c) and s.get(c).live) implies
      (if (bound(s, c)) xlangOk(s, c) else BUG_ALLOW_PRODUCER_DELETE))
  pure def routerValidate(s: Snap, w: Set[str]): bool = all {
    routed(s, w) or BUG_UNKNOWN_LANG_FAIL_OPEN,
    localPass(s, w),
    xlangPass(s, w) or BUG_SKIP_CROSS_LANG_CHECK,
  }

  // ── Body FTS5 index ─────────────────────────────────────────────────────

  pure def ftsOf(s: Snap): Set[(str, str)] = SYMS.filter(x => s.get(x).live).map(x => (x, s.get(x).body))
  pure def grepFts(rows: Set[(str, str)], q: str): Set[str] = rows.filter(r => r._2 == q).map(r => r._1)
  pure def grepScan(s: Snap, q: str): Set[str] = SYMS.filter(x => s.get(x).live and s.get(x).body == q)

  // ── State ───────────────────────────────────────────────────────────────

  var main: Snap
  var seq: int
  var txs: int
  var tx: str -> Tx
  var fts: Set[(str, str)]
  // accounting of the last commit
  var lastK: int                 // |writes|
  var lastFtsTouched: int        // distinct symbol ids whose FTS rows were deleted / inserted
  var lastFtsOps: int            // FTS row DELETEs + INSERTs
  // reachability latches
  var atomicUpgrade: bool
  var breakingRejected: bool
  var raceCaught: bool
  var unknownRejected: bool
  var ftsEditExact: bool
  var ftsDeleteNoGhost: bool

  action init = all {
    main' = MAIN0,
    seq' = 0,
    txs' = 0,
    tx' = AGENTS.mapBy(_ => IDLE),
    fts' = ftsOf(MAIN0),
    lastK' = 0,
    lastFtsTouched' = 0,
    lastFtsOps' = 0,
    atomicUpgrade' = false,
    breakingRejected' = false,
    raceCaught' = false,
    unknownRejected' = false,
    ftsEditExact' = false,
    ftsDeleteNoGhost' = false,
  }

  action commitFramesUnchanged = all {
    main' = main, seq' = seq, fts' = fts,
    lastK' = lastK, lastFtsTouched' = lastFtsTouched, lastFtsOps' = lastFtsOps,
    atomicUpgrade' = atomicUpgrade, ftsEditExact' = ftsEditExact, ftsDeleteNoGhost' = ftsDeleteNoGhost,
  }

  action onlyTxL(t: str -> Tx, br: bool, rc: bool, ur: bool): bool = all {
    tx' = t,
    txs' = txs,
    breakingRejected' = br,
    raceCaught' = rc,
    unknownRejected' = ur,
    commitFramesUnchanged,
  }
  action onlyTx(t: str -> Tx): bool = onlyTxL(t, breakingRejected, raceCaught, unknownRejected)

  // ── Staging (each tool call is one op) ──────────────────────────────────

  def view(a: str): Snap = overlay(tx.get(a).base, tx.get(a).ws)
  def openTx(a: str): bool = tx.get(a).phase == "Open" and tx.get(a).ops < MAX_OPS

  action stage(a: str, x: str, r: Sym): bool = onlyTx(tx.set(a, {
    ...tx.get(a), ws: tx.get(a).ws.put(x, r), ops: tx.get(a).ops + 1,
  }))

  action beginTx(a: str): bool = all {
    tx.get(a).phase == "Idle",
    txs < MAX_TXS,
    tx' = tx.set(a, { ...IDLE, phase: "Open", base: main }),
    txs' = txs + 1,
    breakingRejected' = breakingRejected, raceCaught' = raceCaught, unknownRejected' = unknownRejected,
    commitFramesUnchanged,
  }

  // Change schema(P) (producer) or expected(C) (consumer).
  action setSchema(a: str, x: str, v: Set[str]): bool = {
    val r = view(a).get(x)
    all { openTx(a), ROLE.get(x) != "plain", r.live, r.schema != v, stage(a, x, { ...r, schema: v }) }
  }

  // write_symbol: a body edit that swaps the indexed body token.
  action editBody(a: str, x: str): bool = {
    val r = view(a).get(x)
    all { openTx(a), r.live, stage(a, x, { ...r, body: if (r.body == "t1") "t2" else "t1" }) }
  }

  // write_symbol: an edit with a local (intra-language) type error.
  action breakLocal(a: str, x: str): bool = {
    val r = view(a).get(x)
    all { openTx(a), r.live, r.ok, stage(a, x, { ...r, ok: false }) }
  }

  // create_symbol: a new TS consumer `C2` bound to `User` with expected schema `v`.
  action createConsumer(a: str, v: Set[str]): bool = {
    val r = view(a).get("C2")
    all { openTx(a), not(r.live), stage(a, "C2", { ...r, live: true, schema: v, ok: true, body: "t1" }) }
  }

  // create_symbol: a perfectly valid Python body, but no Python adapter is registered.
  action createUnknownLang(a: str): bool = {
    val r = view(a).get("X")
    all { openTx(a), not(r.live), stage(a, "X", { ...r, live: true, ok: true, body: "t2" }) }
  }

  action deleteSym(a: str, x: str): bool = {
    val r = view(a).get(x)
    all { openTx(a), r.live, stage(a, x, { ...r, live: false }) }
  }

  // ── Commit: Phase 1 (outside the lock, on the pinned base) ──────────────

  action phase1(a: str): bool = {
    val t = tx.get(a)
    val w = t.ws.keys()
    val after = overlay(t.base, t.ws)
    val rustOnly = w.forall(x => LANG.get(x) == "rust")
    val producerFaceChanged = w.exists(x => isProducer(x) and t.ws.get(x).schema != t.base.get(x).schema)
    all {
      t.phase == "Open",
      t.ops > 0,
      if (routerValidate(after, w)) onlyTx(tx.set(a, { ...t, phase: "Checked" }))
      else onlyTxL(tx.set(a, IDLE),
        breakingRejected or (rustOnly and producerFaceChanged and routed(after, w) and
                             localPass(after, w) and not(xlangPass(after, w))),
        raceCaught,
        unknownRejected or not(routed(after, w))),
    }
  }

  // ── Commit: Phase 2 (atomic, under the lock, against HEAD) ──────────────

  action phase2(a: str): bool = {
    val t = tx.get(a)
    val w = t.ws.keys()
    val stamp = seq + 1
    val after = SYMS.mapBy(x => if (w.contains(x)) { ...t.ws.get(x), ver: stamp } else main.get(x))
    def changed(x: str): bool = main.get(x).ver != t.base.get(x).ver
    val conflict = w.exists(x => changed(x))
    // (out) a written live consumer whose producer changed on HEAD since the base
    val outStale = w.exists(c => t.ws.get(c).live and SYMS.exists(p => binds(c, p) and not(w.contains(p)) and changed(p)))
    // (in) a written producer with a consumer slot that changed on HEAD since the base
    //      (a consumer created on HEAD after the base has ver > 0 = its base ver)
    val inStale = w.exists(p => SYMS.exists(c => binds(c, p) and not(w.contains(c)) and changed(c)))
    val xGuard = not(BUG_SKIP_CROSS_LANG_IMPACT) and (outStale or inStale)
    // the race witness: B edits / creates a consumer (not the producer) against a stale schema
    val consumerEdit = w.exists(c => isConsumer(c)) and not(w.exists(p => isProducer(p)))
    // FTS5 delta: DELETE the k written ids, INSERT the live ones (one SQLite tx with HEAD)
    val inserts = w.filter(x => after.get(x).live).map(x => (x, after.get(x).body))
    val edits = w.filter(x => main.get(x).live and after.get(x).live)
    val nextFts =
      if (BUG_FTS_FULL_REBUILD) ftsOf(after)                               // BUG: O(N) rebuild
      else if (BUG_FTS_SKIP_DELETE) fts.union(inserts)                     // BUG: never DELETEs
      else if (BUG_FTS_SKIP_UPDATE)                                        // BUG: skips body edits
        fts.filter(r => not(w.exclude(edits).contains(r._1))).union(inserts.filter(r => not(edits.contains(r._1))))
      else fts.filter(r => not(w.contains(r._1))).union(inserts)
    val deletedRows = if (BUG_FTS_FULL_REBUILD) fts.size() else if (BUG_FTS_SKIP_DELETE) 0
                      else fts.filter(r => w.contains(r._1)).size()
    val insertedRows = if (BUG_FTS_FULL_REBUILD) ftsOf(after).size()
                       else if (BUG_FTS_SKIP_UPDATE) inserts.filter(r => not(edits.contains(r._1))).size()
                       else inserts.size()
    val touched = if (BUG_FTS_FULL_REBUILD) SYMS.size() else w.size()
    // witnesses
    val upgraded = w.exists(p => isProducer(p) and after.get(p).schema != main.get(p).schema and
      w.exists(c => binds(c, p) and LANG.get(c) != LANG.get(p) and main.get(c).live and
        after.get(c).schema != main.get(c).schema and
        not(compatible(after.get(p).schema, main.get(c).schema))))
    val editExact = edits.exists(x => main.get(x).body != after.get(x).body and
      grepFts(nextFts, after.get(x).body).contains(x) and not(grepFts(nextFts, main.get(x).body).contains(x)))
    val deleteNoGhost = w.exists(x => main.get(x).live and not(after.get(x).live) and
      grepFts(nextFts, main.get(x).body) == Set())
    all {
      t.phase == "Checked",
      if (conflict or xGuard)
        onlyTxL(tx.set(a, IDLE), breakingRejected,
          raceCaught or (not(conflict) and xGuard and consumerEdit and not(crossLangSound(after))),
          unknownRejected)
      else all {
        main' = after,
        seq' = stamp,
        tx' = tx.set(a, IDLE),
        txs' = txs,
        fts' = nextFts,
        lastK' = w.size(),
        lastFtsTouched' = touched,
        lastFtsOps' = deletedRows + insertedRows,
        atomicUpgrade' = (atomicUpgrade or (upgraded and crossLangSound(after))),
        breakingRejected' = breakingRejected,
        raceCaught' = raceCaught,
        unknownRejected' = unknownRejected,
        ftsEditExact' = (ftsEditExact or editExact),
        ftsDeleteNoGhost' = (ftsDeleteNoGhost or deleteNoGhost),
      },
    }
  }

  // ── Step ────────────────────────────────────────────────────────────────

  action step = {
    nondet a = AGENTS.oneOf()
    any {
      beginTx(a),
      nondet x = SYMS.oneOf()
      nondet v = SCHEMAS.oneOf()
      all { TOOLS.contains("setSchema"), setSchema(a, x, v) },
      nondet x = SYMS.oneOf()
      all { TOOLS.contains("editBody"), editBody(a, x) },
      nondet x = SYMS.oneOf()
      all { TOOLS.contains("breakLocal"), breakLocal(a, x) },
      nondet v = SCHEMAS.oneOf()
      all { TOOLS.contains("createConsumer"), createConsumer(a, v) },
      all { TOOLS.contains("createUnknownLang"), createUnknownLang(a) },
      nondet x = SYMS.oneOf()
      all { TOOLS.contains("deleteSym"), deleteSym(a, x) },
      phase1(a),
      phase2(a),
    }
  }

  // ── Properties ──────────────────────────────────────────────────────────

  val invRouterFailClosed: bool = failClosed(main)
  val invCrossLangSound: bool = crossLangSound(main)
  val invCrossLangNoDangling: bool = noDangling(main)
  val invLocalSound: bool = localSound(main)
  val invBodyFtsExact: bool = all {
    fts == ftsOf(main),
    TOKENS.forall(q => grepFts(fts, q) == grepScan(main, q)),
  }
  val invBodyFtsIncrementalBound: bool = lastFtsTouched <= lastK and lastFtsOps <= 2 * lastK

  val invAll: bool = all {
    invRouterFailClosed,
    invCrossLangSound,
    invCrossLangNoDangling,
    invLocalSound,
    invBodyFtsExact,
    invBodyFtsIncrementalBound,
  }

  // ── Reachability witnesses (`quint run --invariant not(obs...)`) ────────

  // one tx renames a Rust producer field AND its TS consumer, lands, contracts sound
  val obsAtomicPolyglotUpgrade: bool = atomicUpgrade
  // a Rust-only schema change that rustc accepts is rejected because of its TS consumer
  val obsBreakingBackendRejected: bool = breakingRejected
  // a consumer edit staged against the old producer schema is rejected at Phase 2
  val obsConcurrentCrossLangRaceCaught: bool = raceCaught
  // an edit in a language with no registered adapter is rejected fail-closed
  val obsUnknownLangRejected: bool = unknownRejected
  // a body edit t1 -> t2: grep_fts(t2) finds the symbol, grep_fts(t1) no longer does
  val obsBodyFtsEditExact: bool = ftsEditExact
  // a deleted symbol's token returns no hits at all
  val obsBodyFtsDeleteNoGhost: bool = ftsDeleteNoGhost
}

module polyglot_real {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

// Reachability-only config for the concurrent race witness: the same core restricted to the
// schema-upgrade tools, so `quint run` finds the 9-step race within the stock sample budget. Every
// step here is a step of `polyglot_real`; exhaustive TLC also reaches the witness on `polyglot_real`.
module polyglot_race {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "createConsumer"),
  ).*
}

module polyglot_bug_unknown_lang_fail_open {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = true, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

module polyglot_bug_skip_cross_lang_check {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = true, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

module polyglot_bug_skip_cross_lang_impact {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = true,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

module polyglot_bug_allow_producer_delete {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = true, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

module polyglot_bug_fts_skip_delete {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = true, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

module polyglot_bug_fts_skip_update {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = true,
    BUG_FTS_FULL_REBUILD = false, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}

module polyglot_bug_fts_full_rebuild {
  import polyglot_core(
    BUG_UNKNOWN_LANG_FAIL_OPEN = false, BUG_SKIP_CROSS_LANG_CHECK = false, BUG_SKIP_CROSS_LANG_IMPACT = false,
    BUG_ALLOW_PRODUCER_DELETE = false, BUG_FTS_SKIP_DELETE = false, BUG_FTS_SKIP_UPDATE = false,
    BUG_FTS_FULL_REBUILD = true, TOOLS = Set("setSchema", "editBody", "breakLocal", "createConsumer", "createUnknownLang", "deleteSym"),
  ).*
}
